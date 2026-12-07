//! Why an envelope's or a request's spans were refused whole, and what
//! that answers: the status, the wait and the rate limit entry a Sentry
//! SDK reads, or `Retry-After` for an OTLP exporter.

use super::{LOW_DISK, TOO_LARGE};
use crate::{
    http::{
        Failure,
        limit::{Limited, RATE_LIMITS},
        writer_stopped,
    },
    quota, traces,
};
use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

pub(super) use crate::quota::TRACES_OFF;
/// How long, in seconds, a client is told to hold back spans that found
/// no room now: the span budget and the trace queue empty in milliseconds.
const BUSY_WAIT: u64 = 1;
/// How long a client is told to hold back spans that found the disk below
/// its floor or the trace writer stopped, which last longer.
const DOWN_WAIT: u64 = 60;
/// How long a client is told to hold back the spans of a project whose
/// traces are off: an hour, so spans come back within one after a person
/// turns traces on again, while each refused envelope renews the wait.
const OFF_WAIT: u64 = 3_600;

/// Why spans were refused whole: the reason they count as, and what that
/// answers.
#[derive(Debug, Clone)]
pub(super) struct Why {
    pub(super) reason: &'static str,
    pub(super) failure: Failure,
    /// The project's quota or spike rate that refused them, which answers
    /// with its own wait and entries.
    pub(super) limited: Option<Limited>,
}

impl Why {
    /// A refusal of the trace queue's for `reason`: `413` for a batch too
    /// large, which sent again never fits, and `429` for want of room now.
    pub(super) fn queue(reason: &'static str) -> Self {
        let failure = match reason {
            TOO_LARGE => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "the spans need more memory than one request may use".into(),
            ),
            _ => (StatusCode::TOO_MANY_REQUESTS, "trace queue full".into()),
        };
        Self {
            reason,
            failure,
            limited: None,
        }
    }

    /// The data volume is below the span floor: `429` with `message`, which
    /// names the floor, so the answer says why.
    pub(super) fn low_disk(message: String) -> Self {
        Self {
            reason: LOW_DISK,
            failure: (StatusCode::TOO_MANY_REQUESTS, message),
            limited: None,
        }
    }

    /// Past the project's span quota or spike rate, for `reason`.
    pub(super) fn limited(limited: Limited, reason: &'static str) -> Self {
        Self {
            reason,
            failure: (StatusCode::TOO_MANY_REQUESTS, limited.message().into()),
            limited: Some(limited),
        }
    }

    /// A refusal of the span budget's: `413` for spans that need more than
    /// it holds, `429` for want of room now.
    pub(super) fn budget(failure: &Failure) -> Self {
        if failure.0 == StatusCode::PAYLOAD_TOO_LARGE {
            return Self::queue(TOO_LARGE);
        }
        Self {
            reason: quota::BUSY,
            failure: (failure.0, "too many spans in flight".into()),
            limited: None,
        }
    }

    /// More than [`MAX_SPANS`] spans in one request.
    pub(super) fn too_many() -> Self {
        Self {
            reason: TOO_LARGE,
            failure: (StatusCode::PAYLOAD_TOO_LARGE, traces::too_many_spans()),
            limited: None,
        }
    }

    /// The project's keep rate is 0, which turns its traces off: the spans
    /// are answered as taken, so a client sends them no more, with an
    /// entry that holds back spans for an hour.
    pub(super) fn traces_off() -> Self {
        Self {
            reason: TRACES_OFF,
            failure: (StatusCode::OK, "traces are off for the project".into()),
            limited: None,
        }
    }

    /// Whether the project's traces are off.
    pub(super) fn off(&self) -> bool {
        self.reason == TRACES_OFF
    }

    /// The trace writer stopped, which only a restart mends.
    pub(super) fn stopped() -> Self {
        Self {
            reason: quota::BUSY,
            failure: writer_stopped(),
            limited: None,
        }
    }

    /// How long a client is told to send no spans, or `None` for a refusal
    /// that sending again never helps, and for a quota or spike rate,
    /// whose [`Limited`] says it. Traces turned off wait an hour.
    pub(super) fn wait(&self) -> Option<u64> {
        if self.limited.is_some() {
            return None;
        }
        match (self.failure.0, self.reason) {
            (_, TRACES_OFF) => Some(OFF_WAIT),
            (StatusCode::SERVICE_UNAVAILABLE, _) | (StatusCode::TOO_MANY_REQUESTS, LOW_DISK) => {
                Some(DOWN_WAIT)
            }
            (StatusCode::TOO_MANY_REQUESTS, _) => Some(BUSY_WAIT),
            _ => None,
        }
    }

    /// Tells a Sentry SDK to hold back transactions and spans, and nothing
    /// else, for [`Self::wait`], with an `X-Sentry-Rate-Limits` entry after
    /// those in `h`. An SDK reads that header on any status, and reads
    /// `Retry-After`, which holds back everything, only without it.
    pub(super) fn back_off(&self, h: &mut HeaderMap) {
        let Some(secs) = self.wait() else {
            return;
        };
        let scope = if self.off() {
            "project"
        } else {
            "organization"
        };
        let entry = format!("{secs}:transaction;span:{scope}:{}", self.reason);
        let entries = match h.get(RATE_LIMITS).and_then(|v| v.to_str().ok()) {
            Some(own) => format!("{own}, {entry}"),
            None => entry,
        };
        if let Ok(v) = HeaderValue::from_str(&entries) {
            h.insert(RATE_LIMITS, v);
        }
    }

    /// `Retry-After` for [`Self::wait`], which an OTLP exporter reads, and
    /// none for traces turned off, which are answered as taken.
    pub(super) fn retry(&self, h: &mut HeaderMap) {
        if let Some(secs) = self.wait().filter(|_| !self.off()) {
            h.insert(header::RETRY_AFTER, HeaderValue::from(secs));
        }
    }
}

/// Spans refused whole, and whether that answers their envelope.
pub(in crate::http) struct Refused {
    pub(super) why: Why,
    pub(super) only: bool,
}

impl Refused {
    /// The answer to the envelope, when it held nothing else Davy takes:
    /// past a quota or spike rate a `429` as a log request gets, with
    /// `Retry-After` and an entry per category the project may not send.
    /// Spans of a project whose traces are off answer nothing of their
    /// own: the envelope gets the `200` of what was taken.
    pub(in crate::http) fn answer(&self) -> Option<Response> {
        (self.only && !self.why.off()).then(|| {
            if let Some(l) = &self.why.limited {
                return l.refuse(l.message());
            }
            let mut response = self.why.failure.clone().into_response();
            self.why.back_off(response.headers_mut());
            self.why.retry(response.headers_mut());
            response
        })
    }

    /// Whether the project's span quota or spike rate refused the spans.
    pub(in crate::http) fn limited(&self) -> bool {
        self.why.limited.is_some()
    }

    /// Tells the SDK to hold back spans on the `200` the rest of the
    /// envelope gets, as a quota does. Past a quota the entries the `200`
    /// gets for the project's quotas tell it already, and a spike rate is
    /// left untold on a `200` as for logs, so neither adds one. Traces
    /// turned off add theirs, for the project.
    pub(in crate::http) fn back_off(&self, h: &mut HeaderMap) {
        self.why.back_off(h);
    }
}
