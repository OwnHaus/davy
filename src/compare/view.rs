//! What a comparison answers, as `compare_cohorts`, `davy compare` and the
//! Compare page give it, and how each number is rounded. A block a
//! dimension does not read is left out, so a missing block means "not
//! measured" and a zero "measured, none". No field is null.

use super::gate::Gate;
use crate::{
    logs::store::cold::ColdNote,
    traces::view::{SampleRate, ms},
};
use serde::Serialize;

/// Below this many spans p95 is the longest span by nearest rank, so it is
/// left out.
pub const MIN_SPANS_P95: u64 = 20;
/// Below this many spans p99 is the longest span by nearest rank.
pub const MIN_SPANS_P99: u64 = 100;
/// The most issues a cohort lists.
pub const TOP_ISSUES: usize = 5;

/// A comparison. Times are RFC 3339, durations milliseconds with three
/// decimals.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CompareView {
    pub dimension: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub project: Option<String>,
    pub since: String,
    pub until: String,
    pub hours: u64,
    /// The days users are counted over, for a dimension with sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub users_days: Option<Days>,
    /// In the order of the values, or the newest release first.
    pub cohorts: Vec<Cohort>,
    /// The release gate, for the dimension release with two cohorts.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub gate: Option<Gate>,
    /// The edges every cohort's `bins` share, with `distribution` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub edges_ms: Option<Vec<f64>>,
    /// Where a source starts later than `since`, as it keeps no older data.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub from: Option<PerSource>,
    /// Where a budget cut a source: what ends before it may be missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub unscanned_to: Option<PerSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cold: Option<ColdNote>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sample_rate: Option<SampleRate>,
    pub notes: Vec<String>,
    /// What `notes` says of the reads, for the web UI to read as fields.
    /// Not in the answer of the tool or the CLI, which say it in words.
    #[serde(skip)]
    #[cfg_attr(test, ts(skip))]
    pub read: Read,
}

/// The states of the reads that `notes` puts in words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Read {
    /// The users read ran out of its budget, so every cohort leaves them out.
    pub users_cut: bool,
    /// Every source read keeps none of the window, so none was read.
    pub none_kept: bool,
}

/// UTC days, both included, as `2026-12-08`.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CompareDays"))]
pub struct Days {
    pub from: String,
    pub to: String,
}

/// An RFC 3339 time per source, each left out where it has none.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PerSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub errors: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sessions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub spans: Option<String>,
}

/// One cohort: the records of one value.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Cohort {
    pub value: String,
    /// The first and last hour that holds an event or a session of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub seen: Option<Seen>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub errors: Option<Errors>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sessions: Option<Sessions>,
    /// Left out when the cohort has no user, or the users read was cut.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub users: Option<Users>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub spans: Option<Spans>,
    /// Spans per bin between `edges_ms`, with `distribution` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bins: Option<Vec<u64>>,
}

/// The start of the first and of the last hour, RFC 3339.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CohortSeen"))]
pub struct Seen {
    pub from: String,
    pub to: String,
}

/// Error events of a cohort, of any level.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CohortErrors"))]
pub struct Errors {
    pub events: u64,
    /// Those of level `fatal` or `error`.
    pub errors: u64,
    pub per_hour: f64,
    /// Left out without sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub per_1k_sessions: Option<f64>,
    pub issues: u64,
    pub top_issues: Vec<TopIssue>,
}

/// One of the cohort's issues with the most events.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TopIssue {
    pub id: i64,
    pub title: String,
    pub events: u64,
    /// No other cohort of the call has an event of it in the window. Left
    /// out when the budget cut the errors, as another cohort's events of
    /// it may be in the days left unread, and for projects, which never
    /// share an issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub only_here: Option<bool>,
}

/// Sessions of a cohort, each counted in the hour it started.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CohortSessions"))]
pub struct Sessions {
    pub started: u64,
    /// With an error, crashed ones too.
    pub errored: u64,
    pub crashed: u64,
    pub abnormal: u64,
    /// Percent, left out without sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub crash_free: Option<f64>,
    /// Percent, left out without sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub errored_share: Option<f64>,
}

/// Users of a cohort over the days of the window.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CohortUsers"))]
pub struct Users {
    pub users: u64,
    pub errored_users: u64,
    pub crashed_users: u64,
    /// Percent.
    pub crash_free_users: f64,
}

/// Spans of a cohort. Percentiles are within 1%.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CohortSpans"))]
pub struct Spans {
    pub count: u64,
    pub errors: u64,
    /// Failed spans over spans, 0 to 1.
    pub error_rate: f64,
    /// Left out without spans.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub p50_ms: Option<f64>,
    /// Left out under [`MIN_SPANS_P95`] spans.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub p95_ms: Option<f64>,
    /// Left out under [`MIN_SPANS_P99`] spans.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub p99_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub max_ms: Option<f64>,
}

impl Errors {
    /// `per_hour` over the `hours` read, those of the window unless the
    /// budget cut the errors, and `per_1k_sessions` over the cohort's
    /// `started` sessions when the dimension has sessions, each to two
    /// decimals, the half up. None and 0 started both leave the rate out.
    pub fn of(
        events: u64,
        errors: u64,
        issues: u64,
        top_issues: Vec<TopIssue>,
        hours: u64,
        started: Option<u64>,
    ) -> Self {
        Self {
            events,
            errors,
            per_hour: rounded(u128::from(events), hours, 100).unwrap_or(0.0),
            per_1k_sessions: started.and_then(|s| rounded(1_000 * u128::from(events), s, 100)),
            issues,
            top_issues,
        }
    }
}

impl Sessions {
    /// `crash_free` and `errored_share` in percent, floored to two
    /// decimals, so a release is never shown as crash-free that is not.
    pub fn of(started: u64, errored: u64, crashed: u64, abnormal: u64) -> Self {
        Self {
            started,
            errored,
            crashed,
            abnormal,
            crash_free: percent_floor(started.saturating_sub(crashed), started),
            errored_share: percent_floor(errored.min(started), started),
        }
    }
}

impl Users {
    /// None without users, as server SDKs send counts and no user.
    pub fn of(users: u64, errored_users: u64, crashed_users: u64) -> Option<Self> {
        Some(Self {
            users,
            errored_users,
            crashed_users,
            crash_free_users: percent_floor(users.saturating_sub(crashed_users), users)?,
        })
    }
}

impl Spans {
    /// From durations in nanoseconds, `[p50, p95, p99, max]`. The rate has
    /// four decimals, the half up.
    pub fn of(count: u64, errors: u64, [p50, p95, p99, max]: [u64; 4]) -> Self {
        let any = count > 0;
        Self {
            count,
            errors,
            error_rate: rounded(u128::from(errors), count, 10_000).unwrap_or(0.0),
            p50_ms: any.then(|| ms(p50)),
            p95_ms: (count >= MIN_SPANS_P95).then(|| ms(p95)),
            p99_ms: (count >= MIN_SPANS_P99).then(|| ms(p99)),
            max_ms: any.then(|| ms(max)),
        }
    }
}

/// `100 * part / total` floored to two decimals, over integers, so an exact
/// share such as 102 of 125, 81.6, is never floored to 81.59 as a floor
/// over `f64` can be. None when `total` is 0. `release_health` floors its
/// shares with it too, so the two agree.
pub fn percent_floor(part: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| fraction(u128::from(part) * 10_000 / u128::from(total), 100))
}

/// `n / d` to the `1 / scale`, the half up, over integers.
/// None when `d` is 0.
fn rounded(n: u128, d: u64, scale: u128) -> Option<f64> {
    let d = u128::from(d);
    (d > 0).then(|| fraction((2 * n * scale + d) / (2 * d), scale))
}

/// `units / scale` as the nearest `f64`, which prints with at most as many
/// decimals as `scale` has zeros.
#[expect(
    clippy::cast_precision_loss,
    reason = "counts stay far below 2^53, where f64 is exact"
)]
fn fraction(units: u128, scale: u128) -> f64 {
    units as f64 / scale as f64
}

#[path = "view_build.rs"]
mod build;

pub use build::{Budget, Call, build};

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
