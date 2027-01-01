//! OTLP's `/v1/metrics`, in protobuf or JSON, served only behind
//! `--unstable-metrics`. It mirrors `/v1/traces`: the same bearer rule,
//! `Content-Encoding` handling and body caps, `415` for another content
//! type, `400` with a `google.rpc.Status` for a body that does not decode,
//! and `200` with `partial_success` for points refused for a fault of the
//! request.

use super::{CATEGORY, Clock, INVALID, Metrics, OUT_OF_WINDOW, UNSUPPORTED};
use crate::{
    http::{
        App, Failure, bad, blocking,
        body::{self, Held},
        encoding, header_str, limit, logs,
    },
    logs::otlp::Encoding,
    metrics::{
        HashKey,
        cumulative::{Streams, Taken},
        keys::KeyMap,
        otlp::{self as wire, Read, Reader},
    },
    time,
    token::bearer,
    usage::Counter,
};
use axum::{
    body::Body,
    extract::{Request, State as Shared},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use opentelemetry_proto::tonic::collector::metrics::v1::{
    ExportMetricsPartialSuccess, ExportMetricsServiceResponse,
};
use prost::Message;
use std::{
    convert::Infallible,
    sync::{Mutex, PoisonError},
};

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
    pub(super) fn new([bounds, streams, keys]: [[u8; 32]; 3], clock: Clock) -> Self {
        Self {
            bounds: HashKey::new(bounds),
            streams_key: HashKey::new(streams),
            keys: KeyMap::new(HashKey::new(keys)),
            streams: Mutex::new(Streams::default()),
            clock,
        }
    }
}

/// OTLP's `/v1/metrics`. Without `--unstable-metrics` the route is not
/// served at all, so this answers `404` only if it is reached without.
pub(in crate::http) async fn otlp_ingest(Shared(app): Shared<App>, req: Request) -> Response {
    let Some(metrics) = app.metrics.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (parts, raw) = req.into_parts();
    let encoding = Encoding::from_content_type(header_str(&parts.headers, header::CONTENT_TYPE));
    let run = async {
        let project = app.keys.authenticate(bearer(&parts.headers))?;
        let encoding = encoding.ok_or_else(logs::unsupported)?;
        let taken = take(&app, metrics, project, &parts.headers, raw, encoding).await;
        too_large(&app.usage, project, limit::busy(&app, Some(project), taken))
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
    result: Result<Response, Failure>,
) -> Result<Response, Failure> {
    if let Err((StatusCode::PAYLOAD_TOO_LARGE, _)) = &result {
        usage
            .gate()
            .refuse_request(project, TOO_LARGE, time::now_ns());
    }
    result
}

/// Reads a request under the shared body budget and takes its points.
async fn take(
    app: &App,
    metrics: Metrics,
    project: i64,
    headers: &HeaderMap,
    raw: Body,
    otlp_encoding: Encoding,
) -> Result<Response, Failure> {
    let mut held = app.budget.hold();
    let bytes = body::read(raw, &mut held).await?;
    let (content, usage) = (encoding(headers), app.usage.clone());
    let answer = blocking(move || {
        let body = body::decode(bytes, &content, &mut held)?;
        metrics.otlp(project, &body, otlp_encoding, &mut held, &usage)
    })
    .await?;
    Ok((logs::typed(otlp_encoding), answer).into_response())
}

impl Metrics {
    /// Decodes `body`, reads it into points and takes them, paying for
    /// the decoded request and each point from `held`. Answers the body
    /// of a `200`, with the points refused as its `partial_success`.
    fn otlp(
        &self,
        project: i64,
        body: &[u8],
        encoding: Encoding,
        held: &mut Held,
        usage: &Counter,
    ) -> Result<Vec<u8>, Failure> {
        // The decoded request is priced before it is made, so a body that
        // decodes into far more memory than it takes is refused unread.
        held.take(wire::cost(body, encoding).map_err(bad)?)?;
        let request = wire::decode(body, encoding).map_err(bad)?;
        let state = &self.otlp;
        let now = (state.clock)();
        let reader = Reader {
            project,
            bounds: &state.bounds,
            streams: &state.streams_key,
            keys: &state.keys,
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
        let mut streams = state.streams.lock().unwrap_or_else(PoisonError::into_inner);
        let Ok(taken) = streams.take(project, drafts, now, |points| {
            self.take(&points);
            Ok::<_, Infallible>(())
        });
        drop(streams);
        let refused = Refused::of(&read, &taken);
        refused.count(usage, project, now);
        Ok(refused.answer(encoding))
    }
}

/// The points of a request refused for a fault of the request, by
/// reason, and the first reason in words.
struct Refused {
    invalid: u64,
    unsupported: u64,
    out_of_window: u64,
    reason: Option<String>,
}

impl Refused {
    fn of(read: &Read, taken: &Taken) -> Self {
        Self {
            invalid: read.invalid + taken.invalid,
            unsupported: read.unsupported,
            out_of_window: read.out_of_window,
            reason: read.reason.clone().or_else(|| taken.reason.clone()),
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

    /// OTLP's answer: empty, or with the points refused as its
    /// `partial_success`. Staleness markers, points out of order and the
    /// baselines of cumulative streams are not in it: they are not a
    /// fault, and an exporter warns of every answer that has one.
    fn answer(&self, encoding: Encoding) -> Vec<u8> {
        let rejected = self.invalid + self.unsupported + self.out_of_window;
        if rejected == 0 {
            return crate::logs::otlp::success(encoding);
        }
        let why = [
            (self.invalid, "invalid"),
            (self.unsupported, "unsupported"),
            (self.out_of_window, "out of window"),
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
