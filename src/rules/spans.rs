//! The read of a `span.latency` or `span.error_rate` rule: the spans of its
//! project that match its query in the window that ends at `now`, read as
//! `span_stats` reads them. See "The evaluator" in docs/design.md.

use super::{Condition, condition::Measure};
use crate::{
    event::Timestamp,
    logs::store::aggregate::Key,
    traces::store::query::{self, By, Group, Kept, Sort, StatsQuery},
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

const NS_PER_MS: u64 = 1_000_000;

/// The condition of a span rule.
#[derive(Clone, Debug)]
pub struct Spans {
    pub measure: Measure,
    /// Milliseconds or percent.
    pub threshold: u32,
    pub window_ms: i64,
    pub query: Option<String>,
    pub min_spans: u32,
}

/// What a span rule read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
    /// The spans that matched.
    pub spans: u64,
    /// The measure over them in its unit, rounded down, 0 for no span. It
    /// is at least the threshold exactly when the measure is, also where
    /// the histogram's p95 is up to 1% to the other side of it.
    pub value: i64,
    /// Spans that end up to here may be missing, in nanoseconds, where the
    /// budget or the store cut the read: it then proves nothing.
    pub unscanned_to_ns: Option<i64>,
}

impl Spans {
    /// The read of `condition`, None for a kind that reads no span.
    #[must_use]
    pub fn of(condition: &Condition) -> Option<Self> {
        match condition {
            Condition::Spans {
                measure,
                threshold,
                window,
                query,
                min_spans,
            } => Some(Self {
                measure: *measure,
                threshold: *threshold,
                window_ms: window.ms(),
                query: query.clone(),
                min_spans: *min_spans,
            }),
            _ => None,
        }
    }

    /// The stats of project `project` over the window that ends at `now`.
    /// Retention is not asked: it keeps whole days, and a window is an
    /// hour at most.
    fn stats(&self, project: i64, now: Timestamp) -> StatsQuery {
        StatsQuery {
            project: Some(project),
            since: (now - self.window_ms).saturating_mul(1_000_000),
            until: now.saturating_mul(1_000_000),
            text: self.query.iter().cloned().collect(),
            by: By::Project,
            sort: Sort::Count,
            top: 1,
            values: vec![Key::Num(project.cast_unsigned())],
            kept: Kept::default(),
        }
    }

    /// What the evaluator compares with the threshold, 0 when fewer spans
    /// than the rule wants matched, which no threshold is.
    #[must_use]
    pub fn counted(&self, read: &Read) -> i64 {
        if read.spans < u64::from(self.min_spans) {
            0
        } else {
            read.value
        }
    }
}

/// Reads the spans of `rule` for project `project` under `root` at `now`,
/// for `budget` at most. A zero budget reads nothing. An error of the span
/// index is returned, and the caller counts it as a cut read.
pub fn read(
    root: &Path,
    project: i64,
    rule: &Spans,
    now: Timestamp,
    budget: Duration,
) -> anyhow::Result<Read> {
    let began = Instant::now();
    let mut q = rule.stats(project, now);
    let (group, unscanned_to_ns) = group(root, &q, budget)?;
    let Some(g) = group else {
        return Ok(Read {
            spans: 0,
            value: 0,
            unscanned_to_ns,
        });
    };
    let mut read = Read {
        spans: g.count,
        value: value(rule.measure, &g),
        unscanned_to_ns,
    };
    if unscanned_to_ns.is_none() && rule.measure == Measure::Latency && near(g.p95, rule.threshold)
    {
        // A span stored between the two reads is in the second alone, which
        // the next pass puts right.
        q.text.push(format!("duration:>={}ms", rule.threshold));
        let left = budget.saturating_sub(began.elapsed());
        let (slow, unscanned) = self::group(root, &q, left)?;
        let under = g.count.saturating_sub(slow.map_or(0, |g| g.count));
        let threshold = i64::from(rule.threshold);
        read.value = if under < (95 * g.count).div_ceil(100) {
            read.value.max(threshold)
        } else {
            read.value.min(threshold - 1)
        };
        read.unscanned_to_ns = unscanned;
    }
    Ok(read)
}

/// The one group `q` asks for, None when no span matched, and up to where
/// spans may be missing from it.
fn group(
    root: &Path,
    q: &StatsQuery,
    budget: Duration,
) -> anyhow::Result<(Option<Group>, Option<i64>)> {
    if budget.is_zero() {
        return Ok((None, Some(q.until)));
    }
    let mut stats = query::stats_for(root, q, budget)?;
    Ok((stats.groups.pop(), stats.unscanned_to))
}

/// Whether the histogram's `p95`, at most 1% from the exact one, is too
/// close to `threshold` milliseconds to say which side the exact one is
/// on: within 2%, which leaves room for the rounding.
fn near(p95: u64, threshold: u32) -> bool {
    let threshold = u64::from(threshold) * NS_PER_MS;
    p95.abs_diff(threshold) <= threshold / 50
}

/// `measure` of the spans in `g`, rounded down. A whole threshold is
/// reached by a number when it is by the one rounded down.
fn value(measure: Measure, g: &Group) -> i64 {
    let n = match measure {
        Measure::Latency => g.p95 / NS_PER_MS,
        Measure::ErrorRate => g
            .errors
            .saturating_mul(100)
            .checked_div(g.count)
            .unwrap_or_default(),
    };
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[cfg(test)]
#[path = "spans_tests.rs"]
mod tests;
