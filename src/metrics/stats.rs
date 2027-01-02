//! `metric_stats`: one aggregate of one metric over time, grouped. A
//! first pass reads the series documents of the range, newest day first,
//! and knows every series and group before a row is read, so the kind,
//! the groups and the size are refused up front; a second reads the rows,
//! minute or hour, segment by segment through each one's own ids, newest
//! day first, one segment open at a time, and folds them. A day the
//! budget cuts is left out whole, and the steps it left half read. See
//! "Queries" under "Metrics" in docs/design.md.

use super::{
    Exemplar, Kind, SeriesKey,
    hist::{Bound, Grid},
    read::{self, Budget, DAY, HOUR, MINUTE, Opened, RowQuery, closed_end, day_start, refuse},
    store::Doc,
};
use anyhow::Result;
use jiff::civil::Date;
use std::{collections::HashMap, path::Path};

#[path = "stats_catalog.rs"]
mod catalog;
#[path = "stats_fold.rs"]
mod fold;
#[path = "stats_plan.rs"]
mod plan;
use catalog::Catalog;
pub use plan::{Agg, CELLS, STEPS, Step};
use plan::{Plan, check, hours_only, plan};

/// The most values an answer holds, `other` included.
pub const MAX_VALUES: usize = 2_000;
/// The most groups a read may have.
pub const MAX_GROUPS: usize = 10_000;
/// The most keys of a `where`.
pub const MAX_WHERE: usize = 10;
/// The most values one key of a `where` lists.
pub const MAX_WHERE_VALUES: usize = 100;
/// The most keys of a `by`.
pub const MAX_BY: usize = 3;
/// The groups an answer shows unless asked for another number.
pub const LIMIT: usize = 10;
pub const MAX_LIMIT: usize = 50;
/// A reading counts for `last` this long after it was read, seconds.
pub const FRESH: i64 = 300;
/// What a read too large to answer is told.
pub const NARROW: &str = "narrow it: a coarser step, a shorter range, a lower limit or a where";

/// One key of a `where`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub key: String,
    pub cond: Cond,
}

/// What a `where` key asks of a series' value, compared as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cond {
    /// Equal to one of them: `{"http.route": "/checkout"}` is one.
    AnyOf(Vec<String>),
    /// None of them, or without the key: `{"!environment": "staging"}`.
    NoneOf(Vec<String>),
    /// With the key, any value: `{"region": "*"}`.
    Present,
}

/// A `metric_stats` call.
#[derive(Debug, Clone)]
pub struct StatsQuery {
    pub project: i64,
    pub name: String,
    pub kind: Option<Kind>,
    pub unit: Option<String>,
    pub filters: Vec<Filter>,
    pub agg: Agg,
    pub by: Vec<String>,
    /// Unix seconds; the last hour before `until` when left out.
    pub since: Option<i64>,
    /// Unix seconds; now when left out.
    pub until: Option<i64>,
    pub step: Step,
    pub limit: Option<usize>,
    /// The days of metrics the project keeps, which a read never reaches
    /// past.
    pub reach_days: i64,
}

/// A value of a step or of the whole range, and what it says when it is
/// a percentile that an open end leaves unsure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    /// The start of its step, unix seconds; `from` for a total.
    pub at: i64,
    pub value: f64,
    pub bound: Bound,
}

/// A group's values of the `by` keys, `None` for a series without one.
pub type GroupKey = Vec<Option<String>>;

/// One group of an answer, or the groups past the limit as one.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// The value of each `by` key, `None` for a series without it.
    pub key: GroupKey,
    pub total: Option<Reading>,
    /// The steps with a value, in order: a step with no rows has none.
    pub values: Vec<Reading>,
    pub exemplar: Option<Exemplar>,
}

/// A `metric_stats` answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub name: String,
    pub kind: Option<Kind>,
    pub unit: String,
    pub agg: Agg,
    /// The range read, unix seconds, rounded to the rows read and cut at
    /// the newest closed minute and the last whole step.
    pub from: i64,
    pub to: i64,
    /// Seconds, `None` for one number a group.
    pub step: Option<i64>,
    pub groups: Vec<Group>,
    pub other: Option<Group>,
    pub series: usize,
    /// The rows folded: those in the range, of the series the `where`
    /// matched.
    pub rows: u64,
    pub partial: bool,
    /// Nothing before it was read, when the budget cut the read.
    pub unscanned_to: Option<i64>,
    /// The rows of the metric's overflow series in the range, and 1 for
    /// one that only carries a `last` reading into it.
    pub overflow: u64,
    pub shared: bool,
    pub writers: u64,
    /// `explicit` or `log` for a percentile, as the rows' buckets were.
    pub from_buckets: Option<&'static str>,
    pub no_buckets: u64,
    /// Segments, documents and rows that did not read, left out.
    pub skipped: u64,
    pub at_least: Vec<Agg>,
    pub at_most: Vec<Agg>,
    pub unbounded: Vec<Agg>,
}

/// What the read makes of a series.
#[derive(Debug, Clone, Copy)]
struct Pick {
    /// Its group, `None` for an overflow series a `where` left out,
    /// read only to count `overflow`.
    group: Option<u32>,
    overflow: bool,
}

/// A segment's dense ids with their series and pick.
type Picks = HashMap<u64, (u32, Pick)>;

/// Answers `q` at `now`, unix seconds, from the metric directory `root`,
/// until `budget` passes. A query that cannot be answered is refused
/// with [`read::Refused`].
pub fn metric_stats(root: &Path, q: &StatsQuery, now: i64, budget: &Budget) -> Result<Stats> {
    check(q)?;
    let (since, until) = read::range((q.since, q.until), HOUR, now, q.reach_days)?;
    let end = closed_end(now);
    let carry = q.agg == Agg::Last && since < end && !hours_only(q, (since, until), now);
    let back = if carry { FRESH } else { 0 };
    let lo = (since.div_euclid(MINUTE) * MINUTE - back).max(read::reach_start(now, q.reach_days));
    let hi = ceil(until, HOUR).min(end);
    let cat = budget.share(|b| Catalog::read(root, q, (lo, hi), b))?;
    let Some(metric) = cat.metric(q)? else {
        return Ok(empty(q, (since.min(end), until.min(end)), &cat));
    };
    let m = cat.of(metric);
    let (kind, keys) = (m.kind, &m.keys);
    if !Agg::of(kind).contains(&q.agg) {
        let fit: Vec<&str> = Agg::of(kind).iter().map(|a| a.as_str()).collect();
        return refuse(format!(
            "{} does not fit a {}: use one of {}",
            q.agg.as_str(),
            kind.as_str(),
            fit.join(", ")
        ));
    }
    let series = cat.matched(metric);
    let plan = plan(q, (since, until), now, (keys.len(), series))?;
    let mut fold = fold::Fold::new(q.agg, kind, &plan);
    let (cut, skipped) = read_rows(root, q, &cat, metric, &plan, &mut fold, budget)?;
    // A catalog cut on a day the rows do not reach, as one the carry of
    // a `last` read before it knew its plan, leaves nothing out.
    let reach = plan.from - row_back(q.agg, &plan);
    let cat_cut = cat.cut.filter(|d| day_start(*d) + DAY > reach);
    let unscanned_to = (cut.or(cat_cut)).map(|d| kept_from(q.agg, &plan, day_start(d) + DAY));
    if let Some(at) = unscanned_to {
        fold.keep_from(at);
    }
    let mut stats = fold.answer(keys, q.limit.unwrap_or(LIMIT));
    stats.name.clone_from(&q.name);
    stats.kind = Some(kind);
    stats.unit.clone_from(&m.unit);
    stats.series = series;
    stats.skipped = cat.skipped + skipped;
    stats.partial |= unscanned_to.is_some() || stats.skipped > 0;
    stats.unscanned_to = unscanned_to;
    Ok(stats)
}

/// Where the answer of a read cut at `end`, the end of the newest day it
/// did not read whole, is whole from: for `last` of minute rows [`FRESH`]
/// past it, as a value before lacks the readings the cut day would carry
/// in; for a stepped read then the first step that starts at or after
/// that, as a step before it was half read; clamped to the range, so a
/// `none` of `last` the cut day could carry into keeps nothing.
fn kept_from(agg: Agg, plan: &Plan, end: i64) -> i64 {
    let end = end + row_back(agg, plan);
    let Some(step) = plan.step.filter(|_| plan.to > plan.from) else {
        return end.clamp(plan.from, plan.to);
    };
    (plan.from + ceil(end - plan.from, step)).clamp(plan.from, plan.to)
}

/// How far before `from` the rows of `plan` are read: [`FRESH`] for a
/// `last` of minute rows, which carries a reading in, else nothing.
fn row_back(agg: Agg, plan: &Plan) -> i64 {
    if agg == Agg::Last && !plan.hours {
        FRESH
    } else {
        0
    }
}

/// `at` rounded up to a multiple of `unit`.
fn ceil(at: i64, unit: i64) -> i64 {
    -(-at).div_euclid(unit) * unit
}

/// The answer of a name without a series in the range: nothing in it
/// has steps, so a cut is where its day ends.
fn empty(q: &StatsQuery, (from, to): (i64, i64), cat: &Catalog) -> Stats {
    Stats {
        name: q.name.clone(),
        kind: q.kind,
        unit: q.unit.clone().unwrap_or_default(),
        agg: q.agg,
        from,
        to,
        step: None,
        groups: Vec::new(),
        other: None,
        series: 0,
        rows: 0,
        partial: cat.cut.is_some() || cat.skipped > 0,
        unscanned_to: cat.cut.map(|d| (day_start(d) + DAY).clamp(from, to)),
        overflow: 0,
        shared: false,
        writers: 0,
        from_buckets: None,
        no_buckets: 0,
        skipped: cat.skipped,
        at_least: Vec::new(),
        at_most: Vec::new(),
        unbounded: Vec::new(),
    }
}

/// The text of `key`'s value in series `k`.
fn value(k: &SeriesKey, key: &str) -> Option<String> {
    let attrs = k.attrs().as_slice();
    let at = attrs.binary_search_by(|(a, _)| a.as_str().cmp(key)).ok()?;
    Some(attrs[at].1.text())
}

fn matches(k: &SeriesKey, f: &Filter) -> bool {
    let v = value(k, &f.key);
    match &f.cond {
        Cond::AnyOf(any) => v.is_some_and(|v| any.contains(&v)),
        Cond::NoneOf(none) => v.is_none_or(|v| !none.contains(&v)),
        Cond::Present => v.is_some(),
    }
}

/// Reads the rows of `plan` into `fold`, newest day first, each segment
/// through its own ids, a `last` of minute rows [`FRESH`] before `from`
/// as well. The day the budget cut it in, if it did, whose rows are left
/// out, and the rows skipped.
fn read_rows(
    root: &Path,
    q: &StatsQuery,
    cat: &Catalog,
    metric: u32,
    plan: &Plan,
    fold: &mut fold::Fold,
    budget: &Budget,
) -> Result<(Option<Date>, u64)> {
    if plan.from >= plan.to {
        return Ok((None, 0));
    }
    let range = (plan.from - row_back(q.agg, plan), plan.to);
    let (mut day, mut skipped) = (None, 0);
    for seg in &cat.segments {
        let d = seg.day;
        let start = day_start(d);
        if start >= range.1 || start + DAY <= range.0 {
            continue;
        }
        if day != Some(d) {
            fold.commit_day();
            day = Some(d);
        }
        let picks = cat.picks(seg, metric);
        if picks.is_empty() {
            continue;
        }
        if budget.passed() {
            fold.drop_day();
            return Ok((Some(d), skipped));
        }
        let Ok(opened) = Opened::open(root, d, seg.number) else {
            skipped += 1;
            continue;
        };
        let (all, s) = read_segment(&opened, q, &picks, plan, range, fold, budget)?;
        skipped += s;
        if !all {
            fold.drop_day();
            return Ok((Some(d), skipped));
        }
    }
    Ok((None, skipped))
}

/// Reads one segment's rows in `[lo, hi)`: minute rows for a minute
/// read; for an hour read, hour rows of its marked hours, minute rows of
/// the unmarked hours that can have them, and a gauge's minute rows of a
/// marked last hour for `shared`. Whether it read them all, and the rows
/// skipped.
fn read_segment(
    seg: &Opened,
    q: &StatsQuery,
    picks: &Picks,
    plan: &Plan,
    (lo, hi): (i64, i64),
    fold: &mut fold::Fold,
    budget: &Budget,
) -> Result<(bool, u64)> {
    let kind = fold.kind();
    let (bounds, mut skipped) = if kind == Kind::Histogram && q.agg.quantile().is_some() {
        let (bounds, all, skipped) = seg.bounds(q.project, budget)?;
        if !all {
            return Ok((false, skipped));
        }
        (bounds, skipped)
    } else {
        (HashMap::new(), 0)
    };
    let grid = |id: u64| match id {
        0 => Some(Grid::Log),
        id => bounds.get(&id).map(|b| Grid::Explicit(b)),
    };
    let day = day_start(seg.day);
    let (lo, hi) = (lo.max(day), hi.min(day + DAY));
    let rows = |doc, from, to| RowQuery {
        doc,
        project: q.project,
        name: &q.name,
        from,
        to,
    };
    let known = |id: u64, _| picks.contains_key(&id).then_some(kind);
    let mut add = |m: read::Matched, minute: bool| {
        let (series, pick) = picks[&m.series];
        fold.add(series, pick, &m, grid(m.bounds), minute)
    };
    if !plan.hours {
        let (all, s) = seg.rows(&rows(Doc::Minute, lo, hi), budget, known, |m| add(m, true))?;
        return Ok((all, skipped + s));
    }
    let marked = seg.marked(lo, hi)?;
    let built = |at: i64| marked.contains(&(at.div_euclid(HOUR) * HOUR));
    let hours = |id: u64, at: i64| known(id, at).filter(|_| built(at));
    let (all, s) = seg.rows(&rows(Doc::Hour, lo, hi), budget, hours, |m| add(m, false))?;
    skipped += s;
    if !all {
        return Ok((false, skipped));
    }
    for (from, to) in unmarked(lo.max(plan.minutes_from), hi, &marked) {
        let (all, s) = seg.rows(&rows(Doc::Minute, from, to), budget, known, |m| {
            add(m, true)
        })?;
        skipped += s;
        if !all {
            return Ok((false, skipped));
        }
    }
    if kind != Kind::Gauge {
        return Ok((true, skipped));
    }
    let matched = |id: u64, at: i64| {
        let picked = picks.get(&id).is_some_and(|(_, p)| p.group.is_some());
        (picked && built(at)).then_some(kind)
    };
    let last = rows(
        Doc::Minute,
        fold.shared_from().max(lo).max(plan.minutes_from),
        hi,
    );
    let (all, s) = seg.rows(&last, budget, matched, |m| {
        fold.writer(picks[&m.series].0, &m.row, m.at);
        Ok(())
    })?;
    Ok((all, skipped + s))
}

/// The runs of whole hours in `[lo, hi)` without a marker, as ranges.
fn unmarked(lo: i64, hi: i64, marked: &std::collections::BTreeSet<i64>) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    let mut at = ceil(lo, HOUR);
    while at < hi {
        if !marked.contains(&at) {
            match out.last_mut() {
                Some(run) if run.1 == at => run.1 = at + HOUR,
                _ => out.push((at, at + HOUR)),
            }
        }
        at += HOUR;
    }
    out
}

#[cfg(test)]
#[path = "stats_cut_tests.rs"]
mod cut_tests;
#[cfg(test)]
#[path = "stats_fixture.rs"]
pub(crate) mod fixture;
#[cfg(test)]
#[path = "stats_limit_tests.rs"]
mod limit_tests;
#[cfg(test)]
#[path = "stats_read_tests.rs"]
mod read_tests;
#[cfg(test)]
#[path = "stats_tests.rs"]
mod tests;
