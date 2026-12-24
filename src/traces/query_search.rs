//! Span search: the spans of a window that a query matches, newest first
//! or slowest first, across hot days, cold files and files behind stubs.
//! Newest first reads the days newest first and stops once the limit is
//! filled and no block left can hold a newer span; slowest first reads
//! every day of the window, but skips a cold block whose longest span is
//! shorter than the slowest kept so far. A day's hot index is ranked by
//! its fast fields before any document is loaded, ties broken as cold
//! ones once loaded ([`Top`]), and read under the same budget as the cold
//! files. See "Queries" under "Traces" in docs/design.md.

use super::{
    super::{
        StoredSpan,
        cold::{Columns, SpanFile, format::TAGS},
        schema, stored,
    },
    BUDGET, ColdScan, Kept, Only, bounds,
    cold::{Candidate, Pass, Read},
    days,
    deadline::{Deadline, each},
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
    DocAddress, Term,
    query::{BooleanQuery, EnableScoring, Occur, Query, RangeQuery},
    schema::Schema,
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
    /// Queries in the span language, see [`check`](super::check): a
    /// span matches every one. Each is read on its own, so one cannot
    /// close the group of another.
    pub text: Vec<String>,
    pub order: Order,
    /// At most [`MAX_LIMIT`]; more is read as that.
    pub limit: usize,
    /// What retention keeps: the search answers nothing else.
    pub kept: Kept,
}

/// The most spans a search answers.
pub const MAX_LIMIT: usize = 500;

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
    let m = Matcher::all(&q.text)?;
    let q = &SpanQuery {
        limit: q.limit.min(MAX_LIMIT),
        ..q.clone()
    };
    let began = Instant::now();
    let pass = RefCell::new(Pass::new("span search", began, budget, q.until));
    let deadline = Deadline::new(began, budget);
    let mut best = Best::new(q.order, q.limit);
    let mut cut = None;
    for day in window_days(root, q.since, q.until)?.into_iter().rev() {
        let filled = q.order == Order::Newest && best.full();
        if filled || q.limit == 0 || pass.borrow().unscanned_to().is_some() {
            break;
        }
        let (read, whole) = read_day(root, (q, &m, deadline), &pass, day, &best)?;
        best.merge(read);
        let stopped = (!whole).then(|| bounds(day).1.min(q.until));
        if let Some(at) = stopped.or(pass.borrow().unscanned_to()) {
            cut = Some(match q.order {
                // What ends there or before is some, not all: left out.
                Order::Newest => {
                    best.cut(at);
                    at
                }
                // The rest of the day and every day before is unread.
                Order::Slowest => bounds(day).1.min(q.until),
            });
            break;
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

/// What `day` holds of `q` that may beat `best`, read again when the day
/// changed under the read, and false when the deadline cut its hot index,
/// whose cold files are then not read.
fn read_day(
    root: &Path,
    (q, m, deadline): (&SpanQuery, &Matcher, Deadline),
    pass: &RefCell<Pass>,
    day: Date,
    best: &Best,
) -> Result<(Best, bool)> {
    let saved = pass.borrow().info.clone();
    retrying(|| {
        pass.borrow_mut().info = saved.clone();
        let mut read = best.floor();
        let parts = Parts::of(root, day)?;
        if parts.hot && !hot(root, day, (q, m, deadline), &mut read)? {
            return Ok((read, false));
        }
        cold(root, &parts, q, m, &mut pass.borrow_mut(), &mut read)?;
        parts.unchanged(root)?;
        Ok((read, true))
    })
}

/// The query of a day index of schema `day`: the window, the projects
/// and the text.
pub(super) fn day_query(
    (only, (low, high)): (&Only, (i64, i64)),
    m: &Matcher,
    day: &Schema,
) -> BooleanQuery {
    let f = schema().1;
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(
        Occur::Must,
        Box::new(RangeQuery::new(
            Bound::Included(Term::from_field_i64(f.end, low)),
            Bound::Included(Term::from_field_i64(f.end, high)),
        )),
    )];
    clauses.extend(only.clauses());
    clauses.extend(m.query(day).into_iter().map(|q| (Occur::Must, q)));
    BooleanQuery::new(clauses)
}

/// Adds the best of the hot index of `day` to `best`: the matches are
/// ranked by their fast fields and only those kept are loaded. Returns
/// false, having added nothing, when `deadline` passed first.
fn hot(
    root: &Path,
    day: Date,
    (q, m, deadline): (&SpanQuery, &Matcher, Deadline),
    best: &mut Best,
) -> Result<bool> {
    let Some(searcher) = super::searcher(root, day)? else {
        return Ok(true);
    };
    let only = Only::of(q.project, &q.kept, day);
    let window = (&only, part(day, q.since, q.until));
    let query = day_query(window, m, searcher.schema());
    let weight = query.weight(EnableScoring::disabled_from_searcher(&searcher))?;
    let mut top = Top::new(q.limit);
    for (ord, seg) in (0..).zip(searcher.segment_readers()) {
        let fast = seg.fast_fields();
        let (end, dur) = (fast.i64("end")?, fast.u64("dur")?);
        let whole = each(seg, weight.as_ref(), deadline, |doc| {
            let e = end.first(doc).unwrap_or(i64::MIN);
            let first = match q.order {
                Order::Newest => i128::from(e),
                Order::Slowest => i128::from(dur.first(doc).unwrap_or(0)),
            };
            top.offer((first, e), DocAddress::new(ord, doc));
            Ok(())
        })?;
        m.unread()?;
        if !whole {
            return Ok(false);
        }
    }
    let f = schema().1;
    for at in top.into_addresses() {
        best.offer(stored(&searcher, &f, at)?);
    }
    Ok(true)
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
    let only = Only::of(q.project, &q.kept, parts.day);
    let (mut files, mut candidates) = pass.open(root, parts, (&only, (low, high)), wants)?;
    candidates.sort_by_key(|c| std::cmp::Reverse(best.most(c)));
    let mut scratch = Vec::new();
    for c in candidates {
        if !best.beaten_by(best.most(&c)) {
            break;
        }
        let by_columns =
            |cols: &Columns, i: usize| (low..=high).contains(&cols.ends[i]) && m.has_hints(cols, i);
        let by_raw = |cols: &_, i, raw: &[u8]| m.may_hold(cols, i, raw, &mut scratch);
        let tags = c.header.bits & TAGS != 0;
        match pass.read(&mut files, c, |f, i| f.rows(i, by_columns, by_raw))? {
            Read::Stop => break,
            Read::Left => {}
            Read::Got(spans) => {
                for s in m.matching(spans, tags)? {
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
struct Best {
    order: Order,
    limit: usize,
    kept: BTreeMap<Key, StoredSpan>,
    /// What a span must beat, for a day read against the best of the days
    /// before it.
    floor: Option<Key>,
}

impl Best {
    fn new(order: Order, limit: usize) -> Self {
        Self {
            order,
            limit,
            kept: BTreeMap::new(),
            floor: None,
        }
    }

    /// An empty best that keeps only what may beat this one.
    fn floor(&self) -> Self {
        let floor = self
            .full()
            .then(|| self.kept.first_key_value().map(|(k, _)| *k));
        Self {
            floor: floor.flatten().max(self.floor),
            ..Self::new(self.order, self.limit)
        }
    }

    /// Takes in what a day read against [`floor`](Self::floor) kept.
    fn merge(&mut self, other: Self) {
        for s in other.kept.into_values() {
            self.offer(s);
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
        self.floor.is_none_or(|f| most >= f.0)
            && (!self.full() || self.kept.first_key_value().is_none_or(|(k, _)| most >= k.0))
    }

    fn offer(&mut self, s: StoredSpan) {
        if self.limit == 0 {
            return;
        }
        let key = self.key(&s);
        if self.floor.is_some_and(|f| key <= f) {
            return;
        }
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

/// The hot matches of a day that may be among the best `limit`, by their
/// key and end alone: every group of equal key and end above the lowest
/// group kept, and at most `limit` of that one. [`Best`] then breaks ties
/// by trace and span id as it does cold, unless more than `limit` spans
/// tie on both key and end.
struct Top {
    limit: usize,
    len: usize,
    kept: BTreeMap<(i128, i64), Vec<DocAddress>>,
}

impl Top {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            len: 0,
            kept: BTreeMap::new(),
        }
    }

    fn offer(&mut self, key: (i128, i64), at: DocAddress) {
        let low = self.kept.first_key_value().map(|(k, _)| *k);
        if self.limit == 0 || (self.len >= self.limit && low.is_some_and(|low| key < low)) {
            return;
        }
        let group = self.kept.entry(key).or_default();
        if group.len() >= self.limit {
            return;
        }
        group.push(at);
        self.len += 1;
        // The lowest group goes once the others hold `limit`.
        while let Some(lowest) = self.kept.first_entry() {
            let n = lowest.get().len();
            if self.len - n < self.limit {
                break;
            }
            lowest.remove();
            self.len -= n;
        }
    }

    fn into_addresses(self) -> impl Iterator<Item = DocAddress> {
        self.kept.into_values().flatten()
    }
}
