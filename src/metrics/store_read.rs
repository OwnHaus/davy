//! Reading a metric segment back: its maps when it opens, and the rows
//! and marks it committed, which hour builds and tests read.

use super::{Doc, Info, Segment, hour_of};
use crate::logs::store::cold::format::Reader;
use crate::metrics::{
    Bounds, HashKey, Kind,
    cold::format::ColdRow,
    hist,
    row::{Picked, Row, decode_exemplar},
};
use anyhow::{Context as _, Result};
use tantivy::{
    DocAddress, ReloadPolicy, Searcher, SegmentReader, TantivyDocument,
    columnar::{BytesColumn, Column},
    schema::Value as _,
};

/// A row as a segment committed it.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    pub doc: Doc,
    pub project: i64,
    pub series: u64,
    pub bounds: u64,
    /// Unix seconds.
    pub at: i64,
    pub row: Row,
}

fn searcher(segment: &Segment) -> Result<Searcher> {
    index_searcher(&segment.index)
}

pub(crate) fn index_searcher(index: &tantivy::Index) -> Result<Searcher> {
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    Ok(reader.searcher())
}

/// The live documents of a segment reader with their `doc` code.
pub(crate) fn docs(
    reader: &SegmentReader,
) -> Result<impl Iterator<Item = (u32, Option<u64>)> + '_> {
    let kinds: Column<u64> = reader
        .fast_fields()
        .column_opt("doc")?
        .context("no doc column")?;
    let alive = reader.alive_bitset();
    Ok((0..reader.max_doc())
        .filter(move |d| alive.is_none_or(|a| a.is_alive(*d)))
        .map(move |d| (d, kinds.first(d))))
}

/// Rebuilds `segment`'s maps from its series and bounds documents, under
/// `key`, and reads which hours have markers and which minute rows.
pub(super) fn rebuild(segment: &mut Segment, key: &HashKey) -> Result<()> {
    let searcher = searcher(segment)?;
    let mut series: Vec<(u64, i64, Vec<u8>, String, Kind, bool)> = Vec::new();
    for (ord, reader) in searcher.segment_readers().iter().enumerate() {
        let ff = reader.fast_fields();
        let project: Option<Column<u64>> = ff.column_opt("project")?;
        let id: Option<Column<u64>> = ff.column_opt("series")?;
        let at: Option<Column<i64>> = ff.column_opt("at")?;
        let noisy: Option<Column<u64>> = ff.column_opt("noisy")?;
        let bounds_id: Option<Column<u64>> = ff.column_opt("bounds_id")?;
        let first = |c: &Option<Column<u64>>, d| c.as_ref().and_then(|c| c.first(d));
        for (d, kind) in docs(reader)? {
            let at = at.as_ref().and_then(|c| c.first(d));
            match kind {
                Some(0) => {
                    let stored: TantivyDocument =
                        searcher.doc(DocAddress::new(u32::try_from(ord)?, d))?;
                    let (name, kind, key) = series_doc(segment, &stored)?;
                    series.push((
                        first(&id, d).context("a series document without its id")?,
                        first(&project, d).unwrap_or(0).cast_signed(),
                        key,
                        name,
                        kind,
                        first(&noisy, d) == Some(1),
                    ));
                }
                Some(3) => {
                    let stored: TantivyDocument =
                        searcher.doc(DocAddress::new(u32::try_from(ord)?, d))?;
                    let id = first(&bounds_id, d).context("bounds without an id")?;
                    let bounds = bounds_doc(segment, &stored)?;
                    let hash = Bounds::new(&bounds, key).map_or(0, |b| b.id());
                    segment.remember_bounds(hash, id, bounds.into());
                }
                Some(1) => {
                    segment.unbuilt.insert(hour_of(at.unwrap_or(0)));
                }
                Some(4) => {
                    segment.marked.insert(at.unwrap_or(0));
                }
                Some(5) if first(&project, d) == Some(0) => {
                    segment.last_mark = segment.last_mark.max(at);
                }
                _ => {}
            }
        }
    }
    for hour in &segment.marked {
        segment.unbuilt.remove(hour);
    }
    series.sort_by_key(|s| (s.0, s.5));
    for (id, project, key_bytes, name, kind, noisy) in series {
        let mut bytes = project.to_le_bytes().to_vec();
        bytes.extend_from_slice(&key_bytes);
        let slot = usize::try_from(id)?.checked_sub(1).context("series id 0")?;
        if slot == segment.info.len() {
            segment.map_bytes += super::SERIES_ENTRY + name.len();
            segment.info.push(Info {
                project,
                name: name.into(),
                kind,
                noisy,
            });
            segment.series.insert(key.hash(&bytes), id);
        } else if let Some(info) = segment.info.get_mut(slot) {
            info.noisy |= noisy;
        }
    }
    Ok(())
}

fn series_doc(segment: &Segment, d: &TantivyDocument) -> Result<(String, Kind, Vec<u8>)> {
    let key = d
        .get_first(segment.fields.key)
        .and_then(|v| v.as_bytes())
        .context("a series document without its key")?;
    // The canonical encoding begins with the kind and the name.
    let mut r = Reader::new(key);
    let code = r.u8()?;
    let kind = Kind::from_code(code).with_context(|| format!("a series of kind {code}"))?;
    let len = usize::try_from(r.varint()?)?;
    let name = String::from_utf8(r.take(len)?.to_vec()).context("a series name not UTF-8")?;
    Ok((name, kind, key.to_vec()))
}

fn bounds_doc(segment: &Segment, d: &TantivyDocument) -> Result<Vec<f64>> {
    let bytes = d
        .get_first(segment.fields.bounds)
        .and_then(|v| v.as_bytes())
        .context("a bounds document without its bounds")?;
    Ok(bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| f64::from_le_bytes(*c))
        .collect())
}

/// The committed rows of `segment` of kind `doc` with `at` in
/// `[from, to)`, unix seconds, in order.
pub fn rows(segment: &Segment, doc: Doc, from: i64, to: i64) -> Result<Vec<Stored>> {
    let mut out = Vec::new();
    each(segment, doc, from, to, |s| out.push(s))?;
    out.sort_by_key(|s| (s.at, s.series, s.bounds));
    Ok(out)
}

/// Gives `f` each committed row of `segment` of kind `doc` with `at` in
/// `[from, to)`, unix seconds, as it reads it, in no set order: an hour
/// build folds them as they come and never holds them all.
pub fn each(
    segment: &Segment,
    doc: Doc,
    from: i64,
    to: i64,
    mut f: impl FnMut(Stored),
) -> Result<()> {
    let searcher = searcher(segment)?;
    for reader in searcher.segment_readers() {
        let c = Columns::of(reader)?;
        for (d, kind) in docs(reader)? {
            if kind != Some(doc.code()) {
                continue;
            }
            let Some(at) = c.at.as_ref().and_then(|a| a.first(d)) else {
                continue;
            };
            if !(from..to).contains(&at) {
                continue;
            }
            let series = Columns::u64(c.series.as_ref(), d).unwrap_or(0);
            let Some(info) = segment.series_info(series) else {
                continue;
            };
            f(Stored {
                doc,
                project: info.project,
                series,
                bounds: Columns::u64(c.bounds_id.as_ref(), d).unwrap_or(0),
                at,
                row: c.row(info.kind, d, at)?,
            });
        }
    }
    Ok(())
}

/// The committed minute marks of `segment`: project, minute and refused
/// requests, in order.
pub fn marks(segment: &Segment) -> Result<Vec<(i64, i64, Option<u64>)>> {
    let searcher = searcher(segment)?;
    let mut out = Vec::new();
    for reader in searcher.segment_readers() {
        let c = Columns::of(reader)?;
        for (d, kind) in docs(reader)? {
            if kind == Some(Doc::Mark.code()) {
                let at = c.at.as_ref().and_then(|a| a.first(d)).unwrap_or(0);
                let project = Columns::u64(c.project.as_ref(), d)
                    .unwrap_or(0)
                    .cast_signed();
                out.push((project, at, Columns::u64(c.refused.as_ref(), d)));
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// The latest server mark of the newest ended segment of `day` under the
/// metric directory `root`, read without a writer: a start that finds no
/// hot segment, as after a roll or a cold turn, marks nothing up to it
/// again.
pub fn last_ended_mark(root: &std::path::Path, day: jiff::civil::Date) -> Result<Option<i64>> {
    let segments = super::segments(root, day)?;
    let Some((number, _)) = segments.iter().rev().find(|(_, ended)| *ended) else {
        return Ok(None);
    };
    let dir = super::segment_dir(root, day, *number);
    let read = || -> Result<Option<i64>> {
        let searcher = index_searcher(&tantivy::Index::open_in_dir(&dir)?)?;
        let mut last = None;
        for reader in searcher.segment_readers() {
            let c = Columns::of(reader)?;
            for (d, kind) in docs(reader)? {
                if kind == Some(Doc::Mark.code()) && Columns::u64(c.project.as_ref(), d) == Some(0)
                {
                    last = last.max(c.at.as_ref().and_then(|a| a.first(d)));
                }
            }
        }
        Ok(last)
    };
    read().with_context(|| format!("reading {}", dir.display()))
}

/// Feeds `each` the project and the canonical key of each series
/// document of `day` under the metric directory `root`, segment by
/// segment in the order they were written, read without a writer: what a
/// start rebuilds the series book from. A segment that does not read is
/// left out and the next read; the errors of those, or of a day whose
/// segments do not list, are returned.
pub fn day_series(
    root: &std::path::Path,
    day: jiff::civil::Date,
    mut each: impl FnMut(i64, &[u8]),
) -> Vec<anyhow::Error> {
    let key = super::schema().1.key;
    let segments = match super::segments(root, day) {
        Ok(segments) => segments,
        Err(e) => return vec![e],
    };
    let mut errors = Vec::new();
    for (number, _) in segments {
        let dir = super::segment_dir(root, day, number);
        let mut read = || -> Result<()> {
            let searcher = index_searcher(&tantivy::Index::open_in_dir(&dir)?)?;
            for (ord, reader) in searcher.segment_readers().iter().enumerate() {
                let c = Columns::of(reader)?;
                for (d, kind) in docs(reader)? {
                    if kind != Some(Doc::Series.code()) {
                        continue;
                    }
                    let stored: TantivyDocument =
                        searcher.doc(DocAddress::new(u32::try_from(ord)?, d))?;
                    let bytes = (stored.get_first(key).and_then(|v| v.as_bytes()))
                        .context("a series document without its key")?;
                    let project = Columns::u64(c.project.as_ref(), d).unwrap_or(0);
                    each(project.cast_signed(), bytes);
                }
            }
            Ok(())
        };
        if let Err(e) = read().with_context(|| format!("reading {}", dir.display())) {
            errors.push(e);
        }
    }
    errors
}

/// The columns a row is read from.
pub(crate) struct Columns {
    pub(crate) project: Option<Column<u64>>,
    pub(crate) series: Option<Column<u64>>,
    pub(crate) bounds_id: Option<Column<u64>>,
    pub(crate) at: Option<Column<i64>>,
    pub(crate) noisy: Option<Column<u64>>,
    count: Option<Column<u64>>,
    sum: Option<Column<f64>>,
    min: Option<Column<f64>>,
    max: Option<Column<f64>>,
    last: Option<Column<f64>>,
    last_at: Option<Column<i64>>,
    pub(crate) writers: Option<Column<u64>>,
    refused: Option<Column<u64>>,
    buckets: Option<BytesColumn>,
    exemplar: Option<BytesColumn>,
}

impl Columns {
    pub(crate) fn of(reader: &SegmentReader) -> Result<Self> {
        let ff = reader.fast_fields();
        Ok(Self {
            project: ff.column_opt("project")?,
            series: ff.column_opt("series")?,
            bounds_id: ff.column_opt("bounds_id")?,
            at: ff.column_opt("at")?,
            noisy: ff.column_opt("noisy")?,
            count: ff.column_opt("count")?,
            sum: ff.column_opt("sum")?,
            min: ff.column_opt("min")?,
            max: ff.column_opt("max")?,
            last: ff.column_opt("last")?,
            last_at: ff.column_opt("last_at")?,
            writers: ff.column_opt("writers")?,
            refused: ff.column_opt("refused")?,
            buckets: ff.bytes("buckets")?,
            exemplar: ff.bytes("exemplar")?,
        })
    }

    pub(crate) fn u64(c: Option<&Column<u64>>, d: u32) -> Option<u64> {
        c.and_then(|c| c.first(d))
    }

    fn f64(c: Option<&Column<f64>>, d: u32) -> Option<f64> {
        c.and_then(|c| c.first(d))
    }

    fn bytes(c: Option<&BytesColumn>, d: u32) -> Result<Option<Vec<u8>>> {
        let Some(c) = c else { return Ok(None) };
        let Some(ord) = c.term_ords(d).next() else {
            return Ok(None);
        };
        let mut out = Vec::new();
        c.ord_to_bytes(ord, &mut out)?;
        Ok(Some(out))
    }

    pub(crate) fn row(&self, kind: Kind, d: u32, at: i64) -> Result<Row> {
        self.cold(d, at)?.row(kind)
    }

    /// Document `d` at `at` as a cold file keeps it: what each field
    /// stores, each only when it has one.
    pub(crate) fn cold(&self, d: u32, at: i64) -> Result<ColdRow> {
        Ok(ColdRow {
            doc: 0,
            series: Self::u64(self.series.as_ref(), d).unwrap_or(0),
            bounds: Self::u64(self.bounds_id.as_ref(), d).unwrap_or(0),
            at,
            count: Self::u64(self.count.as_ref(), d),
            sum: Self::f64(self.sum.as_ref(), d),
            min: Self::f64(self.min.as_ref(), d),
            max: Self::f64(self.max.as_ref(), d),
            last: Self::f64(self.last.as_ref(), d),
            last_at: self.last_at.as_ref().and_then(|c| c.first(d)),
            writers: Self::u64(self.writers.as_ref(), d),
            refused: Self::u64(self.refused.as_ref(), d),
            buckets: Self::bytes(self.buckets.as_ref(), d)?,
            exemplar: Self::bytes(self.exemplar.as_ref(), d)?,
        })
    }
}

impl ColdRow {
    /// The row of kind `kind` these fields hold, read the same from a hot
    /// segment and a cold file.
    pub(crate) fn row(&self, kind: Kind) -> Result<Row> {
        let mut row = Row::empty(kind);
        row.count = self.count.unwrap_or(0);
        row.sum = self.sum;
        row.min = self.min;
        row.max = self.max;
        row.last = self.last;
        row.last_at = self.last_at;
        row.writers = self.writers.unwrap_or(0);
        if let Some(b) = &self.buckets {
            row.buckets = hist::decode(b)?;
        }
        row.exemplar = (self.exemplar.as_deref())
            .and_then(decode_exemplar)
            .map(|exemplar| Picked {
                at: self.at.saturating_mul(1_000_000_000),
                exemplar,
            });
        Ok(row)
    }
}
