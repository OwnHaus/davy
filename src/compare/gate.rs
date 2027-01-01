//! The release gate: whether the release under test made things worse than
//! the one before it, by four checks with fixed limits. A pure function of
//! a finished comparison, so the tool, the CLI and the web UI give one
//! verdict. See "The release gate" in docs/design.md.

use super::view::{Cohort, PerSource};
use serde::Serialize;

/// The fewest sessions each release needs for the two session checks.
pub const MIN_SESSIONS: u64 = 100;
/// The fewest spans each release needs for the two span checks.
pub const MIN_SPANS: u64 = 100;
/// Crash-free sessions may fall this many percentage points.
pub const CRASH_FREE_DROP: f64 = 0.5;
/// A rate of a failure may grow to this multiple of the baseline's...
pub const RATE_FACTOR: f64 = 1.5;
/// ...unless it stays within this much more errors per 1,000 sessions...
pub const ERRORS_PER_1K_SLACK: f64 = 5.0;
/// ...or this share of spans more (0.01 is one point).
pub const SPAN_ERROR_SLACK: f64 = 0.01;
/// The p95 may grow to this multiple of the baseline's...
pub const P95_FACTOR: f64 = 1.25;
/// ...unless it stays within this many milliseconds more.
pub const P95_SLACK_MS: f64 = 20.0;

/// The gate of a comparison of a release against the one before it.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CompareGate"))]
pub struct Gate {
    pub verdict: Verdict,
    /// The release under test, the first cohort.
    pub release: String,
    /// The release it is measured against, the second cohort.
    pub baseline: String,
    /// One sentence that says why.
    pub reason: String,
    pub checks: Vec<Check>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "GateVerdict"))]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// No check could be made: too little data. Keep watching.
    Holding,
    /// At least one check is over its limit.
    Worse,
    /// At least one check was made and none is over its limit.
    Fine,
}

/// One check: a number of the release against the limit the baseline sets.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "GateCheck"))]
pub struct Check {
    pub metric: Metric,
    pub status: Status,
    /// Left out when the release has no such number.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub release: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub baseline: Option<f64>,
    /// The value the release must not fall below (`crash_free`) or pass
    /// (the others). Left out when the check was not made.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "GateMetric"))]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// Crash-free sessions, percent. Higher is better.
    CrashFree,
    /// Error events per 1,000 started sessions.
    SessionErrors,
    /// Failed spans over spans, 0 to 1.
    SpanErrorRate,
    P95Ms,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "GateStatus"))]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Worse,
    /// Too little data, or a budget cut the read.
    Unread,
}

impl Metric {
    fn name(self) -> &'static str {
        match self {
            Self::CrashFree => "crash-free sessions",
            Self::SessionErrors => "errors per 1,000 sessions",
            Self::SpanErrorRate => "span error rate",
            Self::P95Ms => "p95 latency",
        }
    }
}

/// The hour a release was first seen, as it reads in the answer.
fn seen(c: &Cohort) -> Option<&str> {
    c.seen.as_ref().map(|s| s.from.as_str())
}

/// The gate of `cohorts` of the dimension `release` when there are two. The
/// release under test is the one seen first at the later hour, so the
/// order the values were given in, baseline first as the cards read it or
/// newest first as a call with no values gives them, makes no difference;
/// releases seen in the same hour, or not at all, keep the order given.
/// None for anything else. `cut` says which sources a budget cut, whose
/// checks are then unread.
pub fn of(dimension: &str, cohorts: &[Cohort], cut: Option<&PerSource>) -> Option<Gate> {
    let [first, second] = cohorts else {
        return None;
    };
    if dimension != "release" {
        return None;
    }
    let (new, old) = if seen(second) > seen(first) && seen(first).is_some() {
        (second, first)
    } else {
        (first, second)
    };
    let sessions_cut = cut.is_some_and(|c| c.errors.is_some() || c.sessions.is_some());
    let spans_cut = cut.is_some_and(|c| c.spans.is_some());
    let started = |c: &Cohort| c.sessions.as_ref().map_or(0, |s| s.started);
    let count = |c: &Cohort| c.spans.as_ref().map_or(0, |s| s.count);
    let sessions_read =
        !sessions_cut && started(new) >= MIN_SESSIONS && started(old) >= MIN_SESSIONS;
    let spans_read = !spans_cut && count(new) >= MIN_SPANS && count(old) >= MIN_SPANS;

    let crash = |c: &Cohort| c.sessions.as_ref().and_then(|s| s.crash_free);
    let per_1k = |c: &Cohort| c.errors.as_ref().and_then(|e| e.per_1k_sessions);
    let rate = |c: &Cohort| c.spans.as_ref().map(|s| s.error_rate);
    let p95 = |c: &Cohort| c.spans.as_ref().and_then(|s| s.p95_ms);
    let checks = vec![
        check(
            Metric::CrashFree,
            sessions_read,
            crash(new),
            crash(old),
            |b| b - CRASH_FREE_DROP,
        ),
        check(
            Metric::SessionErrors,
            sessions_read,
            per_1k(new),
            per_1k(old),
            |b| (b * RATE_FACTOR).max(b + ERRORS_PER_1K_SLACK),
        ),
        check(
            Metric::SpanErrorRate,
            spans_read,
            rate(new),
            rate(old),
            |b| (b * RATE_FACTOR).max(b + SPAN_ERROR_SLACK),
        ),
        check(Metric::P95Ms, spans_read, p95(new), p95(old), |b| {
            (b * P95_FACTOR).max(b + P95_SLACK_MS)
        }),
    ];
    let worse = checks.iter().find(|c| c.status == Status::Worse);
    let (verdict, reason) = if let Some(c) = worse {
        (
            Verdict::Worse,
            format!("{} is over its limit.", c.metric.name()),
        )
    } else if checks.iter().any(|c| c.status == Status::Ok) {
        (Verdict::Fine, "No check is over its limit.".to_owned())
    } else {
        (
            Verdict::Holding,
            format!(
                "Too little data to judge: each release needs {MIN_SESSIONS} sessions or {MIN_SPANS} spans, read in full."
            ),
        )
    };
    Some(Gate {
        verdict,
        release: new.value.clone(),
        baseline: old.value.clone(),
        reason,
        checks,
    })
}

/// A check of `new` against the limit `limit` sets from `old`. `read` is
/// whether there is enough data to make it.
fn check(
    metric: Metric,
    read: bool,
    new: Option<f64>,
    old: Option<f64>,
    limit: impl Fn(f64) -> f64,
) -> Check {
    let (Some(n), Some(o), true) = (new, old, read) else {
        return Check {
            metric,
            status: Status::Unread,
            release: new,
            baseline: old,
            limit: None,
        };
    };
    let limit = limit(o);
    let over = if metric == Metric::CrashFree {
        n < limit
    } else {
        n > limit
    };
    Check {
        metric,
        status: if over { Status::Worse } else { Status::Ok },
        release: new,
        baseline: old,
        limit: Some((limit * 10_000.0).round() / 10_000.0),
    }
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
