//! The bytes of a cold metric file, see "Cold tier" under "Metrics" in
//! `docs/design.md`.
//!
//! ```text
//! head     "DAVYMTRC", version u32
//! series*  zstd frames of series and bounds documents, `.dmh` only
//! block*   zstd frames of rows, by column
//! footer   file fields, one entry per frame, blooms, blake3 of the footer's own bytes before it
//! trailer  "DAVYMTRC", version u32, footer length u32
//! ```
//!
//! Every number is little endian. The head, the trailer, the 1 MiB
//! blocks, zstd level 9 and the checksums are those of a cold span file,
//! so the stubs, the uploader and the checks of `davy doctor` take both.
//! A block holds rows sorted by name, series, bounds id and time, one
//! column after another: the kind of document, the series, the bounds
//! id, the time and a byte of flags per row, then each value only for
//! the rows whose flag says they have it. A footer entry of a block holds
//! its rows, its oldest and newest time, a bloom of its names and one of
//! its `key=value` pairs, so a read skips a block by its time or its
//! blooms. A file is written once and never changed.
//!
//! The file comes from the same disk and the same object store as a cold
//! span file, so every length is checked against the file and the caps
//! below before it is used, and a frame decompresses into at most the
//! size its entry claims, never more than [`MAX_FRAME_BYTES`].

use crate::{
    logs::store::cold::format::{Reader, checksum},
    metrics::{
        cap::MAX_SERIES,
        limits::{MAX_BOUNDS, MAX_SERIES_KEY},
    },
    traces::store::cold::bloom,
};
use anyhow::{Result, bail, ensure};

pub(crate) const MAGIC: [u8; 8] = *b"DAVYMTRC";
pub(crate) const VERSION: u32 = 1;
/// Magic and version at the start of the file.
pub(crate) const HEAD_LEN: usize = 12;
pub(crate) const HEAD: u64 = HEAD_LEN as u64;
/// Magic, version and footer length at the end of the file.
pub(crate) const TRAILER_LEN: usize = 16;
pub(crate) const TRAILER: u64 = TRAILER_LEN as u64;
/// The most one frame may take decompressed.
pub(crate) const MAX_FRAME_BYTES: u32 = 16 << 20;
/// The most a frame may take on disk: zstd's bound for
/// [`MAX_FRAME_BYTES`], with room to spare.
const MAX_STORED: u64 = MAX_FRAME_BYTES as u64 + (MAX_FRAME_BYTES as u64 >> 6) + 4096;
/// The most rows a block may hold.
pub(crate) const MAX_BLOCK_ROWS: u32 = 1 << 18;
/// The fewest bytes a row takes in a block: its kind, series, bounds id,
/// time and flags.
const MIN_ROW_BYTES: u32 = 1 + 8 + 8 + 8 + 2;
/// A series entry at its longest: tag, id, noisy, key length and key.
const SERIES_ENTRY: u64 = 1 + 8 + 1 + 4 + MAX_SERIES_KEY as u64;
/// A bounds entry at its longest: tag, id, length and the bounds.
const BOUNDS_ENTRY: u64 = 1 + 8 + 4 + 8 * MAX_BOUNDS as u64;
/// The fewest bytes a series frame holds: a bounds entry with none.
const MIN_SERIES_FRAME: u32 = 1 + 8 + 4;
/// The most the series frames of one file may take decompressed: a
/// project's series in one segment are at most today's new ones within
/// the cap, yesterday's kept and one more cap each unclean restart, so
/// four caps of the longest series, each with bounds of its own, leave
/// room. A file that says more is refused before any frame is read.
pub(crate) const MAX_SERIES_BYTES: u64 = 4 * MAX_SERIES as u64 * (SERIES_ENTRY + BOUNDS_ENTRY);
/// The most a footer may take, as a cold span file's.
pub(crate) const MAX_FOOTER: u64 = 64 << 20;
/// A frame's entry: offset, length, raw length and checksum.
const FRAME: usize = 8 + 4 + 4 + 8;
/// A block's entry past its frame: rows, oldest and newest time, and the
/// lengths of its two blooms.
const BLOCK: usize = FRAME + 4 + 8 + 8 + 4 + 4;
/// The fixed part of the footer: day, project, segment, part, rows,
/// oldest and newest time, and the counts of series frames and blocks.
const FOOTER_FIELDS: usize = 4 + 8 + 4 + 1 + 8 + 8 + 8 + 4 + 4;

/// The flags of a row's values.
const COUNT: u16 = 1;
const SUM: u16 = 2;
const MIN: u16 = 4;
const MAX: u16 = 8;
const LAST: u16 = 16;
const LAST_AT: u16 = 32;
const WRITERS: u16 = 64;
const REFUSED: u16 = 128;
const BUCKETS: u16 = 256;
const EXEMPLAR: u16 = 512;
const FLAGS: u16 = 1023;

/// The head, and the start of the trailer.
pub(crate) fn head() -> [u8; HEAD_LEN] {
    let mut h = [0; HEAD_LEN];
    h[..8].copy_from_slice(&MAGIC);
    h[8..].copy_from_slice(&VERSION.to_le_bytes());
    h
}

/// The version of a head, if it is one this release reads.
pub(crate) fn check_head(bytes: &[u8]) -> Result<u32> {
    ensure!(
        bytes.len() == HEAD_LEN && bytes[..8] == MAGIC,
        "not a cold metric file"
    );
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    ensure!(
        version == VERSION,
        "a cold metric file of version {version}"
    );
    Ok(version)
}

/// Which rows a file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    /// `<project>.dmh`: hour rows, and the series and bounds.
    Hours = 1,
    /// `<project>.dmm`: minute rows and minute marks.
    Minutes = 2,
}

impl Part {
    fn of(code: u8) -> Result<Self> {
        Ok(match code {
            1 => Self::Hours,
            2 => Self::Minutes,
            _ => bail!("a cold metric file of part {code}"),
        })
    }
}

/// What a file says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Meta {
    /// The day, as `yyyymmdd`.
    pub(crate) day: u32,
    pub(crate) project: u64,
    pub(crate) seq: u32,
    pub(crate) part: Part,
}

/// Where a frame is, how long it is stored and decompressed, and its
/// checksum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) offset: u64,
    pub(crate) len: u32,
    pub(crate) raw: u32,
    pub(crate) checksum: u64,
}

impl Frame {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.raw.to_le_bytes());
        out.extend_from_slice(&self.checksum.to_le_bytes());
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let f = Self {
            offset: r.u64()?,
            len: r.u32()?,
            raw: r.u32()?,
            checksum: r.u64()?,
        };
        ensure!(
            f.len > 0 && u64::from(f.len) <= MAX_STORED && f.raw <= MAX_FRAME_BYTES,
            "a frame of {} bytes, {} decompressed",
            f.len,
            f.raw
        );
        Ok(f)
    }
}

/// A block's entry in the footer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    pub(crate) frame: Frame,
    pub(crate) rows: u32,
    pub(crate) min_at: i64,
    pub(crate) max_at: i64,
    /// The bloom of the names of its rows' series.
    pub(crate) names: Vec<u8>,
    /// The bloom of the `key=value` pairs of its rows' series.
    pub(crate) pairs: Vec<u8>,
}

/// The footer: what the file is and where its frames are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Footer {
    pub(crate) meta: Meta,
    pub(crate) rows: u64,
    pub(crate) min_at: i64,
    pub(crate) max_at: i64,
    pub(crate) series: Vec<Frame>,
    pub(crate) blocks: Vec<Block>,
}

impl Footer {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(FOOTER_FIELDS + BLOCK * self.blocks.len() + 8);
        let m = &self.meta;
        out.extend_from_slice(&m.day.to_le_bytes());
        out.extend_from_slice(&m.project.to_le_bytes());
        out.extend_from_slice(&m.seq.to_le_bytes());
        out.push(m.part as u8);
        out.extend_from_slice(&self.rows.to_le_bytes());
        out.extend_from_slice(&self.min_at.to_le_bytes());
        out.extend_from_slice(&self.max_at.to_le_bytes());
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX).to_le_bytes();
        out.extend_from_slice(&count(self.series.len()));
        out.extend_from_slice(&count(self.blocks.len()));
        for f in &self.series {
            f.encode(&mut out);
        }
        for b in &self.blocks {
            b.frame.encode(&mut out);
            out.extend_from_slice(&b.rows.to_le_bytes());
            out.extend_from_slice(&b.min_at.to_le_bytes());
            out.extend_from_slice(&b.max_at.to_le_bytes());
            out.extend_from_slice(&count(b.names.len()));
            out.extend_from_slice(&count(b.pairs.len()));
            out.extend_from_slice(&b.names);
            out.extend_from_slice(&b.pairs);
        }
        out.extend_from_slice(&checksum(&out).to_le_bytes());
        out
    }

    /// Reads a footer that starts at `end`, where the frames end, checked
    /// whole: its checksum, frames that follow each other from the head
    /// to `end`, and rows, times and blooms that agree.
    pub(crate) fn decode(bytes: &[u8], end: u64) -> Result<Self> {
        ensure!(bytes.len() >= FOOTER_FIELDS + 8, "a footer too short");
        let (body, sum) = bytes.split_at(bytes.len() - 8);
        ensure!(
            checksum(body).to_le_bytes() == sum,
            "the footer's checksum does not match"
        );
        let mut r = Reader::new(body);
        let meta = Meta {
            day: r.u32()?,
            project: r.u64()?,
            seq: r.u32()?,
            part: Part::of(r.u8()?)?,
        };
        let (rows, min_at, max_at) = (r.u64()?, r.i64()?, r.i64()?);
        let (series, blocks) = (r.u32()? as usize, r.u32()? as usize);
        ensure!(
            series.saturating_mul(FRAME) + blocks.saturating_mul(BLOCK) <= r.left(),
            "a footer of {series} series frames and {blocks} blocks in {} bytes",
            r.left()
        );
        let series = (0..series)
            .map(|_| Frame::decode(&mut r))
            .collect::<Result<Vec<_>>>()?;
        let blocks = (0..blocks)
            .map(|_| block(&mut r))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            r.left() == 0,
            "{} bytes past the footer's entries",
            r.left()
        );
        let footer = Self {
            meta,
            rows,
            min_at,
            max_at,
            series,
            blocks,
        };
        footer.check(end)?;
        Ok(footer)
    }

    /// Fails unless the frames follow each other from the head to `end`
    /// and the blocks' rows and times agree with the file's.
    fn check(&self, end: u64) -> Result<()> {
        let mut at = HEAD;
        let frames = (self.series.iter()).chain(self.blocks.iter().map(|b| &b.frame));
        for f in frames {
            ensure!(f.offset == at, "a frame at {}, {at} expected", f.offset);
            at += u64::from(f.len);
        }
        ensure!(
            at == end,
            "the frames end at {at}, the footer starts at {end}"
        );
        ensure!(
            self.meta.part == Part::Hours || self.series.is_empty(),
            "a minute file with series"
        );
        let mut series = 0u64;
        for f in &self.series {
            ensure!(
                f.raw >= MIN_SERIES_FRAME,
                "a series frame of {} bytes",
                f.raw
            );
            series += u64::from(f.raw);
        }
        ensure!(
            series <= MAX_SERIES_BYTES,
            "series frames of {series} bytes, past the {MAX_SERIES_BYTES} a file may hold"
        );
        let mut rows = 0u64;
        for b in &self.blocks {
            ensure!(
                (1..=MAX_BLOCK_ROWS).contains(&b.rows)
                    && u64::from(b.rows) * u64::from(MIN_ROW_BYTES) <= u64::from(b.frame.raw),
                "a block of {} rows in {} bytes",
                b.rows,
                b.frame.raw
            );
            ensure!(
                self.min_at <= b.min_at && b.min_at <= b.max_at && b.max_at <= self.max_at,
                "a block's times outside the file's"
            );
            ensure!(
                bloom::sane_len(b.names.len(), b.rows) && sane_pairs(b.pairs.len(), b.rows),
                "a block's blooms of {} and {} bytes for {} rows",
                b.names.len(),
                b.pairs.len(),
                b.rows
            );
            rows += u64::from(b.rows);
        }
        ensure!(
            rows == self.rows,
            "blocks of {rows} rows, the file says {}",
            self.rows
        );
        Ok(())
    }
}

fn block(r: &mut Reader<'_>) -> Result<Block> {
    let frame = Frame::decode(r)?;
    let (rows, min_at, max_at) = (r.u32()?, r.i64()?, r.i64()?);
    let (names, pairs) = (r.u32()? as usize, r.u32()? as usize);
    ensure!(
        names.saturating_add(pairs) <= r.left(),
        "blooms past the footer"
    );
    Ok(Block {
        frame,
        rows,
        min_at,
        max_at,
        names: r.take(names)?.to_vec(),
        pairs: r.take(pairs)?.to_vec(),
    })
}

/// Whether a bloom of `len` bytes may be that of the pairs of a block of
/// `rows` rows, each of a series of at most
/// [`crate::metrics::limits::MAX_ATTRIBUTES`] pairs.
fn sane_pairs(len: usize, rows: u32) -> bool {
    let most = (rows as usize * crate::metrics::limits::MAX_ATTRIBUTES * bloom::BITS_PER_ID)
        .div_ceil(64)
        .max(1)
        * 8;
    len >= bloom::MIN_BYTES && len.is_multiple_of(8) && len <= most
}

/// The id a bloom takes for `text`: the first 16 bytes of its BLAKE3.
pub(crate) fn bloom_id(text: &str) -> [u8; 16] {
    let mut id = [0; 16];
    id.copy_from_slice(&blake3::hash(text.as_bytes()).as_bytes()[..16]);
    id
}

/// One document of a hot segment as a cold file keeps it: the fields the
/// hot index stores, each value only when it had one.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ColdRow {
    pub(crate) doc: u8,
    pub(crate) series: u64,
    pub(crate) bounds: u64,
    pub(crate) at: i64,
    pub(crate) count: Option<u64>,
    pub(crate) sum: Option<f64>,
    pub(crate) min: Option<f64>,
    pub(crate) max: Option<f64>,
    pub(crate) last: Option<f64>,
    pub(crate) last_at: Option<i64>,
    pub(crate) writers: Option<u64>,
    pub(crate) refused: Option<u64>,
    pub(crate) buckets: Option<Vec<u8>>,
    pub(crate) exemplar: Option<Vec<u8>>,
}

impl ColdRow {
    fn flags(&self) -> u16 {
        let bit = |on: bool, flag: u16| if on { flag } else { 0 };
        bit(self.count.is_some(), COUNT)
            | bit(self.sum.is_some(), SUM)
            | bit(self.min.is_some(), MIN)
            | bit(self.max.is_some(), MAX)
            | bit(self.last.is_some(), LAST)
            | bit(self.last_at.is_some(), LAST_AT)
            | bit(self.writers.is_some(), WRITERS)
            | bit(self.refused.is_some(), REFUSED)
            | bit(self.buckets.is_some(), BUCKETS)
            | bit(self.exemplar.is_some(), EXEMPLAR)
    }

    /// The bytes a row takes in a block, about.
    pub(crate) fn size(&self) -> usize {
        MIN_ROW_BYTES as usize
            + 8 * 8
            + self.buckets.as_ref().map_or(0, |b| 4 + b.len())
            + self.exemplar.as_ref().map_or(0, |b| 4 + b.len())
    }
}

/// The columns of `rows`, as a block holds them.
pub(crate) fn encode_rows(rows: &[ColdRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.iter().map(ColdRow::size).sum());
    out.extend(rows.iter().map(|r| r.doc));
    for r in rows {
        out.extend_from_slice(&r.series.to_le_bytes());
    }
    for r in rows {
        out.extend_from_slice(&r.bounds.to_le_bytes());
    }
    for r in rows {
        out.extend_from_slice(&r.at.to_le_bytes());
    }
    for r in rows {
        out.extend_from_slice(&r.flags().to_le_bytes());
    }
    let u64s = |out: &mut Vec<u8>, get: &dyn Fn(&ColdRow) -> Option<u64>| {
        for v in rows.iter().filter_map(get) {
            out.extend_from_slice(&v.to_le_bytes());
        }
    };
    u64s(&mut out, &|r| r.count);
    u64s(&mut out, &|r| r.sum.map(f64::to_bits));
    u64s(&mut out, &|r| r.min.map(f64::to_bits));
    u64s(&mut out, &|r| r.max.map(f64::to_bits));
    u64s(&mut out, &|r| r.last.map(f64::to_bits));
    u64s(&mut out, &|r| r.last_at.map(i64::cast_unsigned));
    u64s(&mut out, &|r| r.writers);
    u64s(&mut out, &|r| r.refused);
    for buckets in [true, false] {
        let all = rows.iter().filter_map(|r| {
            if buckets {
                r.buckets.as_deref()
            } else {
                r.exemplar.as_deref()
            }
        });
        for b in all {
            out.extend_from_slice(&u32::try_from(b.len()).unwrap_or(u32::MAX).to_le_bytes());
            out.extend_from_slice(b);
        }
    }
    out
}

/// The `n` rows of a block's columns `raw`, checked whole.
pub(crate) fn decode_rows(raw: &[u8], n: u32) -> Result<Vec<ColdRow>> {
    let n = n as usize;
    let mut r = Reader::new(raw);
    let docs = r.take(n)?;
    let mut rows: Vec<ColdRow> = docs
        .iter()
        .map(|&doc| ColdRow {
            doc,
            ..ColdRow::default()
        })
        .collect();
    for row in &mut rows {
        row.series = r.u64()?;
    }
    for row in &mut rows {
        row.bounds = r.u64()?;
    }
    for row in &mut rows {
        row.at = r.i64()?;
    }
    let mut flags = Vec::with_capacity(n);
    for _ in 0..n {
        let f = u16::from_le_bytes([r.u8()?, r.u8()?]);
        ensure!(f & !FLAGS == 0, "a row with flags {f:#x}");
        flags.push(f);
    }
    let on = |i: usize, flag: u16| flags[i] & flag != 0;
    let mut values = |r: &mut Reader<'_>, flag: u16, put: &mut dyn FnMut(&mut ColdRow, u64)| {
        for (i, row) in rows.iter_mut().enumerate() {
            if on(i, flag) {
                put(row, r.u64()?);
            }
        }
        anyhow::Ok(())
    };
    values(&mut r, COUNT, &mut |row, v| row.count = Some(v))?;
    values(&mut r, SUM, &mut |row, v| row.sum = Some(f64::from_bits(v)))?;
    values(&mut r, MIN, &mut |row, v| row.min = Some(f64::from_bits(v)))?;
    values(&mut r, MAX, &mut |row, v| row.max = Some(f64::from_bits(v)))?;
    values(&mut r, LAST, &mut |row, v| {
        row.last = Some(f64::from_bits(v));
    })?;
    values(&mut r, LAST_AT, &mut |row, v| {
        row.last_at = Some(v.cast_signed());
    })?;
    values(&mut r, WRITERS, &mut |row, v| row.writers = Some(v))?;
    values(&mut r, REFUSED, &mut |row, v| row.refused = Some(v))?;
    for (i, row) in rows.iter_mut().enumerate() {
        if on(i, BUCKETS) {
            row.buckets = Some(bytes(&mut r)?);
        }
    }
    for (i, row) in rows.iter_mut().enumerate() {
        if on(i, EXEMPLAR) {
            row.exemplar = Some(bytes(&mut r)?);
        }
    }
    ensure!(r.left() == 0, "{} bytes past a block's rows", r.left());
    Ok(rows)
}

fn bytes(r: &mut Reader<'_>) -> Result<Vec<u8>> {
    let len = r.u32()? as usize;
    Ok(r.take(len)?.to_vec())
}

/// A series document as a cold file keeps it: its dense id, whether it
/// is the noisy one, and its canonical key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SeriesEntry {
    pub(crate) id: u64,
    pub(crate) noisy: bool,
    pub(crate) key: Vec<u8>,
}

/// What the series frames of a `.dmh` hold: its series and the bounds
/// its rows use, by id.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Series {
    pub(crate) series: Vec<SeriesEntry>,
    pub(crate) bounds: Vec<(u64, Vec<u8>)>,
}

/// Adds series entry `e` to a series frame's bytes `out`.
pub(crate) fn put_series(out: &mut Vec<u8>, e: &SeriesEntry) {
    out.push(0);
    out.extend_from_slice(&e.id.to_le_bytes());
    out.push(u8::from(e.noisy));
    out.extend_from_slice(&u32::try_from(e.key.len()).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(&e.key);
}

/// Adds the bounds `bytes` of id `id` to a series frame's bytes `out`.
pub(crate) fn put_bounds(out: &mut Vec<u8>, id: u64, bytes: &[u8]) {
    out.push(1);
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Adds what one series frame's bytes `raw` hold to `into`.
pub(crate) fn decode_series(raw: &[u8], into: &mut Series) -> Result<()> {
    let mut r = Reader::new(raw);
    while r.left() > 0 {
        let tag = r.u8()?;
        let id = r.u64()?;
        match tag {
            0 => {
                let noisy = match r.u8()? {
                    0 => false,
                    1 => true,
                    n => bail!("a series entry's noisy byte of {n}"),
                };
                let key = bytes(&mut r)?;
                ensure!(
                    key.len() <= MAX_SERIES_KEY,
                    "a series key of {} bytes",
                    key.len()
                );
                into.series.push(SeriesEntry { id, noisy, key });
            }
            1 => {
                let b = bytes(&mut r)?;
                ensure!(b.len() <= 8 * MAX_BOUNDS, "bounds of {} bytes", b.len());
                into.bounds.push((id, b));
            }
            _ => bail!("a series entry tagged {tag}"),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "cold_format_tests.rs"]
mod tests;
