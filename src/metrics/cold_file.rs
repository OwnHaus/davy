//! Writes and reads one cold metric file, see [`super::format`].

use super::format::{
    Block, ColdRow, Footer, Frame, HEAD, HEAD_LEN, MAX_BLOCK_ROWS, MAX_FOOTER, MAX_FRAME_BYTES,
    MAX_SERIES_BYTES, Meta, Part, Series, SeriesEntry, TRAILER, TRAILER_LEN, check_head,
    decode_rows, decode_series, encode_rows, head, put_bounds, put_series,
};
use crate::{
    logs::store::cold::{
        Checked, Kind, file::Source, format::checksum, source::Seg, stub::open_regular,
    },
    traces::store::cold::{
        bloom,
        file::{footer_len, yyyymmdd},
    },
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{BufWriter, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

/// zstd's level for cold metric files, as for span files.
pub(crate) const LEVEL: i32 = 9;
/// A block closes past this many bytes decompressed.
pub(crate) const BLOCK_BYTES: usize = 1 << 20;

/// A cold metric file being written: its series and bounds first, then
/// its rows in the order they are read in.
pub(crate) struct Writer {
    out: BufWriter<File>,
    at: u64,
    compressor: zstd::bulk::Compressor<'static>,
    block_bytes: usize,
    series: Vec<Frame>,
    series_raw: Vec<u8>,
    blocks: Vec<Block>,
    open: Vec<ColdRow>,
    open_raw: usize,
    names: Vec<[u8; 16]>,
    pairs: Vec<[u8; 16]>,
    rows: u64,
    min_at: i64,
    max_at: i64,
    blooms: u64,
}

impl Writer {
    /// Starts a new file at `path`, which must not exist, compressed at
    /// zstd `level`, a frame closed past `block_bytes` decompressed.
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
            compressor: zstd::bulk::Compressor::new(level)?,
            block_bytes,
            series: Vec::new(),
            series_raw: Vec::new(),
            blocks: Vec::new(),
            open: Vec::new(),
            open_raw: 0,
            names: Vec::new(),
            pairs: Vec::new(),
            rows: 0,
            min_at: i64::MAX,
            max_at: i64::MIN,
            blooms: 0,
        })
    }

    /// Adds a series document, before any row.
    pub(crate) fn series(&mut self, e: &SeriesEntry) -> Result<()> {
        ensure!(self.rows == 0, "a series after the rows");
        put_series(&mut self.series_raw, e);
        self.series_frame(false)
    }

    /// Adds the bounds of id `id`, before any row.
    pub(crate) fn bounds(&mut self, id: u64, bytes: &[u8]) -> Result<()> {
        ensure!(self.rows == 0, "bounds after the rows");
        put_bounds(&mut self.series_raw, id, bytes);
        self.series_frame(false)
    }

    /// Writes the open series frame once it is full, or at all when `all`.
    fn series_frame(&mut self, all: bool) -> Result<()> {
        if self.series_raw.is_empty() || !all && self.series_raw.len() < self.block_bytes {
            return Ok(());
        }
        let raw = std::mem::take(&mut self.series_raw);
        let frame = self.frame(&raw)?;
        self.series.push(frame);
        let total: u64 = self.series.iter().map(|f| u64::from(f.raw)).sum();
        ensure!(
            total <= MAX_SERIES_BYTES,
            "series of {total} bytes, past what a file may hold"
        );
        Ok(())
    }

    /// Adds `row`, of the series whose name and `key=value` pairs have the
    /// bloom ids `name` and `pairs`, none for a mark.
    pub(crate) fn push(
        &mut self,
        row: ColdRow,
        name: Option<&[u8; 16]>,
        pairs: &[[u8; 16]],
    ) -> Result<()> {
        self.series_frame(true)?;
        let size = row.size();
        let full =
            self.open_raw + size > self.block_bytes || self.open.len() >= MAX_BLOCK_ROWS as usize;
        if !self.open.is_empty() && full {
            self.flush()?;
        }
        self.names.extend(name);
        self.pairs.extend_from_slice(pairs);
        self.rows += 1;
        self.min_at = self.min_at.min(row.at);
        self.max_at = self.max_at.max(row.at);
        self.open_raw += size;
        self.open.push(row);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let rows = std::mem::take(&mut self.open);
        self.open_raw = 0;
        let raw = encode_rows(&rows);
        let frame = self.frame(&raw)?;
        let names = bloom::build(&mut self.names);
        let pairs = bloom::build(&mut self.pairs);
        self.names.clear();
        self.pairs.clear();
        self.blooms += (names.len() + pairs.len()) as u64;
        ensure!(
            self.blooms <= MAX_FOOTER / 2,
            "the blooms of the file pass what a footer may hold"
        );
        self.blocks.push(Block {
            frame,
            rows: u32::try_from(rows.len())?,
            min_at: rows.iter().map(|r| r.at).min().unwrap_or(0),
            max_at: rows.iter().map(|r| r.at).max().unwrap_or(0),
            names,
            pairs,
        });
        Ok(())
    }

    /// Compresses and writes `raw` as the next frame.
    fn frame(&mut self, raw: &[u8]) -> Result<Frame> {
        ensure!(
            raw.len() <= MAX_FRAME_BYTES as usize,
            "a frame of {} bytes",
            raw.len()
        );
        let stored = self.compressor.compress(raw)?;
        self.out.write_all(&stored)?;
        let frame = Frame {
            offset: self.at,
            len: u32::try_from(stored.len())?,
            raw: u32::try_from(raw.len())?,
            checksum: checksum(&stored),
        };
        self.at += stored.len() as u64;
        Ok(frame)
    }

    /// Writes the open frames and the footer and syncs the file. Returns
    /// its size.
    pub(crate) fn finish(mut self, meta: Meta) -> Result<u64> {
        self.series_frame(true)?;
        if !self.open.is_empty() {
            self.flush()?;
        }
        ensure!(
            self.rows > 0 || !self.series.is_empty(),
            "a cold metric file needs a row or a series"
        );
        let (min_at, max_at) = if self.rows == 0 {
            (0, 0)
        } else {
            (self.min_at, self.max_at)
        };
        let footer = Footer {
            meta,
            rows: self.rows,
            min_at,
            max_at,
            series: std::mem::take(&mut self.series),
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

/// A cold metric file open for reading. Its footer is checked; each frame
/// is checked when it is read. What it allocates is bounded by the
/// format's limits, whatever the bytes say.
pub(crate) struct MetricFile<S = File> {
    source: S,
    pub(crate) footer: Footer,
    decompressor: zstd::bulk::Decompressor<'static>,
}

impl MetricFile {
    /// Opens the file at `path`. Only a regular file is read: a symlink is
    /// not followed and a FIFO does not hold up the reader.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::read(open_regular(path)?)
    }
}

impl<S: Source> MetricFile<S> {
    /// Reads the head, trailer and footer of `source`.
    pub(crate) fn read(source: S) -> Result<Self> {
        let len = source.size()?;
        ensure!(len >= HEAD + TRAILER, "a cold metric file of {len} bytes");
        let mut start = [0; HEAD_LEN];
        source.read_at(&mut start, 0)?;
        check_head(&start)?;
        let mut trailer = [0; TRAILER_LEN];
        source.read_at(&mut trailer, len - TRAILER)?;
        check_head(&trailer[..HEAD_LEN])?;
        let footer_len = footer_len(&trailer);
        ensure!(
            footer_len <= MAX_FOOTER && footer_len <= len - HEAD - TRAILER,
            "a footer of {footer_len} bytes in a file of {len}"
        );
        let end = len - TRAILER - footer_len;
        let mut bytes = vec![0; usize::try_from(footer_len)?];
        source.read_at(&mut bytes, end)?;
        let footer = Footer::decode(&bytes, end)?;
        Ok(Self {
            source,
            footer,
            decompressor: zstd::bulk::Decompressor::new()?,
        })
    }

    /// The series and bounds the file holds, every series frame checked.
    #[cfg(test)]
    pub(crate) fn series(&mut self) -> Result<Series> {
        let mut out = Series::default();
        for i in 0..self.footer.series.len() {
            let frame = self.series_frame(i)?;
            out.series.extend(frame.series);
            out.bounds.extend(frame.bounds);
        }
        Ok(out)
    }

    /// The series and bounds of series frame `i` alone, checked, so a read
    /// holds one frame at a time.
    pub(crate) fn series_frame(&mut self, i: usize) -> Result<Series> {
        let mut out = Series::default();
        let raw = self.inflate(self.footer.series[i], "series frame", i)?;
        decode_series(&raw, &mut out).with_context(|| format!("series frame {i}"))?;
        Ok(out)
    }

    /// The rows of block `i`, checked whole.
    pub(crate) fn block(&mut self, i: usize) -> Result<Vec<ColdRow>> {
        let b = &self.footer.blocks[i];
        let (frame, rows) = (b.frame, b.rows);
        let raw = self.inflate(frame, "block", i)?;
        decode_rows(&raw, rows).with_context(|| format!("block {i}"))
    }

    /// Frame `frame`, the `i`th `what`, read, checked and decompressed
    /// into at most the size its entry claims.
    fn inflate(&mut self, frame: Frame, what: &str, i: usize) -> Result<Vec<u8>> {
        let stored = self.stored(frame, what, i)?;
        let out = self
            .decompressor
            .decompress(&stored, frame.raw as usize)
            .with_context(|| format!("decompressing {what} {i}"))?;
        ensure!(
            out.len() == frame.raw as usize,
            "{what} {i} holds {} bytes, its entry says {}",
            out.len(),
            frame.raw
        );
        Ok(out)
    }

    /// Frame `frame` as stored, its checksum checked against the footer.
    fn stored(&self, frame: Frame, what: &str, i: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0; frame.len as usize];
        self.source.read_at(&mut bytes, frame.offset)?;
        let same = checksum(&bytes) == frame.checksum;
        if !same {
            self.source.forget();
        }
        ensure!(same, "{what} {i}'s checksum does not match");
        Ok(bytes)
    }

    /// Fails unless the file says it is of `day` and `project`, the day
    /// and project its path gives, and its rows lie within that UTC day.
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
        let start = crate::time::midnight(day) / 1_000_000_000;
        let inside = self.footer.rows == 0
            || start <= self.footer.min_at && self.footer.max_at < start + 86_400;
        ensure!(inside, "the file's rows lie outside {day}");
        Ok(())
    }

    /// Whether the file holds `part`.
    pub(crate) fn is(&self, part: Part) -> bool {
        self.footer.meta.part == part
    }

    /// Fails unless the file holds the part of the cold root of `kind` and
    /// is of segment `seq`, as its path says.
    pub(crate) fn fits(&self, kind: Kind, seq: u32) -> Result<()> {
        let part = if kind == Kind::MetricMinutes {
            Part::Minutes
        } else {
            Part::Hours
        };
        ensure!(self.is(part), "a file of another part");
        let meta = self.footer.meta;
        ensure!(
            meta.seq == seq,
            "a file of segment {} under segment {seq}",
            meta.seq
        );
        Ok(())
    }
}

/// `davy doctor` checks cold metric files as it checks cold log files:
/// the series frames first, then the blocks.
impl Checked for MetricFile<Seg> {
    fn read(seg: Seg) -> Result<Self> {
        MetricFile::read(seg)
    }

    fn blocks(&self) -> usize {
        self.footer.series.len() + self.footer.blocks.len()
    }

    fn belongs(&self, day: jiff::civil::Date, project: u64) -> Result<()> {
        MetricFile::belongs(self, day, project)
    }

    fn fits(&self, kind: Kind, seq: u32) -> Result<()> {
        MetricFile::fits(self, kind, seq)
    }

    fn check(&self, i: usize) -> Result<()> {
        let series = self.footer.series.len();
        match i.checked_sub(series) {
            None => self.stored(self.footer.series[i], "series frame", i),
            Some(b) => self.stored(self.footer.blocks[b].frame, "block", b),
        }
        .map(drop)
    }
}

#[cfg(test)]
#[path = "cold_file_tests.rs"]
mod tests;
