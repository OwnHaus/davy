//! OTLP's `/v1/traces`, in protobuf or JSON.

use super::{LOW_DISK, Outcome, TOO_LARGE, TRACES_OFF, Traces, Why, spans};
use crate::{
    http::{
        App, Failure, bad, blocking,
        body::{self, Held},
        encoding, header_str, limit, logs,
    },
    logs::otlp::Encoding,
    quota::Limits,
    scrub::Policy,
    time,
    token::bearer,
    traces::{
        self, Batch, Keep,
        otlp::{self as wire, Unpriced},
    },
    usage::{Counter, Signal},
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceResponse,
};
use prost::Message;

/// OTLP's `/v1/traces`, in protobuf or JSON.
pub(in crate::http) async fn otlp_ingest(State(app): State<App>, req: Request) -> Response {
    let Some(traces) = app.traces.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (parts, raw) = req.into_parts();
    let encoding = Encoding::from_content_type(header_str(&parts.headers, header::CONTENT_TYPE));
    let run = async {
        let project = app.keys.authenticate(bearer(&parts.headers))?;
        let encoding = encoding.ok_or_else(logs::unsupported)?;
        let taken = take_otlp(&app, &traces, project, &parts.headers, raw, encoding).await;
        too_large(&app.usage, project, limit::busy(&app, Some(project), taken))
    };
    run.await
        .unwrap_or_else(|failure| logs::otlp_failure(encoding, failure))
}

/// Counts a `413` that came before the spans were counted, of a body too
/// large to read or decode or to walk in the span budget, as one request
/// refused as too large.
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

impl Why {
    /// What the refusal answers an OTLP exporter, with `Retry-After`. A
    /// project's traces turned off answer `200`, as taken: they are off
    /// by the operator's choice, and an exporter retries a refusal.
    fn otlp(&self, encoding: Encoding) -> Response {
        if self.off() {
            return (logs::typed(encoding), crate::logs::otlp::success(encoding)).into_response();
        }
        if let Some(l) = &self.limited {
            let status = crate::logs::otlp::status(encoding, true, l.message());
            return l.refuse((logs::typed(encoding), status));
        }
        let mut response = logs::otlp_failure(Some(encoding), self.failure.clone());
        self.retry(response.headers_mut());
        response
    }
}

/// Reads, parses and queues an OTLP trace request. The body is read and
/// decoded under the shared body budget, as any other route's, so a slow
/// client holds none of the span budget. That is charged
/// [`traces::charge`] of the decoded body before the walk that prices it,
/// then that price, and the body goes back to the shared budget once its
/// spans are out. With the project's traces off, past its span quota or
/// spike rate, or on a low disk, it is drained unread ([`unread`]).
async fn take_otlp(
    app: &App,
    traces: &Traces,
    project: i64,
    headers: &HeaderMap,
    raw: Body,
    otlp_encoding: Encoding,
) -> Result<Response, Failure> {
    let limits = limit::limits(app, project);
    if let Some(why) = unread(app, traces, project, &limits) {
        let drained = body::drain(raw, headers, body::COMPRESSED).await;
        return Ok(body::closing(why.otlp(otlp_encoding), &drained));
    }
    let keep = limits.keep;
    let mut held = app.budget.hold();
    let bytes = body::read(raw, &mut held).await?;
    let (policy, encoding) = (app.keys.policy(project)?, encoding(headers));
    let paid = traces.budget.hold();
    let outcome = blocking(move || {
        let body = body::decode(bytes, &encoding, &mut held)?;
        parse_otlp(&body, otlp_encoding, project, &policy, paid, keep)
    })
    .await?;
    let rejected = match &outcome {
        Outcome::Parsed { batch, .. } => partial_success(otlp_encoding, batch),
        Outcome::Refused { .. } => Vec::new(),
    };
    Ok(match outcome.settle(app, traces, project) {
        Some(why) => why.otlp(otlp_encoding),
        None => (logs::typed(otlp_encoding), rejected).into_response(),
    })
}

/// Why a request is drained unread and counted as one request refused:
/// the project's traces are off, it is past its span quota or spike rate,
/// or the disk is low. `None` when it is read.
fn unread(app: &App, traces: &Traces, project: i64, limits: &Limits) -> Option<Why> {
    let now = time::now_ns();
    if limits.keep.is_some_and(Keep::off) {
        app.usage.gate().refuse_request(project, TRACES_OFF, now);
        return Some(Why::traces_off());
    }
    if let Some(l) = limit::refused(app, project, Signal::Spans, limits) {
        return Some(Why::limited(l, limits.reason(Signal::Spans)));
    }
    if traces.queue.low_disk() {
        app.usage.gate().refuse_request(project, LOW_DISK, now);
        return Some(Why::queue(LOW_DISK));
    }
    None
}

/// Parses `body` into the span budget `held`. Errs for a body that does
/// not parse, and for one the budget cannot walk, which is counted as a
/// request; a request priced, and so counted span by span, is refused as
/// an [`Outcome`].
fn parse_otlp(
    body: &[u8],
    encoding: Encoding,
    project: i64,
    policy: &Policy,
    mut held: Held,
    keep: Option<Keep>,
) -> Result<Outcome, Failure> {
    let charged = traces::charge(body.len());
    held.take(charged).map_err(|f| Why::budget(&f).failure)?;
    let price = match wire::price(body, encoding) {
        Ok(price) => price,
        Err(Unpriced::TooMany(n)) => {
            return Ok(Outcome::refused(Why::too_many(), spans(n), Batch::new()));
        }
        Err(Unpriced::Bad(e)) => return Err(bad(e)),
    };
    let priced = price.charge();
    let paid = if priced > charged {
        held.take(priced - charged)
    } else {
        held.release(charged - priced);
        Ok(())
    };
    if let Err(failure) = paid {
        let tally = spans(price.spans);
        return Ok(Outcome::refused(Why::budget(&failure), tally, Batch::new()));
    }
    let mut batch = Batch::new();
    let mut scrub = |key: &str, value: &mut _| policy.unmetered(key, value);
    wire::parse(body, encoding, price, project, &mut scrub, &mut batch).map_err(bad)?;
    Ok(Outcome::finished(batch, held, policy, body.len(), keep))
}

/// OTLP's answer to a request taken: empty, or with the spans dropped as
/// its `partial_success`. Spans the keep rate dropped are not in it: an
/// exporter warns of every answer that has one.
fn partial_success(encoding: Encoding, batch: &Batch) -> Vec<u8> {
    let rejected = batch.invalid + batch.too_large + batch.out_of_window;
    if rejected == 0 {
        return crate::logs::otlp::success(encoding);
    }
    let why = [
        (batch.invalid, "invalid"),
        (batch.too_large, "too large"),
        (batch.out_of_window, "outside the retention window"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, why)| format!("{n} {why}"))
    .collect::<Vec<_>>()
    .join(", ");
    let message = format!("{rejected} spans dropped: {why}");
    let rejected_spans = i64::try_from(rejected).unwrap_or(i64::MAX);
    match encoding {
        Encoding::Protobuf => ExportTraceServiceResponse {
            partial_success: Some(ExportTracePartialSuccess {
                rejected_spans,
                error_message: message,
            }),
        }
        .encode_to_vec(),
        Encoding::Json => serde_json::json!({"partialSuccess": {
            "rejectedSpans": rejected_spans.to_string(),
            "errorMessage": message,
        }})
        .to_string()
        .into_bytes(),
    }
}
