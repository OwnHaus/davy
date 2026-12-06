//! Span search: the spans of a window that a query matches, newest first
//! or slowest first, across hot days, cold files and files behind stubs.
//! Newest first reads the days newest first and stops once the limit is
//! filled and no block left can hold a newer span; slowest first reads
//! every day of the window, but skips a cold block whose longest span is
//! shorter than the slowest kept so far. See "Queries" under "Traces" in
//! docs/design.md.

use super::{
    super::{
        StoredSpan,
        cold::{Columns, SpanFile},
        schema, stored,
    },
    BUDGET, ColdScan, bounds,
    cold::{Candidate, Pass, Read},
    days,
    text::Matcher,
};
use crate::{
    logs::store::cold::{
        parts::{Parts, retrying},
        source::Seg,
    },
    time::day_of,
};
use anyhow::Result;
use jiff::civil::Date;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ops::Bound,
    path::Path,
    time::{Duration, Instant},
};
use tantivy::{
    DocAddress, Order as By, Searcher, Term,
    collector::TopDocs,
    query::{BooleanQuery, Query, RangeQuery, TermQuery},
    schema::IndexRecordOption,
};

/// Which spans a search answers first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// By end, newest first.
    Newest,
    /// By duration, longest first.
    Slowest,
}

/// What a span search asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanQuery {
    pub project: Option<i64>,
    /// The window over the spans' ends, in nanoseconds, both included.
    pub since: i64,
    pub until: i64,
    /// A query in the span language, see [`check`](super::check).
    pub text: Option<String>,
    pub order: Order,
    pub limit: usize,
}

/// What a span search found.
#[derive(Debug, PartialEq)]
pub struct Spans {
    /// At most `limit` spans, in the order asked for.
    pub spans: Vec<StoredSpan>,
    /// What the search read of the cold tier, none when it read no cold
    /// file.
    pub cold: Option<ColdScan>,
    /// When the budget ran out or the store failed: spans that end at or
    /// before this nanosecond may be missing. Newest first leaves out
    /// those it found there, so a next page can start at it.
    pub unscanned_to: Option<i64>,
}

/// The spans `q` asks for under the trace directory `root`, reading cold
/// files for [`BUDGET`] at most.
pub fn search(root: &Path, q: &SpanQuery) -> Result<Spans> {
    search_for(root, q, BUDGET)
}

/// As [`search`], with a cold budget of `budget`.
pub fn search_for(root: &Path, q: &SpanQuery, budget: Duration) -> Result<Spans> {
    let m = Matcher::new(q.text.as_deref())?;
    let pass = RefCell::new(Pass::new("span search", Instant::now(), budget, q.until));
    let mut best = Best::new(q.order, q.limit);
    let mut cut = None;
    for day in window_days(root, q.since, q.until)?.into_iter().rev() {
        let filled = q.order == Order::Newest && best.full();
        if filled || q.limit == 0 || pass.borrow().unscanned_to().is_some() {
            break;
        }
        best = read_day(root, q, &m, &pass, day, &best)?;
        if let Some(at) = pass.borrow().unscanned_to() {
            cut = Some(match q.order {
                // What ends there or before is some, not all: left out.
                Order::Newest => {
                    best.cut(at);
                    at
                }
                // The rest of the day and every day before is unread.
                Order::Slowest => bounds(day).1.min(q.until),
            });
        }
    }
    Ok(Spans {
        spans: best.into_spans(),
        cold: pass.into_inner().finish(),
        unscanned_to: cut,
    })
}

/// The days with spans from the day of `since` to that of `until`,
/// oldest first.
pub(super) fn window_days(root: &Path, since: i64, until: i64) -> Result<Vec<Date>> {
    if since > until {
        return Ok(Vec::new());
    }
    let (first, last) = (day_of(since), day_of(until));
    let (all, _) = days(root)?;
    Ok(all
        .into_iter()
        .filter(|d| (first..=last).contains(d))
        .collect())
}

/// The part of `day` in the window `since..=until`.
pub(super) fn part(day: Date, since: i64, until: i64) -> (i64, i64) {
    let (start, end) = bounds(day);
    (since.max(start), until.min(end))
}

/// `best` with what `day` holds of `q`, read again when the day changed
/// under the read.
fn read_day(
    root: &Path,
    q: &SpanQuery,
    m: &Matcher,
    pass: &RefCell<Pass>,
    day: Date,
    best: &Best,
) -> Result<Best> {
    let saved = pass.borrow().info.clone();
    retrying(|| {
        pass.borrow_mut().info = saved.clone();
        let mut best = best.clone();
        let parts = Parts::of(root, day)?;
        if parts.hot {
            hot(root, day, q, m, &mut best)?;
        }
        cold(root, &parts, q, m, &mut pass.borrow_mut(), &mut best)?;
        parts.unchanged(root)?;
        Ok(best)
    })
}

/// The query of a day index: the window, the project and the text.
pub(super) fn day_query(q: (Option<i64>, (i64, i64)), m: &Matcher) -> BooleanQuery {
    let f = schema().1;
    let (project, (low, high)) = q;
    let mut must: Vec<Box<dyn Query>> = vec![Box::new(RangeQuery::new(
        Bound::Included(Term::from_field_i64(f.end, low)),
        Bound::Included(Term::from_field_i64(f.end, high)),
    ))];
    if let Some(p) = project {
        let term = Term::from_field_u64(f.project, p.cast_unsigned());
        must.push(Box::new(TermQuery::new(term, IndexRecordOption::Basic)));
    }
    must.extend(m.query());
    BooleanQuery::intersection(must)
}

/// Adds the best of the hot index of `day` to `best`.
fn hot(root: &Path, day: Date, q: &SpanQuery, m: &Matcher, best: &mut Best) -> Result<()> {
    let Some(searcher) = super::searcher(root, day)? else {
        return Ok(());
    };
    let query = day_query((q.project, part(day, q.since, q.until)), m);
    let top = TopDocs::with_limit(q.limit);
    let found: Vec<DocAddress> = match q.order {
        Order::Newest => searcher
            .search(&query, &top.order_by_fast_field::<i64>("end", By::Desc))?
            .into_iter()
            .map(|(_, a)| a)
            .collect(),
        Order::Slowest => searcher
            .search(&query, &top.order_by_fast_field::<u64>("dur", By::Desc))?
            .into_iter()
            .map(|(_, a)| a)
            .collect(),
    };
    offer(&searcher, found, best)
}

fn offer(searcher: &Searcher, found: Vec<DocAddress>, best: &mut Best) -> Result<()> {
    let f = schema().1;
    for at in found {
        best.offer(stored(searcher, &f, at)?);
    }
    Ok(())
}

/// Adds the best of the cold files of `parts` to `best`: blocks in the
/// order of what they may hold, until none left can beat what is kept.
fn cold(
    root: &Path,
    parts: &Parts,
    q: &SpanQuery,
    m: &Matcher,
    pass: &mut Pass,
    best: &mut Best,
) -> Result<()> {
    let (low, high) = part(parts.day, q.since, q.until);
    let wants = |f: &SpanFile<Seg>, i: usize| {
        let h = &f.footer.blocks[i].header;
        h.max_end >= low && h.min_end <= high && m.may_match(h)
    };
    let project = q.project.map(i64::cast_unsigned);
    let (mut files, mut candidates) = pass.open(root, parts, (project, (low, high)), wants)?;
    candidates.sort_by_key(|c| std::cmp::Reverse(best.most(c)));
    let mut scratch = Vec::new();
    for c in candidates {
        if !best.beaten_by(best.most(&c)) {
            break;
        }
        let by_columns =
            |cols: &Columns, i: usize| (low..=high).contains(&cols.ends[i]) && m.has_hints(cols, i);
        let by_raw = |cols: &_, i, raw: &[u8]| m.may_hold(cols, i, raw, &mut scratch);
        match pass.read(&mut files, c, |f, i| f.rows(i, by_columns, by_raw))? {
            Read::Stop => break,
            Read::Left => {}
            Read::Got(spans) => {
                for s in m.matching(spans)? {
                    best.offer(s);
                }
            }
        }
    }
    Ok(())
}

/// Where a span sorts: by end or by duration, then by end, trace and span
/// id, so two reads keep the same of equal spans.
type Key = (i128, i64, [u8; 16], [u8; 8]);

/// The best `limit` spans so far.
#[derive(Clone)]
struct Best {
    order: Order,
    limit: usize,
    kept: BTreeMap<Key, StoredSpan>,
}

impl Best {
    fn new(order: Order, limit: usize) -> Self {
        Self {
            order,
            limit,
            kept: BTreeMap::new(),
        }
    }

    fn key(&self, s: &StoredSpan) -> Key {
        let first = match self.order {
            Order::Newest => i128::from(s.end),
            Order::Slowest => i128::from(s.duration),
        };
        (first, s.end, s.trace_id, s.span_id)
    }

    fn full(&self) -> bool {
        self.kept.len() >= self.limit
    }

    /// The most a span of block `c` may sort by.
    fn most(&self, c: &Candidate) -> i128 {
        match self.order {
            Order::Newest => i128::from(c.header.max_end),
            Order::Slowest => i128::from(c.header.max_duration),
        }
    }

    /// Whether a span that sorts by `most` may still be kept.
    fn beaten_by(&self, most: i128) -> bool {
        !self.full() || self.kept.first_key_value().is_none_or(|(k, _)| most >= k.0)
    }

    fn offer(&mut self, s: StoredSpan) {
        if self.limit == 0 {
            return;
        }
        let key = self.key(&s);
        if self.full() && self.kept.first_key_value().is_some_and(|(k, _)| key <= *k) {
            return;
        }
        self.kept.insert(key, s);
        if self.kept.len() > self.limit {
            self.kept.pop_first();
        }
    }

    /// Leaves out the spans that end at `at` or before.
    fn cut(&mut self, at: i64) {
        self.kept.retain(|_, s| s.end > at);
    }

    fn into_spans(self) -> Vec<StoredSpan> {
        self.kept.into_values().rev().collect()
    }
}
