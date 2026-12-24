//! Span stats: the spans of a window that a query matches, grouped by
//! name, service, op, project, release, environment or an attribute,
//! with count, errors, percentiles, the longest and the total duration
//! of each group, across hot days, cold files and files behind stubs.
//! Days are read newest first, cold blocks newest first, until the
//! budget runs out or the store fails. See "Span stats" under "Traces" in docs/design.md.

use super::{
    BUDGET, ColdScan, Kept, Only, bounds, cohort,
    cold::Pass,
    deadline::Deadline,
    hist::Histogram,
    search::{part, window_days},
    stats_read as read,
    stats_tally::{Entry, Tally},
    text::Matcher,
};
use crate::logs::store::{
    aggregate::{Key, MAX_PATH_BYTES, MAX_PATH_PARTS, MAX_TOP},
    cold::parts::{Parts, retrying},
};
use crate::traces::tags;
use anyhow::{Result, ensure};
use std::{
    cmp::Ordering,
    path::Path,
    time::{Duration, Instant},
};

/// The most groups a call keeps.
pub const MAX_GROUPS: usize = 1_000;

/// What span stats group by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum By {
    Name,
    Service,
    Op,
    Project,
    /// A span's release by [`tags::release`], from the day's field or
    /// the block's column where it has one, else from its attributes.
    Release,
    /// A span's environment, as [`Release`](Self::Release) reads it.
    Environment,
    /// The path of an attribute, its parts split by dots, none empty.
    Attribute(String),
}

impl By {
    /// `name`, `service`, `op`, `project`, `release`, `environment` or
    /// `attributes.<path>`, the path at most [`MAX_PATH_PARTS`] parts and
    /// [`MAX_PATH_BYTES`], as a grouped log count takes it. The path of a
    /// span's release or environment is that one, so every spelling of it
    /// reads the same way.
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "name" => Self::Name,
            "service" => Self::Service,
            "op" => Self::Op,
            "project" => Self::Project,
            "release" => Self::Release,
            "environment" => Self::Environment,
            _ => match s.strip_prefix("attributes.").map(|p| p.replace("\\.", ".")) {
                Some(path) if path == tags::RELEASE_KEY => Self::Release,
                Some(path) if path == tags::ENVIRONMENT_KEY => Self::Environment,
                Some(path) if path.split('.').all(|p| !p.is_empty()) => {
                    let parts = path.split('.').count();
                    if parts > MAX_PATH_PARTS || path.len() > MAX_PATH_BYTES {
                        return Err(format!(
                            "cannot group by an attribute path of {parts} parts and {} bytes: a path has at most {MAX_PATH_PARTS} parts and {MAX_PATH_BYTES} bytes",
                            path.len()
                        ));
                    }
                    Self::Attribute(path)
                }
                _ => {
                    return Err(format!(
                        "cannot group by {s:?}: by takes name, service, op, project, release, environment or attributes.<path>, such as attributes.http.route"
                    ));
                }
            },
        })
    }

    /// The attribute a span's group is in, none for a field of its own.
    pub(super) fn path(&self) -> Option<&str> {
        match self {
            Self::Name | Self::Service | Self::Op | Self::Project => None,
            Self::Release => Some(tags::RELEASE_KEY),
            Self::Environment => Some(tags::ENVIRONMENT_KEY),
            Self::Attribute(path) => Some(path),
        }
    }
}

/// How span stats rank their groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    /// The slowest p95 first.
    P95,
    Count,
    /// The highest share of failed spans first.
    ErrorRate,
    /// The most time spent first.
    Total,
}

/// What a span stats call asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatsQuery {
    pub project: Option<i64>,
    /// The window over the spans' ends, in nanoseconds, both included.
    pub since: i64,
    pub until: i64,
    /// Queries in the span language, see [`check`](super::check): a
    /// span matches every one. Each is read on its own, so one cannot
    /// close the group of another.
    pub text: Vec<String>,
    pub by: By,
    pub sort: Sort,
    /// How many groups to list, 1 to [`MAX_TOP`].
    pub top: usize,
    /// The values to keep groups for, at most [`MAX_TOP`], none for every
    /// value. A span of another value, or of none, counts nowhere, so
    /// `other` and `missing` are 0. An attribute's values become a query
    /// of a quoted term each, which the index answers before the tally
    /// compares the values whole; projects become a project filter.
    pub values: Vec<Key>,
    /// What retention keeps: the call counts nothing else.
    pub kept: Kept,
}

/// One group of span stats. Durations are in nanoseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub key: Key,
    /// Spans of the group; all of them unless `up_to` is there.
    pub count: u64,
    /// The most spans it may have, when the count is a bound.
    pub up_to: Option<u64>,
    pub errors: u64,
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
    pub max: u64,
    pub total: u128,
    /// Whether the group came back after it was dropped, so every number
    /// but `up_to` is of the spans seen since.
    pub partial: bool,
    /// The durations the other numbers come from.
    pub hist: Histogram,
}

/// What span stats found.
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    /// Spans that matched and were read.
    pub total: u64,
    pub groups: Vec<Group>,
    /// Spans with a value not listed. Past the cap the counts listed are
    /// their lower ends, so this is the upper end.
    pub other: u64,
    /// Spans without the field.
    pub missing: u64,
    /// How many values the spans had, `None` past the cap.
    pub distinct: Option<u64>,
    /// The cap, when the spans had more values than it.
    pub capped: Option<usize>,
    /// The lowest and highest rate the spans counted were kept at, the
    /// SDK's sample rate times Davy's keep rate. None when no span was
    /// counted or some were stored before Davy kept the rate.
    pub sample_rate: Option<(f64, f64)>,
    /// What the call read of the cold tier, none when it read no cold
    /// file.
    pub cold: Option<ColdScan>,
    /// When the budget ran out or the store failed: spans that end at or
    /// before this nanosecond may be missing from every number.
    pub unscanned_to: Option<i64>,
}

/// The stats `q` asks for under the trace directory `root`, reading for
/// [`BUDGET`] at most.
pub fn stats(root: &Path, q: &StatsQuery) -> Result<Stats> {
    stats_for(root, q, BUDGET)
}

/// As [`stats`], with a budget of `budget` for the whole call.
pub fn stats_for(root: &Path, q: &StatsQuery, budget: Duration) -> Result<Stats> {
    capped_at(root, q, budget, MAX_GROUPS)
}

/// As [`stats_for`], keeping at most `cap` groups. A day that changes tier
/// under the read makes the call start again, within the same budget.
pub(super) fn capped_at(
    root: &Path,
    q: &StatsQuery,
    budget: Duration,
    cap: usize,
) -> Result<Stats> {
    ensure!(
        (1..=MAX_TOP).contains(&q.top),
        "top is 1 to {MAX_TOP}, not {}",
        q.top
    );
    ensure!(
        q.values.len() <= MAX_TOP,
        "values are at most {MAX_TOP}, not {}",
        q.values.len()
    );
    let m = Matcher::with(&q.text, cohort::cohort(&q.by, &q.values))?;
    let began = Instant::now();
    retrying(|| once(root, q, &m, (began, budget), cap))
}

fn once(
    root: &Path,
    q: &StatsQuery,
    m: &Matcher,
    (began, budget): (Instant, Duration),
    cap: usize,
) -> Result<Stats> {
    let mut pass = Pass::new("span stats", began, budget, q.until);
    let deadline = Deadline::new(began, budget);
    let mut tally = Tally::new(cap).keeping(&q.values);
    let among = cohort::projects(&q.by, &q.values);
    let mut cut = None;
    for day in window_days(root, q.since, q.until)?.into_iter().rev() {
        if pass.unscanned_to().is_some() {
            break;
        }
        let parts = Parts::of(root, day)?;
        let only = Only::of(q.project, &q.kept, day).among(&among);
        let window = (&only, part(day, q.since, q.until));
        if parts.hot && !read::hot(root, day, window, (m, &q.by), &mut tally, deadline)? {
            // Documents are read in no order of time, and the day's cold
            // files end inside it too.
            cut = Some(bounds(day).1.min(q.until));
            break;
        }
        read::cold(root, &parts, window, (m, &q.by), &mut pass, &mut tally)?;
        parts.unchanged(root)?;
    }
    let unscanned_to = cut.or(pass.unscanned_to());
    Ok(answer(tally, q, pass.finish(), unscanned_to))
}

/// The answer of a call that kept `tally`.
fn answer(
    tally: Tally,
    q: &StatsQuery,
    cold: Option<ColdScan>,
    unscanned_to: Option<i64>,
) -> Stats {
    let (total, missing, capped) = (tally.total, tally.missing, tally.capped());
    let sample_rate = tally.rates();
    let (kept, distinct) = tally.into_groups();
    let mut groups: Vec<Group> = kept.into_iter().map(|(key, e)| group(key, e)).collect();
    groups.sort_unstable_by(|a, b| rank(q.sort, a, b).then_with(|| a.key.cmp(&b.key)));
    groups.truncate(q.top);
    let listed: u64 = groups.iter().map(|g| g.count).sum();
    Stats {
        total,
        groups,
        other: total.saturating_sub(listed).saturating_sub(missing),
        missing,
        distinct,
        capped,
        sample_rate,
        cold,
        unscanned_to,
    }
}

fn group(key: Key, e: Entry) -> Group {
    Group {
        key,
        count: e.seen,
        up_to: (e.before > 0).then(|| e.upper()),
        errors: e.errors,
        p50: e.hist.percentile(50),
        p95: e.hist.percentile(95),
        p99: e.hist.percentile(99),
        max: e.hist.max(),
        total: e.total,
        partial: e.before > 0,
        hist: e.hist,
    }
}

/// Whether `a` lists before `b` by `sort`, the larger first.
fn rank(sort: Sort, a: &Group, b: &Group) -> Ordering {
    match sort {
        Sort::P95 => b.p95.cmp(&a.p95),
        Sort::Count => b.count.cmp(&a.count),
        // errors / count compared without division; a group has a span.
        Sort::ErrorRate => {
            let share = |g: &Group, other: &Group| u128::from(g.errors) * u128::from(other.count);
            share(b, a).cmp(&share(a, b))
        }
        Sort::Total => b.total.cmp(&a.total),
    }
}

#[cfg(test)]
#[path = "query_stats_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "query_stats_rate_tests.rs"]
mod rate_tests;

#[cfg(test)]
#[path = "query_stats_values_tests.rs"]
mod values_tests;

#[cfg(test)]
#[path = "query_stats_tags_tests.rs"]
pub(super) mod tags_tests;
