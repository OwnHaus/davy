//! What ingest answers a project past a daily quota or a spike rate
//! (`docs/design.md`, "Quotas and spike protection"): a `429` with
//! `Retry-After` until midnight UTC or until the signal's bucket takes
//! items again, at most [`MAX_WAIT`], and an `X-Sentry-Rate-Limits` entry
//! per refused category, which the [`super::headers`] middleware puts
//! after Davy's fixed [`super::RATE`].

use super::{App, Failure};
use crate::{
    envelope::Disposition,
    quota::{self, Limits},
    time,
    usage::Signal,
};
use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

/// The rate limit header a handler sets, which the middleware merges.
pub(super) const RATE_LIMITS: &str = "x-sentry-rate-limits";
/// The longest wait Davy asks for, in seconds. A client that obeys a wait
/// until midnight sends nothing after a person raises the quota, so it
/// asks again after 5 min and the gate refuses it again if need be.
pub(super) const MAX_WAIT: u64 = 300;
/// Why a request past a quota or a spike rate is refused.
const OVER_QUOTA: &str = "over the project's daily quota";
const OVER_SPIKE: &str = "over the project's spike rate";

/// Why ingest refused, or would refuse, some of a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Limited {
    /// Seconds until the client may send again.
    retry_after: u64,
    /// `X-Sentry-Rate-Limits` entries, `secs:categories:scope:reason`.
    entries: Vec<String>,
    /// Why, for the body of a `429`.
    message: &'static str,
}

/// How long `limits` refuses `signal` and why: until midnight UTC past a
/// quota, or until its bucket takes items again, at most [`MAX_WAIT`].
fn wait(limits: &Limits, signal: Signal) -> Option<(u64, &'static str)> {
    let secs = if limits.blocks(signal) {
        limits.midnight
    } else {
        limits.spiked(signal)?
    };
    Some((secs.min(MAX_WAIT), limits.reason(signal)))
}

fn message(reason: &str) -> &'static str {
    if reason == quota::QUOTA {
        OVER_QUOTA
    } else {
        OVER_SPIKE
    }
}

impl Limited {
    /// The entries of every signal `limits` refuses, with `Retry-After`
    /// the soonest of their waits, or `None` when it refuses none.
    pub(super) fn of(limits: &Limits) -> Option<Self> {
        let waits: Vec<(Signal, u64, &str)> = quota::CAPPED
            .into_iter()
            .filter_map(|s| wait(limits, s).map(|(secs, reason)| (s, secs, reason)))
            .collect();
        let retry_after = waits.iter().map(|w| w.1).min()?;
        let past_quota = waits.iter().any(|w| w.2 == quota::QUOTA);
        Some(Self {
            retry_after,
            entries: waits
                .iter()
                .map(|(s, secs, reason)| entry(*secs, categories(*s), reason))
                .collect(),
            message: if past_quota { OVER_QUOTA } else { OVER_SPIKE },
        })
    }

    /// [`Self::of`] for a request of `signal` alone, which waits and is
    /// told why for that signal, or `None` when `limits` takes it.
    pub(super) fn of_signal(limits: &Limits, signal: Signal) -> Option<Self> {
        let mut held = [false; quota::CAPPED.len()];
        if let Some(i) = quota::CAPPED.iter().position(|s| *s == signal) {
            held[i] = true;
        }
        Self::of_held(limits, held)
    }

    /// [`Self::of`] for a request that held the signals `held` marks, in
    /// the order of [`quota::CAPPED`]: it waits the soonest wait of those
    /// `limits` refuses and is told why for them, as a wait of a signal it
    /// did not hold says nothing of when it may send again. `None` when
    /// `limits` refuses none of them.
    pub(super) fn of_held(limits: &Limits, held: [bool; quota::CAPPED.len()]) -> Option<Self> {
        let waits: Vec<(u64, &str)> = quota::CAPPED
            .into_iter()
            .zip(held)
            .filter(|(_, h)| *h)
            .filter_map(|(s, _)| wait(limits, s))
            .collect();
        let retry_after = waits.iter().map(|w| w.0).min()?;
        let past_quota = waits.iter().any(|w| w.1 == quota::QUOTA);
        Self::of(limits).map(|l| Self {
            retry_after,
            message: message(if past_quota {
                quota::QUOTA
            } else {
                quota::SPIKE
            }),
            ..l
        })
    }

    /// [`Self::of`] the quotas alone, for a request ingest took: a spike
    /// rate passed by this request waits seconds, and an SDK told on a
    /// `200` would hold back what the bucket takes again by then.
    pub(super) fn taken(limits: &Limits) -> Option<Self> {
        Self::of(&Limits {
            spike: [None; quota::CAPPED.len()],
            ..*limits
        })
    }

    /// Why ingest refused, for the body of a `429`.
    pub(super) fn message(&self) -> &'static str {
        self.message
    }

    /// Sets the rate limit header, and with `retry` `Retry-After`.
    pub(super) fn set(&self, h: &mut HeaderMap, retry: bool) {
        if let Ok(v) = HeaderValue::from_str(&self.entries.join(", ")) {
            h.insert(RATE_LIMITS, v);
        }
        if retry {
            h.insert(header::RETRY_AFTER, HeaderValue::from(self.retry_after));
        }
    }

    /// A `429` with `body`.
    pub(super) fn refuse(&self, body: impl IntoResponse) -> Response {
        let mut response = (StatusCode::TOO_MANY_REQUESTS, body).into_response();
        self.set(response.headers_mut(), true);
        response
    }
}

fn entry(secs: u64, categories: &str, reason: &str) -> String {
    format!("{secs}:{categories}:project:{reason}")
}

/// The rate limit categories of a capped signal: spans hold back
/// transactions too, which a Sentry SDK sends their spans in.
fn categories(signal: Signal) -> &'static str {
    if signal == Signal::Spans {
        "transaction;span"
    } else {
        quota::category(signal)
    }
}

/// What `project` may send now.
pub(super) fn limits(app: &App, project: i64) -> Limits {
    app.usage.gate().limits(project, time::now_ns())
}

/// When `limits` refuses `signal`, past a quota or its spike rate, counts
/// the refused request and says why. For a route that carries one
/// signal, before its body is read: a `/store/` request is one error
/// event, counted as one item, and a log, OTLP trace or OTLP metric
/// request holds records nobody counted, so it counts as one request.
pub(super) fn refused(app: &App, project: i64, signal: Signal, limits: &Limits) -> Option<Limited> {
    let limited = Limited::of_signal(limits, signal)?;
    let gate = app.usage.gate();
    let (reason, now) = (limits.reason(signal), time::now_ns());
    if matches!(signal, Signal::Logs | Signal::Spans | Signal::Metrics) {
        gate.refuse_request(project, reason, now);
    } else {
        gate.refuse(project, reason, quota::category(signal), 1, now);
    }
    Some(limited)
}

/// The `429` for an envelope ingest took nothing of, as a quota or a
/// spike rate refused all it dropped: its error events, log records and
/// metric points by `skipped`, and its spans when `spans` says a limit
/// refused them. `Retry-After` is the soonest wait of those signals, and
/// the entries name every signal the project may not send.
pub(super) fn refuse_all(limits: &Limits, skipped: Skipped, spans: bool) -> Option<Response> {
    let held = [skipped[0] > 0, skipped[1] > 0, spans, skipped[2] > 0];
    Limited::of_held(limits, held).map(|l| l.refuse(l.message()))
}

/// What an envelope skipped unparsed past a quota or a spike rate: its
/// error event, its log records and its metric points. Its spans are
/// counted where they are split from it, as [`super::traces`] counts them.
pub(super) type Skipped = [u64; 3];

/// The signals of [`Skipped`], in its order.
const SKIPPED: [Signal; 3] = [Signal::Errors, Signal::Logs, Signal::Metrics];

/// Counts what an envelope sent of each signal `limits` refused, past a
/// quota or a spike rate: its first event and the log records of each
/// skipped log item. Its spans are counted where they are split from it,
/// as [`super::traces`] counts them, and its metric points where they are
/// read, on the metrics' clock, by [`super::metrics::Reader`].
pub(super) fn count_skipped(app: &App, project: i64, skipped: Skipped, limits: &Limits) {
    let now = time::now_ns();
    for (signal, n) in SKIPPED.into_iter().zip(skipped).take(2) {
        let (reason, category) = (limits.reason(signal), quota::category(signal));
        app.usage.gate().refuse(project, reason, category, n, now);
    }
}

/// Counts a `429` of a full body budget or queue as one busy request of
/// `project`, or of [`quota::NO_PROJECT`] while no key picked one yet. A
/// quota or spike refusal is an answer, not an error, so it is not busy.
pub(super) fn busy<T>(
    app: &App,
    project: Option<i64>,
    result: Result<T, Failure>,
) -> Result<T, Failure> {
    busy_of(&app.usage, project, result)
}

/// [`busy`] for a route that holds the usage counter but no [`App`].
pub(super) fn busy_of<T>(
    usage: &crate::usage::Counter,
    project: Option<i64>,
    result: Result<T, Failure>,
) -> Result<T, Failure> {
    if let Err((StatusCode::TOO_MANY_REQUESTS, _)) = &result {
        let project = project.unwrap_or(quota::NO_PROJECT);
        usage
            .gate()
            .refuse_request(project, quota::BUSY, time::now_ns());
    }
    result
}

/// Adds the rate limit entry `entry` after those `h` has.
pub(super) fn append(h: &mut HeaderMap, entry: &str) {
    let entries = match h.get(RATE_LIMITS).and_then(|v| v.to_str().ok()) {
        Some(own) => format!("{own}, {entry}"),
        None => entry.to_owned(),
    };
    if let Ok(v) = HeaderValue::from_str(&entries) {
        h.insert(RATE_LIMITS, v);
    }
}

/// The handler's rate limit entries after Davy's fixed ones, `rate`, and
/// `Retry-After: 1` on a `429` that did not set its own.
pub(super) fn merge(h: &mut HeaderMap, throttled: bool, rate: &'static str) {
    let merged = match h.get(RATE_LIMITS).and_then(|v| v.to_str().ok()) {
        Some(own) => HeaderValue::from_str(&format!("{rate}, {own}")).ok(),
        None => Some(HeaderValue::from_static(rate)),
    };
    if let Some(v) = merged {
        h.insert(RATE_LIMITS, v);
    }
    if throttled {
        h.entry(header::RETRY_AFTER)
            .or_insert(HeaderValue::from_static("1"));
    }
}

/// The place in [`Skipped`] of an item `limits` refuses, which is skipped
/// before it is parsed. `trace_metric` items are skipped where they are
/// read, by [`super::metrics::Reader`].
pub(super) fn blocked(d: &Disposition, limits: &Limits) -> Option<usize> {
    let signal = match d {
        Disposition::StoreError => Signal::Errors,
        Disposition::StoreLogs => Signal::Logs,
        Disposition::SdkItem
        | Disposition::CheckIn
        | Disposition::StoreSpans
        | Disposition::StoreMetrics
        | Disposition::Drop => return None,
    };
    let place = SKIPPED.iter().position(|s| *s == signal);
    limits.refuses(signal).then_some(place).flatten()
}

#[cfg(test)]
#[path = "limit_tests.rs"]
mod tests;
