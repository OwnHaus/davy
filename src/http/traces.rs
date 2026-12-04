//! The span routes, behind `--unstable-traces` ("Traces" in
//! `docs/design.md`): the `transaction` and `span` items of an envelope and
//! OTLP's `/v1/traces`, parsed against a span budget of their own and
//! queued for the trace writer. What is dropped or refused is counted by
//! reason under the `transaction` and `span` categories, as Sentry counts
//! it: a transaction once under each, and its child spans under `span`.

use super::{
    App, Failure, MAX_ITEM, bad, blocking,
    body::{self, Budget, Held},
    encoding, header_str, limit, logs,
    sdk::scrubbed_records,
    writer_stopped,
};
use crate::{
    envelope::{Disposition, Envelope, Item, ItemKind, disposition},
    logs::otlp::Encoding,
    quota,
    scrub::Policy,
    time,
    token::bearer,
    traces::{
        self, Batch, MAX_CONTAINER, MAX_SPANS, n64, otlp, sentry,
        store::{QUEUE_BYTES, QUEUE_SPANS, TraceQueue, TraceQueueError},
    },
    usage::{Count, Signal},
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

// What the span budget lets one request hold always fits the trace queue,
// so the queue refuses a batch for want of room now, never for its size.
const _: () = assert!(QUEUE_BYTES >= body::SPAN_MEMORY);
const _: () = assert!(QUEUE_SPANS >= MAX_SPANS);

/// The rate limit Davy always sends with traces on: it takes spans and
/// transactions, and still nothing else [`super::RATE`] names.
pub const RATE: &str = "86400:replay;profile;profile_chunk:organization";

const LOW_DISK: &str = "davy_low_disk";
const INVALID: &str = "davy_invalid";
const TOO_LARGE: &str = "davy_too_large";
const OUT_OF_WINDOW: &str = crate::items::session::OUT_OF_WINDOW;
/// How long ago a span may have ended. A project's own trace retention
/// takes its place when the trace tables arrive.
const WINDOW: i64 = 30 * time::DAY_NS;

/// The trace writer's queue and the memory span parsing may take, which
/// the other routes do not share.
#[derive(Clone)]
pub struct Traces {
    pub queue: TraceQueue,
    pub budget: Budget,
}

impl Traces {
    pub fn new(queue: TraceQueue) -> Self {
        Self {
            queue,
            budget: Budget::new(body::SPAN_MEMORY),
        }
    }
}

/// Transactions and spans, as a refusal counts them.
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    transactions: u64,
    spans: u64,
}

impl std::ops::Add for Tally {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Self {
            transactions: self.transactions + other.transactions,
            spans: self.spans + other.spans,
        }
    }
}

/// The spans `batch` keeps.
fn kept(batch: &Batch) -> Tally {
    Tally {
        transactions: batch.transactions(),
        spans: n64(batch.spans.len()),
    }
}

/// Items not parsed, each counted as one span, and a transaction once more.
fn unparsed(items: &[&Item<'_>]) -> Tally {
    let transactions = items
        .iter()
        .filter(|i| i.kind == ItemKind::Transaction)
        .count();
    Tally {
        transactions: n64(transactions),
        spans: n64(items.len()),
    }
}

fn refuse(app: &App, project: i64, reason: &'static str, tally: Tally) {
    let (gate, now) = (app.usage.gate(), time::now_ns());
    gate.refuse(project, reason, "transaction", tally.transactions, now);
    gate.refuse(project, reason, "span", tally.spans, now);
}

/// Counts the spans the adapters and the window dropped, by reason.
fn refuse_dropped(app: &App, project: i64, batch: &Batch) {
    let roots = batch.roots;
    for (reason, transactions, spans) in [
        (INVALID, roots.invalid, batch.invalid),
        (TOO_LARGE, roots.too_large, batch.too_large),
        (OUT_OF_WINDOW, roots.out_of_window, batch.out_of_window),
    ] {
        refuse(
            app,
            project,
            reason,
            Tally {
                transactions,
                spans,
            },
        );
    }
}

/// What a refusal for `reason` answers: `413` for a batch too large, which
/// sent again never fits, and `429` for want of room now.
fn answer(reason: &str) -> Failure {
    match reason {
        TOO_LARGE => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "the spans need more memory than one request may use".into(),
        ),
        LOW_DISK => (
            StatusCode::TOO_MANY_REQUESTS,
            "the data volume is below its free-disk floor".into(),
        ),
        _ => (StatusCode::TOO_MANY_REQUESTS, "trace queue full".into()),
    }
}

/// The reason a span budget refusal counts as.
fn reason(failure: &Failure) -> &'static str {
    if failure.0 == StatusCode::PAYLOAD_TOO_LARGE {
        TOO_LARGE
    } else {
        quota::BUSY
    }
}

/// Drops the spans outside the window, scrubs the rest, paying from `held`
/// what scrubbing adds, and keeps paid only what they hold.
fn finish(batch: &mut Batch, held: &mut Held, policy: &Policy) -> Result<(), Failure> {
    let now = time::now_ns();
    batch.window(now.saturating_sub(WINDOW), now);
    held.keep(batch.heap());
    scrubbed_records(held, |meter| policy.spans(&mut batch.spans, meter))?;
    batch.recount();
    held.keep(batch.heap());
    Ok(())
}

/// Queues `batch`, parsed from `bytes`, and counts it: what was dropped by
/// reason, then the spans queued, or refused for the reason the queue
/// gives. A refusal comes back as what it answers.
fn queue(
    app: &App,
    traces: &Traces,
    project: i64,
    batch: Batch,
    bytes: usize,
) -> Result<Option<Failure>, Failure> {
    refuse_dropped(app, project, &batch);
    if batch.spans.is_empty() {
        return Ok(None);
    }
    let (tally, count) = (kept(&batch), Count::new(batch.spans.len(), bytes));
    let reason = match traces.queue.push(batch) {
        Ok(()) => {
            app.usage.add(project, Signal::Spans, count);
            return Ok(None);
        }
        Err(TraceQueueError::Stopped) => return Err(writer_stopped()),
        Err(TraceQueueError::Full) => quota::BUSY,
        Err(TraceQueueError::LowDisk) => LOW_DISK,
        Err(TraceQueueError::TooLarge) => TOO_LARGE,
    };
    refuse(app, project, reason, tally);
    Ok(Some(answer(reason)))
}

/// The spans of an envelope, parsed but not yet queued.
pub(super) struct EnvelopeSpans {
    /// Whether the envelope held nothing else, so a refusal of its spans
    /// answers it.
    only: bool,
    outcome: Outcome,
}

enum Outcome {
    /// With what pays for them, and the bytes of the items parsed.
    Parsed {
        batch: Batch,
        held: Held,
        bytes: usize,
    },
    /// Refused whole for `reason`, beside what was dropped first.
    Refused {
        reason: &'static str,
        tally: Tally,
        dropped: Batch,
    },
}

/// The span items of an envelope, moved out of its body.
pub(super) struct Split {
    only: bool,
    cx: sentry::Context,
    /// Copies of the items, paid from the span budget with what parsing
    /// them takes, [`traces::charge`] of their bytes.
    items: Vec<Copied>,
    held: Held,
    bytes: usize,
    /// Counts the items dropped unread, over their limits.
    batch: Batch,
}

struct Copied {
    kind: ItemKind,
    container: bool,
    payload: Vec<u8>,
}

/// The most bytes an item is parsed from: a v2 container's own limit, or
/// Sentry's for one item.
fn limit_of(item: &Item<'_>) -> usize {
    if is_container(item) {
        MAX_CONTAINER
    } else {
        MAX_ITEM
    }
}

fn is_container(item: &Item<'_>) -> bool {
    item.kind == ItemKind::Span
        && item
            .content_type
            .as_deref()
            .is_some_and(sentry::is_container)
}

/// Copies the `transaction` and `span` items of the envelope in `bytes`
/// into the span budget, so the envelope's own memory goes back to the
/// shared budget before they are parsed. `None` when it has none. An item
/// over its limit is dropped unread as one span, and one transaction if
/// it is one.
pub(super) fn split(
    bytes: &[u8],
    traces: &Traces,
    project: i64,
) -> Option<Result<Split, EnvelopeSpans>> {
    let envelope = Envelope::parse(bytes).ok()?;
    let cx = sentry::Context {
        project_id: project,
        sample_rate: envelope.header.sample_rate,
    };
    let all = envelope.items.len();
    let items: Vec<&Item<'_>> = envelope
        .items
        .iter()
        .filter(|i| matches!(disposition(&i.kind), Disposition::StoreSpans))
        .collect();
    if items.is_empty() {
        return None;
    }
    let only = items.len() == all;
    let (fit, over): (Vec<&Item<'_>>, Vec<&Item<'_>>) = items
        .into_iter()
        .partition(|i| i.payload.len() <= limit_of(i));
    let mut batch = Batch::new();
    let too_large = unparsed(&over);
    batch.too_large += too_large.spans;
    batch.roots.too_large += too_large.transactions;
    let refused = |reason, dropped| EnvelopeSpans {
        only,
        outcome: Outcome::Refused {
            reason,
            tally: unparsed(&fit),
            dropped,
        },
    };
    if traces.queue.low_disk() {
        return Some(Err(refused(LOW_DISK, batch)));
    }
    let bytes = fit.iter().map(|i| i.payload.len()).sum::<usize>();
    let mut held = traces.budget.hold();
    if let Err(failure) = held.take(bytes.saturating_add(traces::charge(bytes))) {
        return Some(Err(refused(reason(&failure), batch)));
    }
    let items = fit
        .iter()
        .map(|i| Copied {
            kind: i.kind,
            container: is_container(i),
            payload: i.payload.to_vec(),
        })
        .collect();
    Some(Ok(Split {
        only,
        cx,
        items,
        held,
        bytes,
        batch,
    }))
}

impl Split {
    /// Parses the items, each copy given back to the span budget once its
    /// spans are out, and refuses them all past [`MAX_SPANS`] spans.
    pub(super) fn parse(self, policy: &Policy) -> EnvelopeSpans {
        let Self {
            only,
            cx,
            items,
            mut held,
            bytes,
            mut batch,
        } = self;
        let refused = |reason, tally, dropped| EnvelopeSpans {
            only,
            outcome: Outcome::Refused {
                reason,
                tally,
                dropped,
            },
        };
        let mut items = items.into_iter();
        while let Some(copied) = items.next() {
            let content_type = copied.container.then_some(sentry::SPAN_V2.into());
            let item = Item {
                kind: copied.kind,
                content_type,
                payload: &copied.payload,
            };
            sentry::parse(&item, &cx, &mut batch);
            held.release(copied.payload.capacity());
            if batch.read() > n64(MAX_SPANS) {
                let rest = items.map(|c| u64::from(c.kind == ItemKind::Transaction));
                let rest = rest.fold(Tally::default(), |t, tx| {
                    t + Tally {
                        transactions: tx,
                        spans: 1,
                    }
                });
                let tally = kept(&batch) + rest;
                batch.spans = Vec::new();
                return refused(TOO_LARGE, tally, batch);
            }
        }
        let outcome = match finish(&mut batch, &mut held, policy) {
            Ok(()) => Outcome::Parsed { batch, held, bytes },
            Err(failure) => {
                let tally = kept(&batch);
                batch.spans = Vec::new();
                return refused(reason(&failure), tally, batch);
            }
        };
        EnvelopeSpans { only, outcome }
    }
}

/// Queues an envelope's spans, last of its parts, and counts them. A
/// refusal comes back as what it answers when the envelope held nothing
/// else, as a log request's does; with an event beside them it answers
/// `200`, since the event was taken.
pub(super) fn accept(
    app: &App,
    traces: &Traces,
    project: i64,
    spans: EnvelopeSpans,
) -> Result<Option<Failure>, Failure> {
    let refused = match spans.outcome {
        Outcome::Parsed {
            batch,
            held: _held,
            bytes,
        } => queue(app, traces, project, batch, bytes)?,
        Outcome::Refused {
            reason,
            tally,
            dropped,
        } => {
            refuse_dropped(app, project, &dropped);
            refuse(app, project, reason, tally);
            Some(answer(reason))
        }
    };
    Ok(refused.filter(|_| spans.only))
}

/// OTLP's `/v1/traces`, in protobuf or JSON.
pub(super) async fn otlp_ingest(State(app): State<App>, req: Request) -> Response {
    let Some(traces) = app.traces.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (parts, raw) = req.into_parts();
    let encoding = Encoding::from_content_type(header_str(&parts.headers, header::CONTENT_TYPE));
    let run = async {
        let project = app.keys.authenticate(bearer(&parts.headers))?;
        let encoding = encoding.ok_or_else(logs::unsupported)?;
        let taken = take_otlp(&app, &traces, project, &parts.headers, raw, encoding).await;
        limit::busy(&app, Some(project), taken)
    };
    run.await
        .unwrap_or_else(|failure| logs::otlp_failure(encoding, failure))
}

/// Reads, parses and queues an OTLP trace request. The body is read into
/// the span budget, which is charged [`traces::charge`] of the decoded
/// body before the walk that prices it, then that price.
async fn take_otlp(
    app: &App,
    traces: &Traces,
    project: i64,
    headers: &HeaderMap,
    raw: Body,
    otlp_encoding: Encoding,
) -> Result<Response, Failure> {
    if traces.queue.low_disk() {
        app.usage
            .gate()
            .refuse_request(project, LOW_DISK, time::now_ns());
        let drained = body::drain(raw, headers, body::COMPRESSED).await;
        let refused = logs::otlp_failure(Some(otlp_encoding), answer(LOW_DISK));
        return Ok(body::closing(refused, &drained));
    }
    let mut held = traces.budget.hold();
    let bytes = body::read(raw, &mut held).await?;
    let (policy, encoding) = (app.keys.policy(project)?, encoding(headers));
    let (batch, size, _held) = blocking(move || {
        let body = body::decode(bytes, &encoding, &mut held)?;
        let mut batch = parse_otlp(&body, otlp_encoding, project, &policy, &mut held)?;
        let size = body.len();
        drop(body);
        finish(&mut batch, &mut held, &policy)?;
        Ok((batch, size, held))
    })
    .await?;
    let rejected = partial_success(otlp_encoding, &batch);
    Ok(match queue(app, traces, project, batch, size)? {
        Some(failure) => logs::otlp_failure(Some(otlp_encoding), failure),
        None => (logs::typed(otlp_encoding), rejected).into_response(),
    })
}

fn parse_otlp(
    body: &[u8],
    encoding: Encoding,
    project: i64,
    policy: &Policy,
    held: &mut Held,
) -> Result<Batch, Failure> {
    let charged = traces::charge(body.len());
    held.take(charged)?;
    let price = otlp::price(body, encoding).map_err(|e| {
        if e == traces::too_many_spans() {
            (StatusCode::PAYLOAD_TOO_LARGE, e)
        } else {
            bad(e)
        }
    })?;
    let priced = price.charge();
    if priced > charged {
        held.take(priced - charged)?;
    } else {
        held.release(charged - priced);
    }
    let mut batch = Batch::new();
    let mut scrub = |key: &str, value: &mut _| policy.resource(key, value);
    otlp::parse(body, encoding, price, project, &mut scrub, &mut batch).map_err(bad)?;
    Ok(batch)
}

/// OTLP's answer to a request taken: empty, or with the spans dropped as
/// its `partial_success`.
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
