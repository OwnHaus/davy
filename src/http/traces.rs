//! The span routes, behind `--unstable-traces` ("Traces" in
//! `docs/design.md`): the `transaction` and `span` items of an envelope, a
//! transaction posted to `/store/`, and OTLP's `/v1/traces`, parsed against
//! a span budget of their own and queued for the trace writer. What is
//! dropped or refused is counted by reason under the `transaction` and
//! `span` categories, as Sentry counts it: a transaction once under each,
//! and its child spans under `span`.

use super::{
    App, Failure, MAX_ITEM,
    body::{self, Budget, Held},
    limit::{Limited, RATE_LIMITS},
    sdk::scrubbed_records,
    writer_stopped,
};
use crate::{
    envelope::{Disposition, Envelope, Item, ItemKind, disposition},
    quota::{self, Limits},
    scrub::Policy,
    time,
    traces::{
        self, Batch, MAX_CONTAINER, MAX_SPANS, n64, sentry,
        store::{QUEUE_BYTES, QUEUE_SPANS, TraceQueue, TraceQueueError},
    },
    usage::{Count, Counter, Signal},
};
use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use std::borrow::Cow;

mod otlp;
pub(super) use otlp::otlp_ingest;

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
/// How long, in seconds, a client is told to hold back spans that found
/// no room now: the span budget and the trace queue empty in milliseconds.
const BUSY_WAIT: u64 = 1;
/// How long a client is told to hold back spans that found the disk below
/// its floor or the trace writer stopped, which last longer.
const DOWN_WAIT: u64 = 60;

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

/// `n` spans refused unread, none of them known to be a transaction.
fn spans(n: usize) -> Tally {
    Tally {
        transactions: 0,
        spans: n64(n),
    }
}

/// Items refused unread, counted as Sentry counts them: a transaction once
/// under each category and its children under `span`, a container each
/// span it holds.
fn counted(items: &[&Item<'_>]) -> Tally {
    items.iter().fold(Tally::default(), |t, i| {
        let (transactions, spans) = sentry::tally(i);
        t + Tally {
            transactions,
            spans,
        }
    })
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

fn refuse(usage: &Counter, project: i64, reason: &'static str, tally: Tally) {
    let (gate, now) = (usage.gate(), time::now_ns());
    gate.refuse(project, reason, "transaction", tally.transactions, now);
    gate.refuse(project, reason, "span", tally.spans, now);
}

/// Counts the spans the adapters and the window dropped, by reason.
fn refuse_dropped(usage: &Counter, project: i64, batch: &Batch) {
    let roots = batch.roots;
    for (reason, transactions, spans) in [
        (INVALID, roots.invalid, batch.invalid),
        (TOO_LARGE, roots.too_large, batch.too_large),
        (OUT_OF_WINDOW, roots.out_of_window, batch.out_of_window),
    ] {
        let tally = Tally {
            transactions,
            spans,
        };
        refuse(usage, project, reason, tally);
    }
}

/// Counts the span items of the envelope in `bytes`, refused whole with it
/// for `failure`: as `davy_invalid` beside an item that does not parse,
/// and `davy_too_large` beside one that needs more memory than a request
/// may use. A `429` counts as one busy request instead.
pub(super) fn refuse_envelope(usage: &Counter, project: i64, bytes: &[u8], failure: &Failure) {
    let reason = match failure.0 {
        StatusCode::BAD_REQUEST => INVALID,
        StatusCode::PAYLOAD_TOO_LARGE => TOO_LARGE,
        _ => return,
    };
    let Ok(envelope) = Envelope::parse(bytes) else {
        return;
    };
    let items: Vec<&Item<'_>> = envelope.items.iter().filter(|i| is_spans(i)).collect();
    refuse(usage, project, reason, unparsed(&items));
}

/// Why spans were refused whole: the reason they count as, and what that
/// answers.
#[derive(Debug, Clone)]
struct Why {
    reason: &'static str,
    failure: Failure,
    /// The project's quota or spike rate that refused them, which answers
    /// with its own wait and entries.
    limited: Option<Limited>,
}

impl Why {
    /// A refusal of the trace queue's for `reason`: `413` for a batch too
    /// large, which sent again never fits, and `429` for want of room now.
    fn queue(reason: &'static str) -> Self {
        let failure = match reason {
            TOO_LARGE => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "the spans need more memory than one request may use".into(),
            ),
            LOW_DISK => (
                StatusCode::TOO_MANY_REQUESTS,
                "the data volume is below its free-disk floor".into(),
            ),
            _ => (StatusCode::TOO_MANY_REQUESTS, "trace queue full".into()),
        };
        Self {
            reason,
            failure,
            limited: None,
        }
    }

    /// Past the project's span quota or spike rate, for `reason`.
    fn limited(limited: Limited, reason: &'static str) -> Self {
        Self {
            reason,
            failure: (StatusCode::TOO_MANY_REQUESTS, limited.message().into()),
            limited: Some(limited),
        }
    }

    /// A refusal of the span budget's: `413` for spans that need more than
    /// it holds, `429` for want of room now.
    fn budget(failure: &Failure) -> Self {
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
    fn too_many() -> Self {
        Self {
            reason: TOO_LARGE,
            failure: (StatusCode::PAYLOAD_TOO_LARGE, traces::too_many_spans()),
            limited: None,
        }
    }

    /// The trace writer stopped, which only a restart mends.
    fn stopped() -> Self {
        Self {
            reason: quota::BUSY,
            failure: writer_stopped(),
            limited: None,
        }
    }

    /// How long a client is told to send no spans, or `None` for a refusal
    /// that sending again never helps, and for a quota or spike rate,
    /// whose [`Limited`] says it.
    fn wait(&self) -> Option<u64> {
        if self.limited.is_some() {
            return None;
        }
        match (self.failure.0, self.reason) {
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
    fn back_off(&self, h: &mut HeaderMap) {
        let Some(secs) = self.wait() else {
            return;
        };
        let entry = format!("{secs}:transaction;span:organization:{}", self.reason);
        let entries = match h.get(RATE_LIMITS).and_then(|v| v.to_str().ok()) {
            Some(own) => format!("{own}, {entry}"),
            None => entry,
        };
        if let Ok(v) = HeaderValue::from_str(&entries) {
            h.insert(RATE_LIMITS, v);
        }
    }

    /// `Retry-After` for [`Self::wait`], which an OTLP exporter reads.
    fn retry(&self, h: &mut HeaderMap) {
        if let Some(secs) = self.wait() {
            h.insert(header::RETRY_AFTER, HeaderValue::from(secs));
        }
    }
}

/// Spans refused whole, and whether that answers their envelope.
pub(super) struct Refused {
    why: Why,
    only: bool,
}

impl Refused {
    /// The answer to the envelope, when it held nothing else Davy takes:
    /// past a quota or spike rate a `429` as a log request gets, with
    /// `Retry-After` and an entry per category the project may not send.
    pub(super) fn answer(&self) -> Option<Response> {
        self.only.then(|| {
            if let Some(l) = &self.why.limited {
                return l.refuse(l.message());
            }
            let mut response = self.why.failure.clone().into_response();
            self.why.back_off(response.headers_mut());
            self.why.retry(response.headers_mut());
            response
        })
    }

    /// Tells the SDK to hold back spans on the `200` the rest of the
    /// envelope gets, as a quota does. Past a quota the entries the `200`
    /// gets for the project's quotas tell it already, and a spike rate is
    /// left untold on a `200` as for logs, so neither adds one.
    pub(super) fn back_off(&self, h: &mut HeaderMap) {
        self.why.back_off(h);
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

/// Spans parsed, or refused whole.
enum Outcome {
    /// With what pays for them, and the bytes they were parsed from.
    Parsed {
        batch: Batch,
        held: Held,
        bytes: usize,
    },
    /// Refused whole, beside what was dropped first.
    Refused {
        why: Why,
        tally: Tally,
        dropped: Batch,
    },
}

impl Outcome {
    fn refused(why: Why, tally: Tally, dropped: Batch) -> Self {
        Self::Refused {
            why,
            tally,
            dropped,
        }
    }

    /// [`finish`] of `batch`, or its spans refused for the budget that
    /// scrubbing found short.
    fn finished(mut batch: Batch, mut held: Held, policy: &Policy, bytes: usize) -> Self {
        match finish(&mut batch, &mut held, policy) {
            Ok(()) => Self::Parsed { batch, held, bytes },
            Err(failure) => {
                let tally = kept(&batch);
                batch.spans = Vec::new();
                Self::refused(Why::budget(&failure), tally, batch)
            }
        }
    }

    /// Queues the spans parsed, or counts those refused, and says why they
    /// were refused, if they were.
    fn settle(self, app: &App, traces: &Traces, project: i64) -> Option<Why> {
        match self {
            Self::Parsed {
                batch,
                held: _held,
                bytes,
            } => queue(app, traces, project, batch, bytes),
            Self::Refused {
                why,
                tally,
                dropped,
            } => {
                refuse_dropped(&app.usage, project, &dropped);
                refuse(&app.usage, project, why.reason, tally);
                Some(why)
            }
        }
    }
}

/// Queues `batch`, parsed from `bytes`, and counts it: what was dropped by
/// reason, then the spans queued, or refused for the reason the queue
/// gives, which comes back. A stopped writer refuses them as busy.
fn queue(app: &App, traces: &Traces, project: i64, batch: Batch, bytes: usize) -> Option<Why> {
    refuse_dropped(&app.usage, project, &batch);
    if batch.spans.is_empty() {
        return None;
    }
    let (tally, count) = (kept(&batch), Count::new(batch.spans.len(), bytes));
    let why = match traces.queue.push(batch) {
        Ok(()) => {
            app.usage.add(project, Signal::Spans, count);
            return None;
        }
        Err(TraceQueueError::Stopped) => Why::stopped(),
        Err(TraceQueueError::Full) => Why::queue(quota::BUSY),
        Err(TraceQueueError::LowDisk) => Why::queue(LOW_DISK),
        Err(TraceQueueError::TooLarge) => Why::queue(TOO_LARGE),
    };
    refuse(&app.usage, project, why.reason, tally);
    Some(why)
}

/// The spans of an envelope, parsed but not yet queued.
pub(super) struct EnvelopeSpans {
    /// Whether the envelope held nothing else Davy takes, so a refusal of
    /// its spans answers it.
    only: bool,
    outcome: Outcome,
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

fn is_spans(item: &Item<'_>) -> bool {
    matches!(disposition(&item.kind), Disposition::StoreSpans)
}

/// Whether Davy takes `item` apart from the spans, so a refusal of the
/// spans does not answer its envelope. Davy takes no item it drops, nor a
/// client report, which tells of what the SDK dropped and rides along
/// with whatever it sends.
fn taken_apart(item: &Item<'_>) -> bool {
    item.kind != ItemKind::ClientReport
        && !matches!(
            disposition(&item.kind),
            Disposition::StoreSpans | Disposition::Drop
        )
}

/// Whether an event posted to `/store/` is a transaction, which with
/// traces on is taken as spans: old SDKs sent transactions there. Reads
/// nothing but the type.
pub(super) fn is_transaction(json: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Typed<'a> {
        #[serde(rename = "type", borrow)]
        kind: Option<Cow<'a, str>>,
    }
    serde_json::from_slice::<Typed<'_>>(json)
        .is_ok_and(|t| t.kind.as_deref() == Some("transaction"))
}

/// Copies the `transaction` and `span` items of the envelope in `bytes`
/// into the span budget, so the envelope's own memory goes back to the
/// shared budget before they are parsed. `None` when it has none. With
/// `transaction`, `bytes` is a transaction posted to `/store/`
/// ([`is_transaction`]), taken as an envelope of that one item. Past the
/// project's span quota or spike rate in `limits` they are refused unread.
pub(super) fn split(
    bytes: &[u8],
    traces: &Traces,
    project: i64,
    transaction: bool,
    limits: &Limits,
) -> Option<Result<Split, EnvelopeSpans>> {
    let mut cx = sentry::Context {
        project_id: project,
        sample_rate: None,
    };
    if transaction {
        let item = Item {
            kind: ItemKind::Transaction,
            content_type: None,
            payload: bytes,
        };
        return Some(split_items(vec![&item], true, cx, traces, limits));
    }
    let envelope = Envelope::parse(bytes).ok()?;
    cx.sample_rate = envelope.header.sample_rate;
    let items: Vec<&Item<'_>> = envelope.items.iter().filter(|i| is_spans(i)).collect();
    if items.is_empty() {
        return None;
    }
    let only = !envelope.items.iter().any(taken_apart);
    Some(split_items(items, only, cx, traces, limits))
}

/// [`split`] of the span items of one envelope. An item over its limit is
/// dropped unread as one span, and one transaction if it is one, and so
/// is each item refused for want of disk or span budget. Items refused
/// past the project's span quota or spike rate are counted as Sentry
/// counts them, which reads each one but builds nothing.
#[expect(
    clippy::result_large_err,
    reason = "one a request, moved straight into the answer"
)]
fn split_items(
    items: Vec<&Item<'_>>,
    only: bool,
    cx: sentry::Context,
    traces: &Traces,
    limits: &Limits,
) -> Result<Split, EnvelopeSpans> {
    let (fit, over): (Vec<&Item<'_>>, Vec<&Item<'_>>) = items
        .into_iter()
        .partition(|i| i.payload.len() <= limit_of(i));
    let mut batch = Batch::new();
    let too_large = unparsed(&over);
    batch.too_large += too_large.spans;
    batch.roots.too_large += too_large.transactions;
    let refused = |why, tally, dropped| EnvelopeSpans {
        only,
        outcome: Outcome::refused(why, tally, dropped),
    };
    if let Some(l) = Limited::of_signal(limits, Signal::Spans) {
        let why = Why::limited(l, limits.reason(Signal::Spans));
        return Err(refused(why, counted(&fit), batch));
    }
    if traces.queue.low_disk() {
        return Err(refused(Why::queue(LOW_DISK), unparsed(&fit), batch));
    }
    let bytes = fit.iter().map(|i| i.payload.len()).sum::<usize>();
    let mut held = traces.budget.hold();
    if let Err(failure) = held.take(bytes.saturating_add(traces::charge(bytes))) {
        return Err(refused(Why::budget(&failure), unparsed(&fit), batch));
    }
    let items = fit
        .iter()
        .map(|i| Copied {
            kind: i.kind,
            container: is_container(i),
            payload: i.payload.to_vec(),
        })
        .collect();
    Ok(Split {
        only,
        cx,
        items,
        held,
        bytes,
        batch,
    })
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
                let outcome = Outcome::refused(Why::too_many(), tally, batch);
                return EnvelopeSpans { only, outcome };
            }
        }
        let outcome = Outcome::finished(batch, held, policy, bytes);
        EnvelopeSpans { only, outcome }
    }
}

/// Queues an envelope's spans, last of its parts, and counts them. A
/// refusal comes back: it answers the envelope when the envelope held
/// nothing else Davy takes, as a log request's does, and otherwise rides
/// on the `200` that answers what was taken, as a hint to hold back spans.
pub(super) fn accept(
    app: &App,
    traces: &Traces,
    project: i64,
    spans: EnvelopeSpans,
) -> Option<Refused> {
    let why = spans.outcome.settle(app, traces, project)?;
    Some(Refused {
        why,
        only: spans.only,
    })
}
