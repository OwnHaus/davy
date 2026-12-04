//! The span routes behind `--unstable-traces`: each source, each refusal,
//! and what each counts.

use super::*;
use crate::{
    http::body::SPAN_MEMORY,
    traces::{
        MAX_CONTAINER, MAX_SPANS,
        sentry::SPAN_V2,
        store::{QUEUE_BYTES, SpanInbox, TraceQueue, floor::Floor},
    },
};
use opentelemetry_proto::tonic::{
    collector::trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse},
    trace::v1::{ResourceSpans, ScopeSpans, Span as Wire},
};
use prost::Message;
use serde_json::{Value, json};

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const ROOT: &str = "00f067aa0ba902b7";
const CHILD: &str = "b7ad6b7169203331";
/// The rate limit sent with traces on: spans are no longer refused.
const TRACE_RATE: &str = "86400:replay;profile;profile_chunk:organization";
const ENVELOPE: &str = "/api/1/envelope/?sentry_key=key-a";
const PROTOBUF: &str = "application/x-protobuf";
const JSON: &str = "application/json";

/// A server with traces on, its trace queue `spans` deep, the volume
/// floor its writer would read and the span budget.
struct Traced {
    s: Server,
    inbox: SpanInbox,
    floor: Floor,
    budget: Budget,
}

fn traced(spans: usize) -> Traced {
    let floor = Floor::default();
    let (queue, inbox) = TraceQueue::bounded(spans, QUEUE_BYTES, floor.clone());
    let traces = Traces::new(queue);
    let budget = traces.budget.clone();
    Traced {
        s: server_with(Some(traces)),
        inbox,
        floor,
        budget,
    }
}

/// Seconds since the epoch, as a Sentry SDK sends them.
fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn now_ns() -> u64 {
    u64::try_from(crate::time::now_ns()).unwrap()
}

/// An envelope of `items`, each a header and a payload.
fn envelope(items: &[(Value, String)]) -> String {
    items
        .iter()
        .fold("{}\n".to_owned(), |e, (h, p)| format!("{e}{h}\n{p}\n"))
}

/// A transaction that ended now: its root and one child.
fn transaction() -> (Value, String) {
    let t = now();
    let child = json!({"span_id": CHILD, "parent_span_id": ROOT, "start_timestamp": t - 0.5, "timestamp": t, "op": "db"});
    let tx = json!({
        "type": "transaction", "transaction": "GET /cart",
        "start_timestamp": t - 1.0, "timestamp": t,
        "contexts": {"trace": {"trace_id": TRACE, "span_id": ROOT, "op": "http.server"}},
        "spans": [child]
    });
    (json!({"type": "transaction"}), tx.to_string())
}

/// A single span of the older SDKs, ended now.
fn single() -> (Value, String) {
    let t = now();
    let span = json!({"trace_id": TRACE, "span_id": ROOT, "start_timestamp": t - 1.0, "timestamp": t, "is_segment": true});
    (json!({"type": "span"}), span.to_string())
}

/// A v2 container of `n` spans ended now, each with an attribute of `pad`
/// bytes.
fn container(n: usize, pad: usize) -> (Value, String) {
    let t = now();
    let items: Vec<Value> = (1..=n)
        .map(|i| {
            json!({
                "trace_id": TRACE, "span_id": format!("{i:016x}"), "name": "GET /cart",
                "start_timestamp": t - 1.0, "end_timestamp": t,
                "attributes": {"pad": {"type": "string", "value": "x".repeat(pad)}}
            })
        })
        .collect();
    let header = json!({"type": "span", "content_type": SPAN_V2, "item_count": n});
    (header, json!({"version": 2, "items": items}).to_string())
}

/// An OTLP span ending at `end`, its id `id`.
fn wire(id: u64, end: u64) -> Wire {
    Wire {
        trace_id: vec![0x4b; 16],
        span_id: id.to_be_bytes().to_vec(),
        name: "GET /cart".into(),
        start_time_unix_nano: end - 1_000_000,
        end_time_unix_nano: end,
        ..Wire::default()
    }
}

fn request(spans: Vec<Wire>) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans,
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
}

/// `n` OTLP spans ended now.
fn spans(n: u64) -> ExportTraceServiceRequest {
    let end = now_ns();
    request((1..=n).map(|i| wire(i, end)).collect())
}

fn traces(content_type: &str, body: impl Into<Body>) -> Request<Body> {
    post(
        "/v1/traces",
        &[
            ("authorization", "Bearer key-a"),
            ("content-type", content_type),
        ],
        body,
    )
}

/// Reason, category and quantity of each refusal, emptying the gate.
fn refused(s: &Server) -> Vec<(&'static str, &'static str, i64)> {
    let mut refused: Vec<_> = (s.usage.gate().take().refused.into_iter())
        .map(|r| (r.reason, r.category, r.quantity))
        .collect();
    refused.sort_unstable();
    refused
}

/// The spans counted as taken, emptying the counter.
fn taken(s: &Server) -> u64 {
    (s.usage.take().into_iter())
        .filter(|r| r.signal.name() == "spans")
        .map(|r| r.count.records)
        .sum()
}

/// Whether neither budget holds anything.
fn whole(t: &Traced) -> bool {
    t.s.budget.hold().take(BUDGET).is_ok() && t.budget.hold().take(SPAN_MEMORY).is_ok()
}

#[tokio::test]
async fn without_the_flag_spans_keep_the_old_answers() {
    let s = server();
    let r = s.send(traces(PROTOBUF, spans(1).encode_to_vec())).await;
    assert_eq!(r.status, 404);
    let r = s
        .send(post(ENVELOPE, &[], envelope(&[transaction()])))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["x-sentry-rate-limits"], RATE);
    assert_eq!(taken(&s), 0);
}

#[tokio::test]
async fn each_envelope_source_is_queued_and_counted() {
    let t = traced(100);
    let body = envelope(&[transaction(), single(), container(3, 8)]);
    let r = t.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["x-sentry-rate-limits"], TRACE_RATE);
    let batch = t.inbox.try_recv().unwrap();
    assert_eq!((batch.spans.len(), batch.transactions()), (6, 1));
    assert!(batch.spans.iter().all(|s| s.project_id == 1));
    assert_eq!(taken(&t.s), 6);
    assert_eq!(refused(&t.s), []);
    assert!(whole(&t));
}

#[tokio::test]
async fn each_otlp_encoding_is_queued() {
    let t = traced(100);
    let request = spans(2);
    for (content_type, body) in [
        (PROTOBUF, request.encode_to_vec()),
        (JSON, serde_json::to_vec(&request).unwrap()),
    ] {
        let r = t.s.send(traces(content_type, body)).await;
        assert_eq!((r.status, r.content_type()), (200, content_type));
        assert_eq!(r.headers["x-sentry-rate-limits"], TRACE_RATE);
        assert_eq!(t.inbox.try_recv().unwrap().spans.len(), 2);
    }
    assert_eq!(taken(&t.s), 4);
    assert!(whole(&t));
}

#[tokio::test]
async fn otlp_answers_the_spans_it_dropped_as_a_partial_success() {
    let t = traced(100);
    let end = now_ns();
    let mut invalid = wire(2, end);
    invalid.span_id = vec![0; 8];
    let old = end - 40 * u64::try_from(crate::time::DAY_NS).unwrap();
    let request = request(vec![wire(1, end), invalid, wire(3, old)]);
    let message = "2 spans dropped: 1 invalid, 1 outside the retention window";

    let r = t.s.send(traces(PROTOBUF, request.encode_to_vec())).await;
    assert_eq!(r.status, 200);
    let answer = ExportTraceServiceResponse::decode(r.body.as_slice()).unwrap();
    let partial = answer.partial_success.unwrap();
    assert_eq!(
        (partial.rejected_spans, partial.error_message.as_str()),
        (2, message)
    );

    let r =
        t.s.send(traces(JSON, serde_json::to_vec(&request).unwrap()))
            .await;
    assert_eq!(r.status, 200);
    let answer: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(
        answer,
        json!({"partialSuccess": {"rejectedSpans": "2", "errorMessage": message}})
    );

    assert_eq!(t.inbox.try_recv().unwrap().spans.len(), 1);
    assert_eq!(taken(&t.s), 2);
    assert_eq!(
        refused(&t.s),
        [
            ("davy_invalid", "span", 2),
            ("davy_out_of_window", "span", 2)
        ]
    );
}

#[tokio::test]
async fn otlp_refusals_answer_in_the_request_encoding() {
    let t = traced(100);
    let unauthorized = |key: Option<&str>| {
        let auth = key.map(|k| format!("Bearer {k}"));
        let mut headers = vec![("content-type", PROTOBUF)];
        headers.extend(auth.as_deref().map(|a| ("authorization", a)));
        post("/v1/traces", &headers, Body::empty())
    };
    for (key, status) in [(None, 401), (Some("wrong"), 403)] {
        let r = t.s.send(unauthorized(key)).await;
        assert_eq!((r.status, r.content_type()), (status, PROTOBUF));
    }
    assert_eq!(t.s.send(traces("text/plain", "x")).await.status, 415);
    let r = t.s.send(traces(JSON, "{\"resourceSpans\":7}")).await;
    assert_eq!((r.status, r.content_type()), (400, JSON));
    let status: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(status["code"], 3);

    let over = spans(u64::try_from(MAX_SPANS).unwrap() + 1).encode_to_vec();
    let r = t.s.send(traces(PROTOBUF, over)).await;
    assert_eq!((r.status, r.content_type()), (413, PROTOBUF));
    assert!(t.inbox.try_recv().is_none());
    assert!(whole(&t));
}

#[tokio::test]
async fn a_full_trace_queue_answers_429_and_counts_the_spans_busy() {
    let t = traced(2);
    let one = || post(ENVELOPE, &[], envelope(&[transaction()]));
    assert_eq!(t.s.send(one()).await.status, 200);
    let r = t.s.send(one()).await;
    assert_eq!(r.status, 429);
    let r = t.s.send(traces(PROTOBUF, spans(1).encode_to_vec())).await;
    assert_eq!((r.status, r.content_type()), (429, PROTOBUF));
    assert_eq!(
        refused(&t.s),
        [("davy_busy", "span", 3), ("davy_busy", "transaction", 1)]
    );
    assert_eq!(taken(&t.s), 2);
    assert!(whole(&t));
}

#[tokio::test]
async fn a_batch_larger_than_the_trace_queue_is_413() {
    let t = traced(1);
    let r =
        t.s.send(post(ENVELOPE, &[], envelope(&[transaction()])))
            .await;
    assert_eq!(r.status, 413);
    let r = t.s.send(traces(PROTOBUF, spans(2).encode_to_vec())).await;
    assert_eq!(r.status, 413);
    assert_eq!(
        refused(&t.s),
        [
            ("davy_too_large", "span", 4),
            ("davy_too_large", "transaction", 1)
        ]
    );
    assert!(t.inbox.try_recv().is_none());
}

#[tokio::test]
async fn an_envelope_of_more_than_10_000_spans_is_413() {
    let t = traced(100);
    let items: Vec<_> = (0..=MAX_SPANS / 1000).map(|_| container(1000, 0)).collect();
    let r = t.s.send(post(ENVELOPE, &[], envelope(&items))).await;
    assert_eq!(r.status, 413);
    assert_eq!(refused(&t.s), [("davy_too_large", "span", 11_000)]);
    assert!(t.inbox.try_recv().is_none());
    assert!(whole(&t));
}

#[tokio::test]
async fn a_low_disk_refuses_spans_before_they_are_parsed() {
    let t = traced(100);
    assert_eq!(t.floor.read(0, 1 << 40), Some(true));
    let r =
        t.s.send(post(ENVELOPE, &[], envelope(&[transaction()])))
            .await;
    assert_eq!(r.status, 429);
    let r = t.s.send(traces(PROTOBUF, spans(1).encode_to_vec())).await;
    assert_eq!((r.status, r.content_type()), (429, PROTOBUF));
    let flush = t.s.usage.gate().take();
    let requests: Vec<_> = (flush.requests.iter())
        .map(|r| (r.reason, r.quantity))
        .collect();
    assert_eq!(requests, [("davy_low_disk", 1)]);
    let mut refused: Vec<_> = (flush.refused.iter())
        .map(|r| (r.reason, r.category, r.quantity))
        .collect();
    refused.sort_unstable();
    assert_eq!(
        refused,
        [
            ("davy_low_disk", "span", 2),
            ("davy_low_disk", "transaction", 1)
        ],
        "a transaction counts its root and its child, as past a quota"
    );
    assert!(t.inbox.try_recv().is_none());
}

#[tokio::test]
async fn a_busy_span_budget_answers_429() {
    let t = traced(100);
    let mut held = t.budget.hold();
    held.take(SPAN_MEMORY).unwrap();
    let r = t.s.send(post(ENVELOPE, &[], envelope(&[single()]))).await;
    assert_eq!(r.status, 429);
    assert_eq!(refused(&t.s), [("davy_busy", "span", 1)]);
    let r = t.s.send(traces(PROTOBUF, spans(1).encode_to_vec())).await;
    assert_eq!(r.status, 429);
    assert_eq!(busy(&t.s), [(1, 1)]);
    drop(held);
    let r = t.s.send(traces(PROTOBUF, spans(1).encode_to_vec())).await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn an_error_beside_spans_is_stored_with_the_trace_queue_full() {
    let t = traced(2);
    let one = post(ENVELOPE, &[], envelope(&[transaction()]));
    assert_eq!(t.s.send(one).await.status, 200);
    let error = (
        json!({"type": "event"}),
        "{\"message\":\"boom\"}".to_owned(),
    );
    let both = post(ENVELOPE, &[], envelope(&[error, transaction()]));
    let stored = async {
        loop {
            if let Ok(write) = t.s.error_inbox.try_recv() {
                drop(write.done.send(Ok(())));
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    let (r, ()) = tokio::join!(t.s.send(both), stored);
    assert_eq!(r.status, 200);
    assert_eq!(
        refused(&t.s),
        [("davy_busy", "span", 2), ("davy_busy", "transaction", 1)]
    );
    assert_eq!(t.inbox.try_recv().unwrap().spans.len(), 2);
    assert!(t.inbox.try_recv().is_none());
}

/// Parsing a 10 MiB container takes about 41 MiB, more than the whole
/// shared budget: it is paid from the span budget, and the envelope's
/// bytes go back to the shared one before it is parsed.
#[tokio::test]
async fn a_10_mib_container_leaves_the_shared_budget_whole() {
    let t = traced(1000);
    let (header, mut payload) = container(1000, 10_000);
    payload.push_str(&" ".repeat(MAX_CONTAINER - payload.len()));
    let r =
        t.s.send(post(ENVELOPE, &[], envelope(&[(header, payload)])))
            .await;
    assert_eq!(r.status, 200);
    assert_eq!(t.inbox.try_recv().unwrap().spans.len(), 1000);
    assert!(whole(&t));
}

#[path = "http_traces_more.rs"]
mod more;
