//! The bytes of a cold span file, see "Cold span files" in
//! `docs/design.md`.
//!
//! ```text
//! head     "DAVYSPAN", version u32
//! block*   header (42 bytes), columns zstd frame, attributes zstd frame
//! footer   file fields, one entry per block with its bloom, blake3 of the footer's own bytes before it
//! trailer  "DAVYSPAN", version u32, footer length u32
//! ```
//!
//! Every number is little endian. A block holds spans of one
//! [`BlockKind`]. Its header holds the kind, its rows, the size of each
//! frame, its oldest and newest end, its longest duration and the bits
//! [`ERROR`], [`SEGMENT`], [`RATES`] and [`TAGS`]. A footer entry holds a block's offset,
//! length, a checksum per frame, the same header and the bloom filter of
//! the block's trace ids, so a reader that has the footer skips a block
//! by its header or its bloom and fetches the columns of one without its
//! attributes. A file is written once and never changed.
//!
//! The file comes from the same disk and the same object store as a cold
//! log file, so every length is checked against the file and the caps
//! below before it is used, as `src/logs/cold_format.rs` does, and a
//! frame decompresses into at most the size its header claims, never
//! more than [`MAX_FRAME_BYTES`].

use super::bloom;
use crate::logs::store::cold::format::{Reader, checksum};
use anyhow::{Context, Result, ensure};

pub(crate) const MAGIC: [u8; 8] = *b"DAVYSPAN";
/// The version written. Version 1, whose blocks have no rate column,
/// and version 2, whose blocks have no release and environment columns,
/// are read too.
pub(crate) const VERSION: u32 = 3;
/// Magic and version at the start of the file.
pub(crate) const HEAD_LEN: usize = 12;
pub(crate) const HEAD: u64 = HEAD_LEN as u64;
/// Magic, version and footer length at the end of the file.
pub(crate) const TRAILER_LEN: usize = 16;
pub(crate) const TRAILER: u64 = TRAILER_LEN as u64;
pub(crate) const HEADER: usize = 1 + 4 + 4 + 4 + 4 + 8 + 8 + 8 + 1;
/// An entry's fixed part: offset, length, two checksums, the header and
/// the bloom's length.
const ENTRY: usize = 8 + 4 + 8 + 8 + HEADER + 4;
/// The smallest entry: its fixed part and the smallest bloom.
const MIN_ENTRY: usize = ENTRY + bloom::MIN_BYTES;
/// The fixed part of the footer before its entries.
const FOOTER_FIELDS: usize = 4 + 8 + 4 + 8 + 8 + 8 + 4;
/// The most one frame may take decompressed: what reading a block costs
/// in memory, whatever the file says.
pub(crate) const MAX_FRAME_BYTES: u32 = 16 << 20;
/// The most a block may take on disk: its header and zstd's bound for
/// two frames of [`MAX_FRAME_BYTES`], with room to spare.
const MAX_STORED: u64 =
    HEADER as u64 + 2 * (MAX_FRAME_BYTES as u64 + (MAX_FRAME_BYTES as u64 >> 6));
/// The most rows a block may hold, as a cold log block.
pub(crate) const MAX_BLOCK_ROWS: u32 = 1 << 18;
/// The fewest bytes a row takes in the columns frame: an end, a
/// duration, the flags byte, a trace and a span id, and the lengths of
/// its service, op and name. So the header's size bounds its rows too.
pub(crate) const MIN_ROW_BYTES: u32 = 1 + 1 + 1 + 16 + 8 + 1 + 1 + 1;
/// The most a footer may take. Larger than a cold log file's 16 MiB, as
/// the blooms live in it: 2 bytes for each trace id of each block. A day
/// of one project whose footer would pass it is not turned cold.
pub(crate) const MAX_FOOTER: u64 = 64 << 20;

/// The block holds an error span.
pub(crate) const ERROR: u8 = 1;
/// The block holds a segment.
pub(crate) const SEGMENT: u8 = 2;
/// The block's columns frame ends in the rate each span was kept at.
/// The writer sets it on every block since version 2.
pub(crate) const RATES: u8 = 4;
/// The block's columns frame ends in each span's release and environment
/// after the rates. The writer sets it on every block since version 3.
pub(crate) const TAGS: u8 = 8;
/// The bits any kind of block may have.
pub(crate) const COLUMNS: u8 = RATES | TAGS;

/// The three kinds of block. A span is an error span when its status is
/// Error, segment or not; a segment when it is one without an error; and
/// other otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum BlockKind {
    Segments = 0,
    Errors = 1,
    Other = 2,
}

impl BlockKind {
    pub(crate) const ALL: [Self; 3] = [Self::Segments, Self::Errors, Self::Other];

    /// The kind of block a span of `error` and `segment` goes in.
    pub(crate) fn of(error: bool, segment: bool) -> Self {
        match (error, segment) {
            (true, _) => Self::Errors,
            (false, true) => Self::Segments,
            (false, false) => Self::Other,
        }
    }

    fn from_u8(b: u8) -> Option<Self> {
        Self::ALL.get(usize::from(b)).copied()
    }

    /// Whether `bits` may be the header bits of a block of this kind.
    fn allows(self, bits: u8) -> bool {
        let bits = bits & !COLUMNS;
        match self {
            Self::Errors => bits & ERROR != 0 && bits <= ERROR | SEGMENT,
            Self::Segments => bits == SEGMENT,
            Self::Other => bits == 0,
        }
    }
}

/// The fields of a file as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Meta {
    /// The UTC day as `YYYYMMDD`.
    pub(crate) day: u32,
    pub(crate) project: u64,
    pub(crate) seq: u32,
}

/// What each block's header and footer entry say about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) kind: BlockKind,
    pub(crate) rows: u32,
    /// The columns frame, decompressed.
    pub(crate) columns_raw: u32,
    /// The columns frame as stored; the attributes frame follows it.
    pub(crate) columns_len: u32,
    /// The attributes frame, decompressed.
    pub(crate) attributes_raw: u32,
    pub(crate) min_end: i64,
    pub(crate) max_end: i64,
    pub(crate) max_duration: u64,
    /// [`ERROR`], [`SEGMENT`], [`RATES`] and [`TAGS`].
    pub(crate) bits: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) offset: u64,
    /// The header and both frames.
    pub(crate) len: u32,
    pub(crate) columns_checksum: u64,
    pub(crate) attributes_checksum: u64,
    pub(crate) header: Header,
    pub(crate) bloom: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Footer {
    pub(crate) meta: Meta,
    pub(crate) rows: u64,
    pub(crate) min_end: i64,
    pub(crate) max_end: i64,
    pub(crate) blocks: Vec<Entry>,
}

pub(crate) fn head() -> [u8; HEAD_LEN] {
    let mut b = [0; HEAD_LEN];
    b[..8].copy_from_slice(&MAGIC);
    b[8..].copy_from_slice(&VERSION.to_le_bytes());
    b
}

/// The version in the head `b`, if `b` is the head of a cold span file
/// this build reads.
pub(crate) fn check_head(b: &[u8]) -> Result<u32> {
    ensure!(
        b.len() == HEAD_LEN && b[..8] == MAGIC,
        "not a cold span file"
    );
    let version = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    ensure!(
        (1..=VERSION).contains(&version),
        "cold span file version {version}, not 1 to {VERSION}"
    );
    Ok(version)
}

/// The column bits a block of a file of `version` may carry: none in
/// version 1, the rate column from 2, the release and environment
/// columns from 3.
fn columns_in(version: u32) -> u8 {
    match version {
        ..=1 => 0,
        2 => RATES,
        _ => COLUMNS,
    }
}

impl Header {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.kind as u8);
        out.extend_from_slice(&self.rows.to_le_bytes());
        out.extend_from_slice(&self.columns_raw.to_le_bytes());
        out.extend_from_slice(&self.columns_len.to_le_bytes());
        out.extend_from_slice(&self.attributes_raw.to_le_bytes());
        out.extend_from_slice(&self.min_end.to_le_bytes());
        out.extend_from_slice(&self.max_end.to_le_bytes());
        out.extend_from_slice(&self.max_duration.to_le_bytes());
        out.push(self.bits);
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let kind = r.u8()?;
        let kind = BlockKind::from_u8(kind).with_context(|| format!("a block of kind {kind}"))?;
        let h = Self {
            kind,
            rows: r.u32()?,
            columns_raw: r.u32()?,
            columns_len: r.u32()?,
            attributes_raw: r.u32()?,
            min_end: r.i64()?,
            max_end: r.i64()?,
            max_duration: r.u64()?,
            bits: r.u8()?,
        };
        h.check()?;
        Ok(h)
    }

    fn check(&self) -> Result<()> {
        let rows = self.rows;
        ensure!(rows > 0 && rows <= MAX_BLOCK_ROWS, "a block of {rows} rows");
        for (what, n) in [
            ("columns", self.columns_raw),
            ("attributes", self.attributes_raw),
        ] {
            ensure!(n <= MAX_FRAME_BYTES, "{what} of {n} bytes");
        }
        ensure!(
            u64::from(rows) * u64::from(MIN_ROW_BYTES) <= u64::from(self.columns_raw),
            "{rows} rows cannot fit in {} bytes",
            self.columns_raw
        );
        ensure!(
            u64::from(rows) <= u64::from(self.attributes_raw),
            "{rows} rows cannot fit in {} bytes of attributes",
            self.attributes_raw
        );
        ensure!(
            self.min_end <= self.max_end,
            "a block that ends before it starts"
        );
        ensure!(
            self.kind.allows(self.bits),
            "a block of {:?} with bits {:#b}",
            self.kind,
            self.bits
        );
        Ok(())
    }

    /// Where the attributes frame starts in the block, past the header and
    /// the columns frame.
    pub(crate) fn attributes_at(&self) -> usize {
        HEADER + self.columns_len as usize
    }
}

impl Footer {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let m = &self.meta;
        let blooms: usize = self.blocks.iter().map(|e| e.bloom.len()).sum();
        let mut out = Vec::with_capacity(FOOTER_FIELDS + ENTRY * self.blocks.len() + blooms + 8);
        out.extend_from_slice(&m.day.to_le_bytes());
        out.extend_from_slice(&m.project.to_le_bytes());
        out.extend_from_slice(&m.seq.to_le_bytes());
        out.extend_from_slice(&self.rows.to_le_bytes());
        out.extend_from_slice(&self.min_end.to_le_bytes());
        out.extend_from_slice(&self.max_end.to_le_bytes());
        let count = u32::try_from(self.blocks.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for e in &self.blocks {
            out.extend_from_slice(&e.offset.to_le_bytes());
            out.extend_from_slice(&e.len.to_le_bytes());
            out.extend_from_slice(&e.columns_checksum.to_le_bytes());
            out.extend_from_slice(&e.attributes_checksum.to_le_bytes());
            e.header.encode(&mut out);
            let bloom = u32::try_from(e.bloom.len()).unwrap_or(u32::MAX);
            out.extend_from_slice(&bloom.to_le_bytes());
            out.extend_from_slice(&e.bloom);
        }
        out.extend_from_slice(&checksum(&out).to_le_bytes());
        out
    }

    /// The footer in `bytes`, of a file whose blocks end at `end`.
    pub(crate) fn decode(bytes: &[u8], end: u64) -> Result<Self> {
        let (body, sum) = bytes
            .split_last_chunk::<8>()
            .context("a footer too short")?;
        ensure!(
            checksum(body) == u64::from_le_bytes(*sum),
            "the footer's checksum does not match"
        );
        let mut r = Reader::new(body);
        let meta = Meta {
            day: r.u32()?,
            project: r.u64()?,
            seq: r.u32()?,
        };
        let f = Self {
            meta,
            rows: r.u64()?,
            min_end: r.i64()?,
            max_end: r.i64()?,
            blocks: Vec::new(),
        };
        let count = usize::try_from(r.u32()?)?;
        ensure!(
            count.checked_mul(MIN_ENTRY).is_some_and(|n| n <= r.left()),
            "a footer of {count} blocks has {} bytes for them",
            r.left()
        );
        f.with_blocks(&mut r, count, end)
    }

    fn with_blocks(mut self, r: &mut Reader<'_>, count: usize, end: u64) -> Result<Self> {
        let mut rows = 0u64;
        let mut next = HEAD;
        for _ in 0..count {
            let e = entry(r)?;
            ensure!(
                e.offset == next
                    && u64::from(e.len) <= MAX_STORED
                    && e.offset.checked_add(e.len.into()).is_some_and(|s| s <= end),
                "a block at {} of {} bytes lies outside its place",
                e.offset,
                e.len
            );
            next = e.offset + u64::from(e.len);
            rows += u64::from(e.header.rows);
            self.blocks.push(e);
        }
        ensure!(r.left() == 0, "{} bytes after the last block", r.left());
        ensure!(
            next == end,
            "{} bytes between the blocks and the footer",
            end.abs_diff(next)
        );
        ensure!(
            rows == self.rows,
            "the blocks hold {rows} rows, the footer says {}",
            self.rows
        );
        let within =
            |e: &Entry| self.min_end <= e.header.min_end && e.header.max_end <= self.max_end;
        ensure!(
            self.blocks.iter().all(within),
            "a block's ends lie outside the file's"
        );
        Ok(self)
    }
}

impl Footer {
    /// Refuses a block with a column its file's `version` has no room
    /// for, so a file is read as the version it says it is.
    pub(crate) fn check_version(&self, version: u32) -> Result<()> {
        let allowed = columns_in(version);
        for e in &self.blocks {
            let bits = e.header.bits;
            ensure!(
                bits & COLUMNS & !allowed == 0,
                "a block with bits {bits:#b} in a file of version {version}"
            );
        }
        Ok(())
    }
}

/// One footer entry, its lengths checked against its header.
fn entry(r: &mut Reader<'_>) -> Result<Entry> {
    let offset = r.u64()?;
    let len = r.u32()?;
    let columns_checksum = r.u64()?;
    let attributes_checksum = r.u64()?;
    let header = Header::decode(r)?;
    let bloom_len = usize::try_from(r.u32()?)?;
    ensure!(
        bloom::sane_len(bloom_len, header.rows),
        "a bloom of {bloom_len} bytes for {} rows",
        header.rows
    );
    let bloom = r.take(bloom_len)?.to_vec();
    ensure!(
        u64::from(len) > header.attributes_at() as u64,
        "a block of {len} bytes with columns of {}",
        header.columns_len
    );
    Ok(Entry {
        offset,
        len,
        columns_checksum,
        attributes_checksum,
        header,
        bloom,
    })
}

#[cfg(test)]
#[path = "cold_format_tests.rs"]
mod tests;
