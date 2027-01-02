//! One segment opened to read beside the writer: its series documents
//! decoded, its bounds, hour markers and rows. What does not read is
//! skipped and counted, never the end of a read.

use super::Budget;
use crate::metrics::{
    Kind, SeriesKey,
    cold::{self, read::ColdSegment},
    row::Row,
    store::{self, Columns, Doc, Fields},
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use std::{
    collections::{BTreeSet, HashMap},
    ops::{Bound, ControlFlow},
    path::Path,
};
use tantivy::{
    COLLECT_BLOCK_BUFFER_LEN, DocAddress, DocSet as _, ReloadPolicy, Searcher, TERMINATED,
    TantivyDocument, Term,
    query::{BooleanQuery, EnableScoring, Query, RangeQuery, TermQuery},
    schema::{IndexRecordOption, Value as _},
};

/// A series document as a read needs it.
#[derive(Debug, Clone)]
pub struct SeriesDoc {
    /// The segment's dense id.
    pub id: u64,
    pub key: SeriesKey,
    pub noisy: bool,
}

/// A row a read matched, with its segment's dense ids.
#[derive(Debug, Clone)]
pub struct Matched {
    pub series: u64,
    pub bounds: u64,
    pub at: i64,
    pub row: Row,
}

/// The rows a read asks a segment for: of kind `doc`, of `project` and
/// `name`, with `at` in `[from, to)`, unix seconds.
#[derive(Debug, Clone, Copy)]
pub struct RowQuery<'a> {
    pub doc: Doc,
    pub project: i64,
    pub name: &'a str,
    pub from: i64,
    pub to: i64,
}

/// One segment opened to read, without a writer, beside one: a hot
/// index or the cold files it became.
pub struct Opened {
    pub day: Date,
    pub number: u32,
    source: Source,
}

enum Source {
    Hot(Hot),
    Cold(ColdSegment),
}

/// A hot segment's index opened to read.
struct Hot {
    searcher: Searcher,
    fields: Fields,
}

/// The segments of `day` under `root` with a commit, hot or cold, oldest
/// first: one without a commit yet holds nothing.
pub fn segments(root: &Path, day: Date) -> Result<Vec<u32>> {
    let mut all = cold::read::segments(root, day)?;
    all.extend(
        store::segments(root, day)?
            .into_iter()
            .map(|(number, _)| number)
            .filter(|n| store::segment_dir(root, day, *n).join("meta.json").exists()),
    );
    Ok(all.into_iter().collect())
}

fn term_u64(field: tantivy::schema::Field, v: u64) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_u64(field, v),
        IndexRecordOption::Basic,
    ))
}

impl Opened {
    /// Segment `number` of `day` under `root`, opened to read: its cold
    /// files once the cold turn committed, its hot index before. The
    /// commit is looked at first, and again when the hot index does not
    /// open, as the turn may commit and remove it in between.
    pub fn open(root: &Path, day: Date, number: u32) -> Result<Self> {
        let cold = || Source::Cold(ColdSegment::open(root, day, number));
        let source = if cold::read::is_cold(root, day, number) {
            cold()
        } else {
            match Hot::open(&store::segment_dir(root, day, number)) {
                Ok(hot) => Source::Hot(hot),
                Err(_) if cold::read::is_cold(root, day, number) => cold(),
                Err(e) => return Err(e),
            }
        };
        Ok(Self {
            day,
            number,
            source,
        })
    }

    /// Whether the read opened the segment's cold files.
    #[cfg(test)]
    pub(crate) fn is_cold(&self) -> bool {
        matches!(self.source, Source::Cold(_))
    }

    /// Gives `f` each series document of `project`, of `name` when given,
    /// until `f` breaks. Whether it read them all before `budget` passed
    /// and without a break, and the documents skipped: without a dense
    /// id, or with a key that does not read.
    pub fn series(
        &self,
        project: i64,
        name: Option<&str>,
        budget: &Budget,
        f: impl FnMut(SeriesDoc) -> ControlFlow<()>,
    ) -> Result<(bool, u64)> {
        match &self.source {
            Source::Hot(hot) => hot.series(project, name, budget, f),
            Source::Cold(cold) => Ok(cold.series(project, name, budget, f)),
        }
    }

    /// The explicit bounds of `project`'s rows by dense id, whether it
    /// read them all before `budget` passed, and the documents skipped:
    /// without an id, or with bounds that are not finite and strictly
    /// increasing. A row of a skipped id counts as a row without buckets.
    /// A hot segment's bounds documents are the segment's, not a
    /// project's, so a hot read has them all; a cold segment keeps those
    /// each project's rows use in its hour file.
    pub fn bounds(
        &self,
        project: i64,
        budget: &Budget,
    ) -> Result<(HashMap<u64, Vec<f64>>, bool, u64)> {
        match &self.source {
            Source::Hot(hot) => hot.bounds(budget),
            Source::Cold(cold) => Ok(cold.bounds(project, budget)),
        }
    }

    /// The hours in `[from, to)` with their marker: their hour rows are
    /// built, so their minute rows are not read. Every hour of a cold
    /// segment is built.
    pub fn marked(&self, from: i64, to: i64) -> Result<BTreeSet<i64>> {
        match &self.source {
            Source::Hot(hot) => hot.marked(from, to),
            Source::Cold(_) => Ok(ColdSegment::marked(from, to)),
        }
    }

    /// Gives `f` each row `q` asks for that `keep` keeps, given its dense
    /// series id and minute, with the kind it gives: only rows in the
    /// range are matched, and a row is decoded only once kept. Whether it
    /// read them all before `budget` passed, and the rows skipped: without
    /// `at` or a series id, or whose row does not decode.
    pub fn rows(
        &self,
        q: &RowQuery<'_>,
        budget: &Budget,
        keep: impl Fn(u64, i64) -> Option<Kind>,
        f: impl FnMut(Matched) -> Result<()>,
    ) -> Result<(bool, u64)> {
        match &self.source {
            Source::Hot(hot) => hot.rows(q, budget, keep, f),
            Source::Cold(cold) => cold.rows(q, budget, keep, f),
        }
    }
}

impl Hot {
    fn open(dir: &Path) -> Result<Self> {
        let open = || -> Result<Searcher> {
            let index = tantivy::Index::open_in_dir(dir)?;
            let reader = index
                .reader_builder()
                .reload_policy(ReloadPolicy::Manual)
                .try_into()?;
            Ok(reader.searcher())
        };
        let searcher = open().with_context(|| format!("reading {}", dir.display()))?;
        Ok(Self {
            searcher,
            fields: store::schema().1,
        })
    }

    /// The documents of kind `doc` of `project`, of `name` when given.
    fn query(&self, doc: Doc, project: Option<i64>, name: Option<&str>) -> Vec<Box<dyn Query>> {
        let f = &self.fields;
        let mut all = vec![term_u64(f.doc, doc.code())];
        if let Some(project) = project {
            all.push(term_u64(f.project, project.cast_unsigned()));
        }
        if let Some(name) = name {
            all.push(Box::new(TermQuery::new(
                Term::from_field_text(f.name, name),
                IndexRecordOption::Basic,
            )));
        }
        all
    }

    /// Calls `f` with each live document `query` matches, until `budget`
    /// passes or `f` breaks. Whether it read them all.
    fn each(
        &self,
        query: Vec<Box<dyn Query>>,
        budget: &Budget,
        mut f: impl FnMut(u32, &Columns, u32) -> Result<ControlFlow<()>>,
    ) -> Result<bool> {
        let query = BooleanQuery::intersection(query);
        let weight = query.weight(EnableScoring::disabled_from_searcher(&self.searcher))?;
        for (ord, reader) in self.searcher.segment_readers().iter().enumerate() {
            if budget.passed() {
                return Ok(false);
            }
            let ord = u32::try_from(ord)?;
            let c = Columns::of(reader)?;
            let alive = reader.alive_bitset();
            let mut docs = weight.scorer(reader, 1.0)?;
            let mut buffer = [0; COLLECT_BLOCK_BUFFER_LEN];
            while docs.doc() != TERMINATED {
                let n = docs.fill_buffer(&mut buffer);
                for &d in &buffer[..n] {
                    if alive.is_none_or(|a| a.is_alive(d)) && f(ord, &c, d)?.is_break() {
                        return Ok(false);
                    }
                }
                if docs.doc() != TERMINATED && budget.passed() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// The bytes field `field` of document `d` stores.
    fn stored(&self, ord: u32, d: u32, field: tantivy::schema::Field) -> Result<Option<Vec<u8>>> {
        let doc: TantivyDocument = self.searcher.doc(DocAddress::new(ord, d))?;
        Ok(doc
            .get_first(field)
            .and_then(|v| v.as_bytes())
            .map(<[u8]>::to_vec))
    }

    /// Gives `f` each series document of `project`, of `name` when given,
    /// until `f` breaks. Whether it read them all before `budget` passed
    /// and without a break, and the documents skipped: without a dense
    /// id, or with a key that does not read.
    fn series(
        &self,
        project: i64,
        name: Option<&str>,
        budget: &Budget,
        mut f: impl FnMut(SeriesDoc) -> ControlFlow<()>,
    ) -> Result<(bool, u64)> {
        let query = self.query(Doc::Series, Some(project), name);
        let mut skipped = 0;
        let all = self.each(query, budget, |ord, c, d| {
            let id = Columns::u64(c.series.as_ref(), d);
            let bytes = self.stored(ord, d, self.fields.key)?;
            let key = bytes.as_deref().and_then(SeriesKey::decode);
            let (Some(id), Some(key)) = (id, key) else {
                skipped += 1;
                return Ok(ControlFlow::Continue(()));
            };
            Ok(f(SeriesDoc {
                id,
                key,
                noisy: Columns::u64(c.noisy.as_ref(), d) == Some(1),
            }))
        })?;
        Ok((all, skipped))
    }

    /// The explicit bounds of the segment by dense id, whether it read
    /// them all before `budget` passed, and the documents skipped:
    /// without an id, or with bounds that are not finite and strictly
    /// increasing. A row of a skipped id counts as a row without buckets.
    /// Bounds documents are the segment's, not a project's: their id is a
    /// fast field only, and which ids a read needs is known only once its
    /// rows are read, so the budget is what bounds this.
    fn bounds(&self, budget: &Budget) -> Result<(HashMap<u64, Vec<f64>>, bool, u64)> {
        let query = self.query(Doc::Bounds, None, None);
        let mut out = HashMap::new();
        let mut skipped = 0;
        let all = self.each(query, budget, |ord, c, d| {
            let id = Columns::u64(c.bounds_id.as_ref(), d);
            let bytes = self.stored(ord, d, self.fields.bounds)?;
            match (id, bytes.as_deref().and_then(bounds_of)) {
                (Some(id), Some(b)) => {
                    out.insert(id, b);
                }
                _ => skipped += 1,
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok((out, all, skipped))
    }

    /// The hours in `[from, to)` with their marker: their hour rows are
    /// built, so their minute rows are not read.
    fn marked(&self, from: i64, to: i64) -> Result<BTreeSet<i64>> {
        let query = self.query(Doc::HourBuilt, None, None);
        let mut out = BTreeSet::new();
        self.each(query, &Budget::unbounded(), |_, c, d| {
            if let Some(at) = c.at.as_ref().and_then(|a| a.first(d))
                && (from..to).contains(&at)
            {
                out.insert(at);
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(out)
    }

    /// Gives `f` each row `q` asks for that `keep` keeps, given its dense
    /// series id and minute, with the kind it gives: only rows in the
    /// range are matched, and a row is decoded only once kept. Whether it
    /// read them all before `budget` passed, and the rows skipped: without
    /// `at` or a series id, or whose row does not decode.
    fn rows(
        &self,
        q: &RowQuery<'_>,
        budget: &Budget,
        keep: impl Fn(u64, i64) -> Option<Kind>,
        mut f: impl FnMut(Matched) -> Result<()>,
    ) -> Result<(bool, u64)> {
        if q.from >= q.to {
            return Ok((true, 0));
        }
        let mut query = self.query(q.doc, Some(q.project), Some(q.name));
        let at = self.fields.at;
        query.push(Box::new(RangeQuery::new(
            Bound::Included(Term::from_field_i64(at, q.from)),
            Bound::Excluded(Term::from_field_i64(at, q.to)),
        )));
        let mut skipped = 0;
        let all = self.each(query, budget, |_, c, d| {
            let at = c.at.as_ref().and_then(|a| a.first(d));
            let (Some(at), Some(series)) = (at, Columns::u64(c.series.as_ref(), d)) else {
                skipped += 1;
                return Ok(ControlFlow::Continue(()));
            };
            let Some(kind) = keep(series, at).filter(|_| (q.from..q.to).contains(&at)) else {
                return Ok(ControlFlow::Continue(()));
            };
            let Ok(row) = c.row(kind, d, at) else {
                skipped += 1;
                return Ok(ControlFlow::Continue(()));
            };
            f(Matched {
                series,
                bounds: Columns::u64(c.bounds_id.as_ref(), d).unwrap_or(0),
                at,
                row,
            })?;
            Ok(ControlFlow::Continue(()))
        })?;
        Ok((all, skipped))
    }
}

/// Bounds as a bounds document stores them: 8 bytes each, little
/// endian, finite and strictly increasing, at most the limit, or none at
/// all, as an OTLP histogram of one bucket has. None otherwise.
pub(crate) fn bounds_of(bytes: &[u8]) -> Option<Vec<f64>> {
    let (chunks, rest) = bytes.as_chunks::<8>();
    if !rest.is_empty() || chunks.len() > crate::metrics::limits::MAX_BOUNDS {
        return None;
    }
    let b: Vec<f64> = chunks.iter().map(|c| f64::from_le_bytes(*c)).collect();
    let ok = b.iter().all(|v| v.is_finite()) && b.windows(2).all(|w| w[0] < w[1]);
    ok.then_some(b)
}

#[cfg(test)]
mod tests {
    use super::bounds_of;

    fn bytes(v: &[f64]) -> Vec<u8> {
        v.iter().flat_map(|b| b.to_le_bytes()).collect()
    }

    #[test]
    fn bounds_that_do_not_read_are_none() {
        assert_eq!(bounds_of(&bytes(&[1.0, 2.0])), Some(vec![1.0, 2.0]));
        assert_eq!(bounds_of(&bytes(&[2.0, 1.0])), None, "decreasing");
        assert_eq!(bounds_of(&bytes(&[1.0, 1.0])), None, "repeated");
        assert_eq!(bounds_of(&bytes(&[1.0, f64::INFINITY])), None, "infinite");
        assert_eq!(bounds_of(&bytes(&[f64::NAN])), None, "NaN");
        assert_eq!(bounds_of(&[0; 7]), None, "not a multiple of 8");
        assert_eq!(bounds_of(&[]), Some(Vec::new()), "one bucket, no bounds");
    }
}
