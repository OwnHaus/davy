//! OTLP's `/v1/metrics`, in protobuf or JSON, served only behind
//! `--unstable-metrics`. It mirrors `/v1/traces`: the same bearer rule,
//! `Content-Encoding` handling and body caps, `415` for another content
//! type, `400` with a `google.rpc.Status` for a body that does not decode,
//! and `200` with `partial_success` for points refused for a fault of the
//! request.

use super::{
    CATEGORY, Clock, DOWN_WAIT, INVALID, LOW_DISK, Metrics, OUT_OF_WINDOW, UNSUPPORTED,
    flow::{self, Judged, share},
    queue_reason,
};
use crate::metrics::cap::{Capped, Day, NAMES, thousands};
use crate::{
    drops::ProjectMetricRules,
    http::{
        App, Failure, bad, blocking,
        body::{self, Held},
        encoding, header_str, limit, logs,
    },
    logs::otlp::Encoding,
    metrics::{
        HashKey,
        cumulative::{Streams, Taken, saved::Keys},
        keys::KeyMap,
        otlp::{self as wire, Read, Reader},
        writer::MetricQueueError,
    },
    scrub::Policy,
    token::bearer,
    usage::{Counter, Signal},
};
use axum::{
    body::Body,
    extract::{Request, State as Shared},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use opentelemetry_proto::tonic::collector::metrics::v1::{
    ExportMetricsPartialSuccess, ExportMetricsServiceResponse,
};
use prost::Message;
use std::sync::{Arc, Mutex, PoisonError};

const TOO_LARGE: &str = super::TOO_LARGE;

/// What OTLP metrics keep between requests: the keys of their hashes, the
/// series keys already made, the cumulative streams, and the clock.
pub(super) struct State {
    bounds: HashKey,
    streams_key: HashKey,
    keys: KeyMap,
    streams: Mutex<Streams>,
    clock: Clock,
}

impl State {
    /// The state with the keys of the bounds hash, the stream hash and
    /// the key map, and the cumulative `streams` a clean stop saved.
    pub(super) fn new(
        [bounds, streams_key, keys]: [[u8; 32]; 3],
        streams: Streams,
        clock: Clock,
    ) -> Self {
        Self {
            bounds: HashKey::new(bounds),
            streams_key: HashKey::new(streams_key),
            keys: KeyMap::new(HashKey::new(keys)),
            streams: Mutex::new(streams),
            clock,
        }
    }

    pub(super) fn clock(&self) -> &Clock {
        &self.clock
    }

    /// The cumulative streams, for the tests to feed and read.
    #[cfg(test)]
    pub(super) fn streams(&self) -> std::sync::MutexGuard<'_, Streams> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The cumulative streams as `streams.bin` holds them, with the keys
    /// the next start reads them with.
    pub(super) fn save(&self) -> Vec<u8> {
        let keys = Keys {
            streams: *self.streams_key.bytes(),
            bounds: *self.bounds.bytes(),
        };
        let now = (self.clock)();
        self.streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .save(&keys, now)
    }

    /// Forgets every cumulative stream, as a start whose `streams.bin`
    /// could not be removed must: a kill would read it again.
    pub(super) fn forget(&self) {
        *self.streams.lock().unwrap_or_else(PoisonError::into_inner) = Streams::default();
    }

    /// A request of `project` refused before its body was read, or whose
    /// points found the disk below the metric floor: the next point of
    /// each of its streams is a baseline.
    fn refused(&self, project: i64) {
        let now = (self.clock)();
        self.streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .refused(project, now);
    }
}

/// OTLP's `/v1/metrics`. Without `--unstable-metrics` the route is not
/// served at all, so this answers `404` only if it is reached without.
pub(in crate::http) async fn otlp_ingest(Shared(app): Shared<App>, req: Request) -> Response {
    let Some(metrics) = app.metrics.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let clock = Arc::clone(metrics.otlp.clock());
    let refusals = metrics.refusals.clone();
    let (parts, raw) = req.into_parts();
    let encoding = Encoding::from_content_type(header_str(&parts.headers, header::CONTENT_TYPE));
    let run = async {
        let project = app.keys.authenticate(bearer(&parts.headers))?;
        let encoding = encoding.ok_or_else(logs::unsupported)?;
        let taken = take(&app, metrics, project, &parts.headers, raw, encoding).await;
        // The queue's refusals are answers: a 429 here found the metric
        // budget spent, a busy request of its own.
        if let Err((StatusCode::TOO_MANY_REQUESTS, _)) = &taken {
            refusals.count(project, clock());
        }
        let taken = limit::busy(&app, Some(project), taken);
        too_large(&app.usage, project, clock(), taken)
    };
    run.await
        .unwrap_or_else(|failure| logs::otlp_failure(encoding, failure))
}

/// Counts a `413` of a body too large to read, decode or read into
/// points as one request refused as too large, as `/v1/traces` does: its
/// points were never counted.
fn too_large(
    usage: &Counter,
    project: i64,
    now: i64,
    result: Result<Response, Failure>,
) -> Result<Response, Failure> {
    if let Err((StatusCode::PAYLOAD_TOO_LARGE, _)) = &result {
        usage.gate().refuse_request(project, TOO_LARGE, now);
    }
    result
}

/// Reads a request under the metric budget and takes its points. Past
/// the project's metric quota or spike rate, or on a disk below the
/// metric floor, it is drained unread and counted as one request refused
/// with its reason, marked refused in its minute, and the next point of
/// each of its project's streams is a baseline.
async fn take(
    app: &App,
    metrics: Metrics,
    project: i64,
    headers: &HeaderMap,
    raw: Body,
    otlp_encoding: Encoding,
) -> Result<Response, Failure> {
    let limits = limit::limits(app, project);
    if let Some(l) = limit::refused(app, project, Signal::Metrics, &limits) {
        metrics.refusals.count(project, (metrics.otlp.clock)());
        metrics.otlp.refused(project);
        let drained = body::drain(raw, headers, body::COMPRESSED).await;
        let status = crate::logs::otlp::status(otlp_encoding, true, l.message());
        let response = l.refuse((logs::typed(otlp_encoding), status));
        return Ok(body::closing(response, &drained));
    }
    let floor = metrics.queue.floor();
    if floor.low() {
        let now = (metrics.otlp.clock)();
        app.usage.gate().refuse_request(project, LOW_DISK, now);
        metrics.refusals.count(project, now);
        metrics.otlp.refused(project);
        let drained = body::drain(raw, headers, body::COMPRESSED).await;
        let mut response = logs::otlp_failure(
            Some(otlp_encoding),
            (StatusCode::TOO_MANY_REQUESTS, floor.refusal()),
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(DOWN_WAIT));
        return Ok(body::closing(response, &drained));
    }
    let mut held = metrics.budget.hold();
    let bytes = body::read(raw, &mut held).await?;
    let (content, usage) = (encoding(headers), app.usage.clone());
    let policy = app.keys.policy(project)?;
    let rules = metrics.drops.rules(project);
    blocking(move || {
        let body = body::decode(bytes, &content, &mut held)?;
        let by = Sender {
            project,
            policy: &policy,
            rules: rules.as_ref(),
        };
        metrics.otlp(&by, &body, otlp_encoding, &mut held, &usage)
    })
    .await
}

/// Who sent an OTLP request, the policy its attributes are scrubbed with
/// and the metric drop rules its points are judged by.
struct Sender<'a> {
    project: i64,
    policy: &'a Policy,
    rules: Option<&'a ProjectMetricRules>,
}

#[cfg(test)]
impl<'a> Sender<'a> {
    /// `project` under `policy`, with no drop rules.
    fn of(project: i64, policy: &'a Policy) -> Self {
        Self {
            project,
            policy,
            rules: None,
        }
    }
}

impl Metrics {
    /// Decodes `body`, reads it into points and takes them, paying for
    /// the decoded request and each point from `held`. Answers `200`,
    /// with the points refused as its `partial_success`, or the queue's
    /// refusal.
    fn otlp(
        &self,
        by: &Sender<'_>,
        body: &[u8],
        encoding: Encoding,
        held: &mut Held,
        usage: &Counter,
    ) -> Result<Response, Failure> {
        // The decoded request is priced before it is made, so a body that
        // decodes into far more memory than it takes is refused unread.
        held.take(wire::cost(body, encoding).map_err(bad)?)?;
        let request = wire::decode(body, encoding).map_err(bad)?;
        let (state, project) = (&self.otlp, by.project);
        let now = (state.clock)();
        let reader = Reader {
            project,
            bounds: &state.bounds,
            streams: &state.streams_key,
            keys: &state.keys,
            policy: Some((by.policy, by.policy.version())),
            now,
        };
        // Each point is paid as the bytes its draft holds: many small
        // drafts share a KiB of the budget.
        let mut used = held.paid();
        let mut read = reader.read(request, &mut |n| {
            used += n;
            held.cover(used)
        })?;
        let drafts = std::mem::take(&mut read.drafts);
        let sent = read.sent(drafts.len());
        let day = crate::time::day_of(now);
        let mut judged = Judged::new(by.rules, (project, day), share(body.len() as u64, 1, sent));
        let mut streams = state.streams.lock().unwrap_or_else(PoisonError::into_inner);
        let mut capped = Capped::default();
        let taken = streams.take(project, drafts, now, |mut batch| {
            // Dropped after the stream state, so a dropped point still
            // moves its stream's baseline, and before the cap.
            judged.judge(&mut batch);
            let dropped = judged.dropped;
            capped = (self.cap_and_take(usage, project, batch, now))
                .map_err(|(e, n)| (e, n + dropped))?;
            Ok(())
        });
        drop(streams);
        let taken = match taken {
            Ok(taken) => taken,
            Err((e, n)) => return self.refuse(usage, project, now, (&e, n), encoding),
        };
        let refused = Refused::of(&read, &taken, capped.refused);
        refused.count(usage, project, now);
        let points = sent.saturating_sub(refused.total());
        let flow = Day {
            points,
            bytes: share(body.len() as u64, points, sent),
            skipped: read.skipped + taken.skipped,
            baselines: taken.baselines,
            filtered: judged.dropped,
            ..Day::default()
        };
        flow::settle(self, usage, project, judged, flow);
        Ok((logs::typed(encoding), refused.answer(encoding)).into_response())
    }

    /// Counts the `n` points the metric queue refused with `e`, marks the
    /// request refused in its minute, and answers it: `413` for a batch
    /// larger than the queue, a fault of the request's, which is not
    /// marked, `503` for a stopped writer, and `429`, which
    /// an exporter retries, for want of room or disk now. A `429` is an
    /// answer in `encoding`, as `/v1/traces` gives, not a failure, so its
    /// points are counted once, under their own reason, and a low disk
    /// says to wait as long as the floor does.
    fn refuse(
        &self,
        usage: &Counter,
        project: i64,
        now: i64,
        (e, n): (&MetricQueueError, u64),
        encoding: Encoding,
    ) -> Result<Response, Failure> {
        let reason = queue_reason(e);
        if reason != TOO_LARGE {
            if n > 0 {
                usage.gate().refuse(project, reason, CATEGORY, n, now);
            }
            self.refusals.count(project, now);
        }
        let (message, wait) = match e {
            MetricQueueError::TooLarge => {
                let why = "the points need more room than the metric queue holds";
                return Err((StatusCode::PAYLOAD_TOO_LARGE, why.into()));
            }
            MetricQueueError::Stopped => {
                let why = "the metric writer stopped";
                return Err((StatusCode::SERVICE_UNAVAILABLE, why.into()));
            }
            MetricQueueError::LowDisk => {
                self.otlp.refused(project);
                (self.queue.floor().refusal(), DOWN_WAIT)
            }
            MetricQueueError::Full => ("metric queue full".into(), 1),
        };
        let failure = (StatusCode::TOO_MANY_REQUESTS, message);
        let mut response = logs::otlp_failure(Some(encoding), failure);
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(wait));
        Ok(response)
    }
}

/// The points of a request refused for a fault of the request, by
/// reason, and the first reason in words.
struct Refused {
    invalid: u64,
    unsupported: u64,
    out_of_window: u64,
    /// Points of a new metric past the metric cap, counted when the cap
    /// is applied.
    series_cap: u64,
    reason: Option<String>,
}

impl Refused {
    fn of(read: &Read, taken: &Taken, series_cap: u64) -> Self {
        let capped = (series_cap > 0).then(|| {
            format!(
                "a new metric past the {} metrics (name, kind and unit) a project may start in a day",
                thousands(NAMES.into())
            )
        });
        Self {
            invalid: read.invalid + taken.invalid,
            unsupported: read.unsupported,
            out_of_window: read.out_of_window,
            series_cap,
            reason: read
                .reason
                .clone()
                .or_else(|| taken.reason.clone())
                .or(capped),
        }
    }

    fn count(&self, usage: &Counter, project: i64, now: i64) {
        for (reason, n) in [
            (INVALID, self.invalid),
            (UNSUPPORTED, self.unsupported),
            (OUT_OF_WINDOW, self.out_of_window),
        ] {
            if n > 0 {
                usage.gate().refuse(project, reason, CATEGORY, n, now);
            }
        }
    }

    /// The points refused.
    fn total(&self) -> u64 {
        self.invalid + self.unsupported + self.out_of_window + self.series_cap
    }

    /// OTLP's answer: empty, or with the points refused as its
    /// `partial_success`. Staleness markers, points out of order and the
    /// baselines of cumulative streams are not in it: they are not a
    /// fault, and an exporter warns of every answer that has one.
    fn answer(&self, encoding: Encoding) -> Vec<u8> {
        let rejected = self.total();
        if rejected == 0 {
            return crate::logs::otlp::success(encoding);
        }
        let why = [
            (self.invalid, "invalid"),
            (self.unsupported, "unsupported"),
            (self.out_of_window, "out of window"),
            (self.series_cap, "series cap"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, why)| format!("{n} {why}"))
        .collect::<Vec<_>>()
        .join(", ");
        let first = self.reason.as_deref().unwrap_or_default();
        let message = format!("{rejected} data points rejected: {why}; {first}");
        let rejected_data_points = i64::try_from(rejected).unwrap_or(i64::MAX);
        match encoding {
            Encoding::Protobuf => ExportMetricsServiceResponse {
                partial_success: Some(ExportMetricsPartialSuccess {
                    rejected_data_points,
                    error_message: message,
                }),
            }
            .encode_to_vec(),
            Encoding::Json => serde_json::json!({"partialSuccess": {
                "rejectedDataPoints": rejected_data_points.to_string(),
                "errorMessage": message,
            }})
            .to_string()
            .into_bytes(),
        }
    }
}

#[cfg(test)]
#[path = "otlp_tests.rs"]
mod tests;
