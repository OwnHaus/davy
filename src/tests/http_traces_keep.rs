//! A project's keep rate: the same traces kept in every project, the
//! spans kept marked with `davy.keep`, those dropped counted as
//! `davy_sampled`, and a rate of 0 that turns traces off an hour at a time.

use super::*;
use crate::{
    quota::Settings,
    time,
    traces::{AttrValue, Keep, hex, keep::KEEP, trace_id},
};

/// Kept at a rate of 0.5: byte 9 of the id is 0x10. Byte 8 is not read.
const KEPT: &str = "0123456789abcdefff10000000000001";
/// Dropped at a rate of 0.5: byte 9 of the id is 0xf0.
const DROPPED: &str = "0123456789abcdef00f0000000000001";

/// Gives projects `a` (1) and `b` (2) the keep rate `millionths`.
fn keep(t: &Traced, millionths: u32) {
    let s = Settings {
        keep: Keep::of(millionths),
        ..Settings::default()
    };
    let gate = t.s.usage.gate();
    gate.load(HashMap::from([(1, s), (2, s)]), time::now_ns());
}

/// A transaction of `trace` that ended now: its root and one child.
fn transaction_in(trace: &str) -> (Value, String) {
    let t = now();
    let child = json!({"span_id": CHILD, "parent_span_id": ROOT, "start_timestamp": t - 0.5, "timestamp": t});
    let tx = json!({
        "type": "transaction", "transaction": "GET /cart",
        "start_timestamp": t - 1.0, "timestamp": t,
        "contexts": {"trace": {"trace_id": trace, "span_id": ROOT}},
        "spans": [child]
    });
    (json!({"type": "transaction"}), tx.to_string())
}

/// The trace ids of the spans queued next, each once, and whether each
/// span carries `davy.keep` of 0.5.
fn queued(t: &Traced) -> (Vec<String>, bool) {
    let batch = t.inbox.try_recv().unwrap();
    let marked = (batch.spans.iter()).all(|s| {
        s.attributes
            .contains(&(KEEP.to_owned(), AttrValue::Float(0.5)))
    });
    let mut ids: Vec<_> = batch.spans.iter().map(|s| hex(&s.trace_id)).collect();
    ids.dedup();
    (ids, marked)
}

#[tokio::test]
async fn keep_is_the_same_per_trace_in_every_project_and_marks_davy_keep() {
    let t = traced(100);
    keep(&t, 500_000);
    let both = || envelope(&[transaction_in(KEPT), transaction_in(DROPPED)]);
    let a = t.s.send(post(ENVELOPE, &[], both())).await;
    assert_eq!(a.status, 200);
    assert_eq!(a.headers["x-sentry-rate-limits"], TRACE_RATE);
    assert_eq!(queued(&t), (vec![KEPT.to_owned()], true));
    let b = post("/api/2/envelope/?sentry_key=key-b", &[], both());
    assert_eq!(t.s.send(b).await.status, 200);
    assert_eq!(
        queued(&t),
        (vec![KEPT.to_owned()], true),
        "project b keeps the same trace"
    );
    assert_eq!(
        refused(&t.s),
        [
            ("davy_sampled", "span", 2),
            ("davy_sampled", "span", 2),
            ("davy_sampled", "transaction", 1),
            ("davy_sampled", "transaction", 1)
        ]
    );
    assert_eq!(taken(&t.s), 4, "the spans kept count as taken");
}

#[tokio::test]
async fn otlp_spans_the_keep_rate_drops_are_not_a_partial_success() {
    let t = traced(100);
    keep(&t, 500_000);
    let end = now_ns();
    let mut kept = wire(1, end);
    kept.trace_id = trace_id(KEPT).unwrap().to_vec();
    let mut dropped = wire(2, end);
    dropped.trace_id = trace_id(DROPPED).unwrap().to_vec();
    let body = request(vec![kept, dropped]).encode_to_vec();
    let r = t.s.send(traces(PROTOBUF, body)).await;
    assert_eq!(r.status, 200);
    let answer = ExportTraceServiceResponse::decode(&r.body[..]).unwrap();
    assert_eq!(answer.partial_success, None);
    assert_eq!(queued(&t), (vec![KEPT.to_owned()], true));
    assert_eq!(refused(&t.s), [("davy_sampled", "span", 1)]);
}

#[tokio::test]
async fn keep_0_answers_200_and_holds_back_spans_for_a_day() {
    let t = traced(100);
    keep(&t, 0);
    let r =
        t.s.send(post(ENVELOPE, &[], envelope(&[transaction_in(KEPT)])))
            .await;
    assert_eq!(r.status, 200);
    assert!(r.headers.get("retry-after").is_none());
    assert_eq!(
        r.headers["x-sentry-rate-limits"],
        format!("{TRACE_RATE}, 3600:transaction;span:project:davy_traces_off").as_str()
    );
    assert_eq!(
        refused(&t.s),
        [
            ("davy_traces_off", "span", 2),
            ("davy_traces_off", "transaction", 1)
        ]
    );
    let r = t.s.send(traces(JSON, "{\"resourceSpans\":[]}")).await;
    assert_eq!((r.status, &r.body[..]), (200, &b"{}"[..]));
    let flush = t.s.usage.gate().take();
    let requests: Vec<_> = (flush.requests.iter())
        .map(|r| (r.project, r.reason, r.quantity))
        .collect();
    assert_eq!(requests, [(1, "davy_traces_off", 1)]);
    assert!(t.inbox.try_recv().is_none());
    assert!(whole(&t));
}
