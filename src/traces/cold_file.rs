//! Writes and reads one cold span file, see [`super::format`].

use super::{
    super::StoredSpan,
    block::{Builder, Columns, RowTags, attributes, attributes_of},
    bloom,
    format::{
        BlockKind, Entry, Footer, HEAD, HEAD_LEN, HEADER, Header, MAX_FOOTER, Meta, TRAILER,
        TRAILER_LEN, check_head, head,
    },
};
use crate::logs::store::cold::{
    Checked,
    file::Source,
    format::{Reader, checksum},
    source::Seg,
    stub::open_regular,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value};
use std::{
    fs::File,
    io::{BufWriter, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

/// A cold span file being written. Rows go in oldest first, each into the
/// open block of its kind.
pub(crate) struct Writer {
    out: BufWriter<File>,
    at: u64,
    open: [Builder; 3],
    blocks: Vec<Entry>,
    blooms: u64,
    compressor: zstd::bulk::Compressor<'static>,
    block_bytes: usize,
    rows: u64,
    min_end: i64,
    max_end: i64,
}

impl Writer {
    /// Starts a new file at `path`, which must not exist, compressed at
    /// zstd `level`, a block closed past `block_bytes` decompressed.
    pub(crate) fn create(path: &Path, level: i32, block_bytes: usize) -> Result<Self> {
        let file = File::options()
            .write(true)
            .create_new(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        let mut out = BufWriter::with_capacity(1 << 20, file);
        out.write_all(&head())?;
        Ok(Self {
            out,
            at: HEAD,
            open: Default::default(),
            blocks: Vec::new(),
            blooms: 0,
            compressor: zstd::bulk::Compressor::new(level)?,
            block_bytes,
            rows: 0,
            min_end: i64::MAX,
            max_end: i64::MIN,
        })
    }

    pub(crate) fn push(&mut self, span: &StoredSpan) -> Result<()> {
        let kind = BlockKind::of(
            span.status == crate::traces::SpanStatus::Error,
            span.segment,
        );
        let attributes = if span.attributes.is_empty() {
            Vec::new()
        } else {
            serde_json::to_vec(&span.attributes)?
        };
        let tags = RowTags::of(span);
        let b = &self.open[kind as usize];
        if b.rows() > 0 && (b.raw() >= self.block_bytes || !b.fits(span, &attributes, &tags)) {
            self.flush(kind)?;
        }
        let b = &mut self.open[kind as usize];
        ensure!(
            b.fits(span, &attributes, &tags),
            "a span of {} bytes of attributes does not fit in a block",
            attributes.len()
        );
        b.push(span, &attributes, &tags);
        self.rows += 1;
        self.min_end = self.min_end.min(span.end);
        self.max_end = self.max_end.max(span.end);
        Ok(())
    }

    fn flush(&mut self, kind: BlockKind) -> Result<()> {
        let b = &mut self.open[kind as usize];
        let mut ids = std::mem::take(&mut b.trace_ids);
        let (mut header, columns, attrs) = b.take(kind);
        let bloom = bloom::build(&mut ids);
        let columns_frame = self.compressor.compress(&columns)?;
        let attributes_frame = self.compressor.compress(&attrs)?;
        header.columns_raw = u32::try_from(columns.len())?;
        header.columns_len = u32::try_from(columns_frame.len())?;
        header.attributes_raw = u32::try_from(attrs.len())?;
        let mut bytes = Vec::with_capacity(HEADER);
        header.encode(&mut bytes);
        self.out.write_all(&bytes)?;
        self.out.write_all(&columns_frame)?;
        self.out.write_all(&attributes_frame)?;
        let len = HEADER + columns_frame.len() + attributes_frame.len();
        let len = u32::try_from(len).context("a block over 4 GiB")?;
        self.blooms += bloom.len() as u64;
        ensure!(
            self.blooms <= MAX_FOOTER / 2,
            "the blooms of the day pass what a footer may hold"
        );
        self.blocks.push(Entry {
            offset: self.at,
            len,
            columns_checksum: checksum(&columns_frame),
            attributes_checksum: checksum(&attributes_frame),
            header,
            bloom,
        });
        self.at += u64::from(len);
        Ok(())
    }

    /// Writes the open blocks and the footer and syncs the file. Returns
    /// its size.
    pub(crate) fn finish(mut self, meta: Meta) -> Result<u64> {
        ensure!(self.rows > 0, "a cold span file needs a row");
        for kind in BlockKind::ALL {
            if self.open[kind as usize].rows() > 0 {
                self.flush(kind)?;
            }
        }
        let footer = Footer {
            meta,
            rows: self.rows,
            min_end: self.min_end,
            max_end: self.max_end,
            blocks: std::mem::take(&mut self.blocks),
        }
        .encode();
        ensure!(
            footer.len() as u64 <= MAX_FOOTER,
            "a footer of {} bytes",
            footer.len()
        );
        self.out.write_all(&footer)?;
        self.out.write_all(&head())?;
        self.out
            .write_all(&u32::try_from(footer.len())?.to_le_bytes())?;
        let file = self
            .out
            .into_inner()
            .map_err(std::io::IntoInnerError::into_error)?;
        file.sync_all()?;
        Ok(self.at + footer.len() as u64 + TRAILER)
    }
}

/// A cold span file open for reading. Its footer is checked; each block
/// is checked when it is read. What it allocates is bounded by the
/// format's limits, whatever the bytes say.
pub(crate) struct SpanFile<S = File> {
    source: S,
    pub(crate) footer: Footer,
    decompressor: zstd::bulk::Decompressor<'static>,
}

impl SpanFile {
    /// Opens the file at `path`. Only a regular file is read: a symlink is
    /// not followed and a FIFO does not hold up the reader.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::open_as(path, |f| f)
    }
}

impl<S: Source> SpanFile<S> {
    /// As [`SpanFile::open`], reading through the source `wrap` makes of
    /// the file.
    pub(crate) fn open_as(path: &Path, wrap: impl FnOnce(File) -> S) -> Result<Self> {
        Self::read(wrap(open_regular(path)?))
    }

    /// Reads the head, trailer and footer of `source`.
    pub(crate) fn read(source: S) -> Result<Self> {
        let len = source.size()?;
        ensure!(len >= HEAD + TRAILER, "a cold span file of {len} bytes");
        let mut start = [0; HEAD_LEN];
        source.read_at(&mut start, 0)?;
        let version = check_head(&start)?;
        let mut trailer = [0; TRAILER_LEN];
        source.read_at(&mut trailer, len - TRAILER)?;
        ensure!(
            check_head(&trailer[..HEAD_LEN])? == version,
            "a head and a trailer of different versions"
        );
        let footer_len = footer_len(&trailer);
        ensure!(
            footer_len <= MAX_FOOTER && footer_len <= len - HEAD - TRAILER,
            "a footer of {footer_len} bytes in a file of {len}"
        );
        let end = len - TRAILER - footer_len;
        let mut bytes = vec![0; usize::try_from(footer_len)?];
        source.read_at(&mut bytes, end)?;
        let footer = Footer::decode(&bytes, end)?;
        footer.check_version(version)?;
        Ok(Self {
            source,
            footer,
            decompressor: zstd::bulk::Decompressor::new()?,
        })
    }

    /// The columns of block `i`, read without its attributes frame,
    /// checked and decompressed into at most the size its header claims.
    pub(crate) fn columns(&mut self, i: usize) -> Result<Columns> {
        let e = &self.footer.blocks[i];
        let (h, offset, sum) = (e.header, e.offset, e.columns_checksum);
        let mut bytes = vec![0; h.attributes_at()];
        self.source.read_at(&mut bytes, offset)?;
        self.check_header(i, &bytes)?;
        let frame = &bytes[HEADER..];
        self.check_sum(i, frame, sum, "columns")?;
        let raw = self.inflate(i, frame, h.columns_raw)?;
        Columns::decode(&raw, &h).with_context(|| format!("block {i}"))
    }

    /// The columns of block `i` and the attributes of each of its rows.
    pub(crate) fn block(&mut self, i: usize) -> Result<(Columns, Vec<Map<String, Value>>)> {
        let bytes = self.checked(i)?;
        let h = self.footer.blocks[i].header;
        let at = h.attributes_at();
        let raw = self.inflate(i, &bytes[HEADER..at], h.columns_raw)?;
        let columns = Columns::decode(&raw, &h).with_context(|| format!("block {i}"))?;
        let raw = self.inflate(i, &bytes[at..], h.attributes_raw)?;
        let attrs = attributes(&raw, h.rows).with_context(|| format!("block {i}"))?;
        Ok((columns, attrs))
    }

    fn inflate(&mut self, i: usize, frame: &[u8], raw: u32) -> Result<Vec<u8>> {
        let out = self
            .decompressor
            .decompress(frame, raw as usize)
            .with_context(|| format!("decompressing block {i}"))?;
        ensure!(
            out.len() == raw as usize,
            "block {i} holds {} bytes, its header says {raw}",
            out.len()
        );
        Ok(out)
    }

    /// Block `i` as stored, its header and both checksums checked against
    /// the footer, still compressed.
    pub(crate) fn checked(&self, i: usize) -> Result<Vec<u8>> {
        let e = &self.footer.blocks[i];
        let mut bytes = vec![0; usize::try_from(e.len)?];
        self.source.read_at(&mut bytes, e.offset)?;
        self.check_header(i, &bytes)?;
        let at = e.header.attributes_at();
        self.check_sum(i, &bytes[HEADER..at], e.columns_checksum, "columns")?;
        self.check_sum(i, &bytes[at..], e.attributes_checksum, "attributes")?;
        Ok(bytes)
    }

    fn check_header(&self, i: usize, bytes: &[u8]) -> Result<()> {
        let e = &self.footer.blocks[i];
        let same = Header::decode(&mut Reader::new(&bytes[..HEADER])).is_ok_and(|h| h == e.header);
        if !same {
            self.source.forget();
        }
        ensure!(same, "block {i}'s header differs from the footer");
        Ok(())
    }

    fn check_sum(&self, i: usize, frame: &[u8], sum: u64, what: &str) -> Result<()> {
        let same = checksum(frame) == sum;
        if !same {
            self.source.forget();
        }
        ensure!(same, "block {i}'s {what} checksum does not match");
        Ok(())
    }

    /// Fails unless the file says it is of `day` and `project`, the day
    /// and project its path gives, and its ends lie within that UTC day.
    /// Each block's lie within the file's, as the footer checked.
    pub(crate) fn belongs(&self, day: jiff::civil::Date, project: u64) -> Result<()> {
        let meta = self.footer.meta;
        ensure!(
            meta.project == project,
            "a file of project {} under project {project}",
            meta.project
        );
        ensure!(
            meta.day == yyyymmdd(day),
            "a file of day {} under {day}",
            meta.day
        );
        let start = crate::time::midnight(day);
        let end = day
            .tomorrow()
            .map_or(i64::MAX, |d| crate::time::midnight(d) - 1);
        ensure!(
            start <= self.footer.min_end && self.footer.max_end <= end,
            "the file's ends lie outside {day}"
        );
        Ok(())
    }

    /// The spans of trace `id` in the file, and how many blocks were read
    /// for them: only those whose bloom lets the id through.
    pub(crate) fn trace(&mut self, id: &[u8; 16]) -> Result<(Vec<StoredSpan>, usize)> {
        let mut spans = Vec::new();
        let mut read = 0;
        for i in 0..self.footer.blocks.len() {
            if !self.may_hold(i, id) {
                continue;
            }
            read += 1;
            spans.extend(self.trace_in(i, id)?);
        }
        Ok((spans, read))
    }

    /// Whether block `i` may hold a span of trace `id`, by its bloom.
    pub(crate) fn may_hold(&self, i: usize, id: &[u8; 16]) -> bool {
        bloom::may_hold(&self.footer.blocks[i].bloom, id)
    }

    /// The spans of trace `id` in block `i`, checked whole. The attributes
    /// frame is decompressed only when a row is of the trace, as the bloom
    /// lets other blocks through, and only those rows are parsed.
    pub(crate) fn trace_in(&mut self, i: usize, id: &[u8; 16]) -> Result<Vec<StoredSpan>> {
        self.rows(i, |c, row| &c.trace_ids[row] == id, |_, _, _| true)
    }

    /// The spans of block `i`, checked whole, whose columns `by_columns`
    /// takes and then whose raw attributes `by_raw` takes. The attributes
    /// frame is decompressed only when a row passed the columns, and only
    /// the rows that pass both are parsed.
    pub(crate) fn rows(
        &mut self,
        i: usize,
        mut by_columns: impl FnMut(&Columns, usize) -> bool,
        mut by_raw: impl FnMut(&Columns, usize, &[u8]) -> bool,
    ) -> Result<Vec<StoredSpan>> {
        let project = self.footer.meta.project;
        let bytes = self.checked(i)?;
        let h = self.footer.blocks[i].header;
        let at = h.attributes_at();
        let raw = self.inflate(i, &bytes[HEADER..at], h.columns_raw)?;
        let columns = Columns::decode(&raw, &h).with_context(|| format!("block {i}"))?;
        let passed: Vec<bool> = (0..h.rows as usize)
            .map(|row| by_columns(&columns, row))
            .collect();
        if !passed.contains(&true) {
            return Ok(Vec::new());
        }
        let raw = self.inflate(i, &bytes[at..], h.attributes_raw)?;
        let keep = |row: usize, json: &[u8]| passed[row] && by_raw(&columns, row, json);
        let attrs = attributes_of(&raw, h.rows, keep).with_context(|| format!("block {i}"))?;
        Ok(attrs
            .into_iter()
            .map(|(row, a)| columns.span(row, project, a))
            .collect())
    }
}

/// `davy doctor` checks cold span files as it checks cold log files.
impl Checked for SpanFile<Seg> {
    fn read(seg: Seg) -> Result<Self> {
        SpanFile::read(seg)
    }

    fn blocks(&self) -> usize {
        self.footer.blocks.len()
    }

    fn belongs(&self, day: jiff::civil::Date, project: u64) -> Result<()> {
        SpanFile::belongs(self, day, project)
    }

    fn check(&self, i: usize) -> Result<()> {
        self.checked(i).map(drop)
    }
}

/// The footer length a trailer gives.
pub(crate) fn footer_len(trailer: &[u8; TRAILER_LEN]) -> u64 {
    u64::from(u32::from_le_bytes([
        trailer[12],
        trailer[13],
        trailer[14],
        trailer[15],
    ]))
}

/// A UTC day as the `YYYYMMDD` a footer holds.
pub(crate) fn yyyymmdd(day: jiff::civil::Date) -> u32 {
    let y = u32::try_from(day.year()).unwrap_or(0);
    let m = u32::try_from(day.month()).unwrap_or(0);
    let d = u32::try_from(day.day()).unwrap_or(0);
    y * 10_000 + m * 100 + d
}

#[cfg(test)]
#[path = "cold_file_tests.rs"]
mod tests;
