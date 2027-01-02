//! Sentry `trace_metric` items with and without `--unstable-metrics`. The
//! payloads are written from the protocol ("Wire protocol" under
//! "Metrics" in docs/design.md), not captured from an SDK.

use super::*;
use crate::http::body::SPAN_MEMORY;
use crate::metrics::sentry::CONTENT_TYPE;
use crate::traces::store::{QUEUE_BYTES, QUEUE_SPANS, TraceQueue, floor::Floor};

const ENVELOPE: &str = "/api/1/envelope/?sentry_key=key-a";
const TRACE: &str = "5b8efff798038103d269b633813fc60c";

/// A server with metrics on, and where it hands their points.
struct Metered {
    s: Server,
    metrics: Metrics,
}

/// The time of [`metric`], unix nanoseconds: the clock of a server
/// whose metrics are in the window.
const AT: i64 = 1_735_120_800_500_000_000;

fn metered() -> Metered {
    spanned(Some(metrics_at(AT))).0
}

/// Metrics with fixed keys, read on a clock stopped at `now`.
fn metrics_at(now: i64) -> Metrics {
    Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(move || now))
}

/// A server with `metrics`, and its span budget.
fn spanned(metrics: Option<Metrics>) -> (Metered, Budget) {
    let (queue, inbox) = TraceQueue::bounded(QUEUE_SPANS, QUEUE_BYTES, Floor::default());
    let traces = Traces::new(queue);
    let budget = traces.budget.clone();
    let s = Server {
        _spans: Some(inbox),
        ..server_with(traces, metrics.clone())
    };
    let metrics = metrics.unwrap_or_else(|| metrics_at(AT));
    (Metered { s, metrics }, budget)
}

fn metric(name: &str) -> String {
    format!(
        r#"{{"timestamp":1735120800.5,"trace_id":"{TRACE}","name":"{name}","type":"counter","value":1}}"#
    )
}

/// A `trace_metric` item header and payload, its header saying `count`
/// and `content_type`.
fn item(count: usize, content_type: &str, metrics: &[String]) -> String {
    format!(
        "{{\"type\":\"trace_metric\",\"item_count\":{count},\"content_type\":\"{content_type}\"}}\n{{\"items\":[{}]}}\n",
        metrics.join(",")
    )
}

fn envelope(items: &[String]) -> String {
    format!("{{}}\n{}", items.concat())
}

/// The refusals counted, emptying the gate.
fn refused(s: &Server) -> Vec<(&'static str, &'static str, i64)> {
    let mut refused: Vec<_> = (s.usage.gate().take().refused.into_iter())
        .map(|r| (r.reason, r.category, r.quantity))
        .collect();
    refused.sort_unstable();
    refused
}

#[tokio::test]
async fn without_the_flag_metrics_are_dropped_and_held_off_for_a_day() {
    let s = server();
    let body = envelope(&[item(1, CONTENT_TYPE, &[metric("jobs")])]);
    let r = s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.headers["x-sentry-rate-limits"],
        "86400:replay;profile;profile_chunk;trace_metric:organization"
    );
    assert_eq!(refused(&s), vec![], "dropped, not refused");
}

#[tokio::test]
async fn with_the_flag_metrics_are_taken() {
    let m = metered();
    let body = envelope(&[item(2, CONTENT_TYPE, &[metric("jobs"), metric("mails")])]);
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.headers["x-sentry-rate-limits"],
        "86400:replay;profile;profile_chunk:organization"
    );
    let reply: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(reply["id"].as_str().unwrap().len(), 32);
    assert_eq!(m.metrics.taken(), 2);
    assert_eq!(refused(&m.s), vec![]);
}

#[tokio::test]
async fn one_bad_metric_is_refused_alone() {
    let m = metered();
    let metrics = [metric("jobs"), metric("9 jobs"), metric("mails")];
    let body = envelope(&[item(3, CONTENT_TYPE, &metrics)]);
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(m.metrics.taken(), 2);
    assert_eq!(refused(&m.s), vec![("davy_invalid", "trace_metric", 1)]);
}

#[tokio::test]
async fn a_wrong_count_or_content_type_refuses_the_item() {
    let m = metered();
    let two = [metric("jobs"), metric("mails")];
    let body = envelope(&[
        item(3, CONTENT_TYPE, &two),
        item(2, "application/json", &two),
        item(1, CONTENT_TYPE, &[metric("jobs")]),
    ]);
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(m.metrics.taken(), 1, "the good item is taken");
    assert_eq!(refused(&m.s), vec![("davy_invalid", "trace_metric", 4)]);
}

#[tokio::test]
async fn the_metrics_of_an_envelope_refused_whole_are_counted() {
    let m = metered();
    let body = envelope(&[
        "{\"type\":\"event\"}\nnot json\n".to_owned(),
        item(2, CONTENT_TYPE, &[metric("jobs"), metric("mails")]),
    ]);
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 400);
    assert_eq!(m.metrics.taken(), 0);
    assert_eq!(refused(&m.s), vec![("davy_invalid", "trace_metric", 2)]);
}

#[tokio::test]
async fn the_points_of_a_request_that_fails_are_not_taken() {
    let m = metered();
    let log = "{\"type\":\"log\"}\n{\"items\":[{\"timestamp\":1735120800.5,\"level\":\"info\",\"body\":\"x\"}]}\n";
    for _ in 0..3 {
        let r =
            m.s.send(post(ENVELOPE, &[], envelope(&[log.to_owned()])))
                .await;
        assert_eq!(r.status, 200, "the log queue fills");
    }
    let both = envelope(&[log.to_owned(), item(1, CONTENT_TYPE, &[metric("jobs")])]);
    let r = m.s.send(post(ENVELOPE, &[], both)).await;
    assert_eq!(r.status, 429);
    assert_eq!(m.metrics.taken(), 0);
    assert_eq!(refused(&m.s), vec![("davy_busy", "trace_metric", 1)]);
    let minutes = m.metrics.refusals().drain(i64::MAX);
    assert_eq!(minutes.len(), 1, "marked refused in its minute");
}

/// Spans refused beside a `trace_metric` item: without the flag the item
/// is dropped, so the envelope held spans alone and answers `429`; with it
/// the item is taken and the envelope answers `200`.
#[tokio::test]
async fn refused_spans_beside_metrics_answer_by_the_flag() {
    let span = format!(
        "{{\"type\":\"span\"}}\n{{\"trace_id\":\"{TRACE}\",\"span_id\":\"00f067aa0ba902b7\",\"start_timestamp\":1735120800.0,\"timestamp\":1735120801.0,\"is_segment\":true}}\n"
    );
    for (metrics, status, taken) in [(None, 429, 0), (Some(metrics_at(AT)), 200, 1)] {
        let (m, budget) = spanned(metrics);
        let mut held = budget.hold();
        held.take(SPAN_MEMORY).unwrap();
        let body = envelope(&[span.clone(), item(1, CONTENT_TYPE, &[metric("jobs")])]);
        let r = m.s.send(post(ENVELOPE, &[], body)).await;
        assert_eq!((r.status, m.metrics.taken()), (status, taken));
        assert_eq!(refused(&m.s), vec![("davy_busy", "span", 1)]);
    }
}

#[tokio::test]
async fn store_never_reads_metrics() {
    let m = metered();
    let body = envelope(&[item(1, CONTENT_TYPE, &[metric("jobs")])]);
    let r =
        m.s.send(post("/api/1/store/?sentry_key=key-a", &[], body))
            .await;
    assert_eq!(r.status, 400, "not an event");
    assert_eq!(m.metrics.taken(), 0);
    assert_eq!(refused(&m.s), vec![]);
}

#[tokio::test]
async fn a_trace_id_of_zeros_is_taken() {
    let m = metered();
    let zeros = metric("jobs").replace(TRACE, &"0".repeat(32));
    let r =
        m.s.send(post(
            ENVELOPE,
            &[],
            envelope(&[item(1, CONTENT_TYPE, &[zeros])]),
        ))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(m.metrics.taken(), 1);
    assert_eq!(refused(&m.s), vec![]);
}

#[tokio::test]
async fn a_metric_out_of_the_window_is_refused() {
    let hours_49 = 49 * 3_600 * 1_000_000_000;
    let m = spanned(Some(metrics_at(AT + hours_49))).0;
    let body = envelope(&[item(1, CONTENT_TYPE, &[metric("jobs")])]);
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(m.metrics.taken(), 0);
    assert_eq!(
        refused(&m.s),
        vec![("davy_out_of_window", "trace_metric", 1)]
    );
}

/// Below the metric floor metrics are refused, and marked refused in
/// their minute, while the spans of the same envelope go on as before.
#[tokio::test]
async fn the_metric_floor_refuses_metrics_while_spans_pass() {
    let m = metered();
    assert_eq!(m.metrics.floor().read(0, 1 << 40), Some(true));
    let span = format!(
        "{{\"type\":\"span\"}}\n{{\"trace_id\":\"{TRACE}\",\"span_id\":\"00f067aa0ba902b7\",\"start_timestamp\":1735120800.0,\"timestamp\":1735120801.0,\"is_segment\":true}}\n"
    );
    let body = envelope(&[
        span,
        item(2, CONTENT_TYPE, &[metric("jobs"), metric("mails")]),
    ]);
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(m.metrics.taken(), 0);
    // The span goes on to the span window, which reads Davy's own clock
    // and finds it old: the metric floor did not stop it.
    assert_eq!(
        refused(&m.s),
        vec![
            ("davy_low_disk", "trace_metric", 2),
            ("davy_out_of_window", "span", 1)
        ]
    );
    let minutes = m.metrics.refusals().drain(i64::MAX);
    assert_eq!(minutes.iter().map(|(_, n)| n).sum::<u64>(), 1);
}

/// A log batch larger than the whole log queue is a fault of the request,
/// a `413`: the metrics beside it count as `davy_too_large`, unmarked.
#[tokio::test]
async fn the_metrics_beside_a_batch_larger_than_the_queue_are_too_large() {
    let m = metered();
    let record = r#"{"timestamp":1735120800.5,"level":"info","body":"x"}"#;
    let log = format!(
        "{{\"type\":\"log\"}}\n{{\"items\":[{}]}}\n",
        [record; 4].join(",")
    );
    let body = envelope(&[log, item(1, CONTENT_TYPE, &[metric("jobs")])]);
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 413);
    assert_eq!(m.metrics.taken(), 0);
    let metrics: Vec<_> = (refused(&m.s).into_iter())
        .filter(|(_, category, _)| *category == "trace_metric")
        .collect();
    assert_eq!(metrics, vec![("davy_too_large", "trace_metric", 1)]);
    assert_eq!(m.metrics.refusals().drain(i64::MAX), vec![], "not marked");
}

/// An item that finds the body budget spent marks the request refused;
/// the queue refusing the rest of it after marks it no second time.
#[tokio::test]
async fn a_request_refused_twice_is_marked_once() {
    let m = metered();
    let log = "{\"type\":\"log\"}\n{\"items\":[{\"timestamp\":1735120800.5,\"level\":\"info\",\"body\":\"x\"}]}\n";
    for _ in 0..3 {
        let r =
            m.s.send(post(ENVELOPE, &[], envelope(&[log.to_owned()])))
                .await;
        assert_eq!(r.status, 200, "the log queue fills");
    }
    let many: Vec<String> = (0..2_000).map(|i| metric(&format!("m{i}"))).collect();
    let body = envelope(&[
        log.to_owned(),
        item(1, CONTENT_TYPE, &[metric("jobs")]),
        item(many.len(), CONTENT_TYPE, &many),
    ]);
    // Room for the body and the small item, not for the large one.
    let mut others = m.s.budget.hold();
    others
        .take(BUDGET - 2 * body.len() - (256 << 10))
        .expect("most of the budget");
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 429);
    assert_eq!(m.metrics.taken(), 0);
    let minutes = m.metrics.refusals().drain(i64::MAX);
    assert_eq!(
        minutes.iter().map(|(_, n)| n).sum::<u64>(),
        1,
        "{minutes:?}"
    );
}

/// An item that finds the body budget spent marks the request refused;
/// the metric floor refusing the points of its other item after marks it
/// no second time.
#[tokio::test]
async fn a_request_busy_and_below_the_floor_is_marked_once() {
    let m = metered();
    assert_eq!(m.metrics.floor().read(0, 1 << 40), Some(true));
    let many: Vec<String> = (0..2_000).map(|i| metric(&format!("m{i}"))).collect();
    let body = envelope(&[
        item(1, CONTENT_TYPE, &[metric("jobs")]),
        item(many.len(), CONTENT_TYPE, &many),
    ]);
    // Room for the body and the small item, not for the large one.
    let mut others = m.s.budget.hold();
    others
        .take(BUDGET - 2 * body.len() - (256 << 10))
        .expect("most of the budget");
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(m.metrics.taken(), 0);
    assert_eq!(
        refused(&m.s),
        vec![
            ("davy_busy", "trace_metric", 2_000),
            ("davy_low_disk", "trace_metric", 1)
        ]
    );
    let minutes = m.metrics.refusals().drain(i64::MAX);
    assert_eq!(
        minutes.iter().map(|(_, n)| n).sum::<u64>(),
        1,
        "{minutes:?}"
    );
}

#[path = "http_metrics_otlp.rs"]
mod otlp;
