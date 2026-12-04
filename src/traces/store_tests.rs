use super::{
    COMMIT_AT_HEAP, MAX_OPEN_DAYS, State, StoredSpan, TraceQueue, TraceQueueError, TraceWriter,
    floor::{Floor, back, roomy},
    read_trace,
};
use crate::{
    logs::otlp::Encoding,
    test_support::scratch,
    time::DAY_NS,
    traces::{AttrValue, Batch, Keep, Span, SpanKind, SpanSource, SpanStatus, heap, otlp},
};
use jiff::civil::{Date, date};
use serde_json::json;

pub(super) const TRACE: [u8; 16] = [
    0x5b, 0x8e, 0xff, 0xf7, 0x98, 0x03, 0x81, 0x03, 0xd2, 0x69, 0xb6, 0x33, 0x81, 0x3f, 0xc6, 0x0c,
];
const ROOT: [u8; 8] = [0xee, 0xe1, 0x9b, 0x7e, 0xc3, 0xc1, 0xb1, 0x74];
const CHILD: [u8; 8] = [0xee, 0xe1, 0x9b, 0x7e, 0xc3, 0xc1, 0xb1, 0x75];
/// 2026-12-04T00:00:00Z.
pub(super) const MIDNIGHT: i64 = 1_796_342_400_000_000_000;
const GIB: u64 = 1024 * 1024 * 1024;

/// A request whose root span starts on 3 December and ends on 4 December,
/// with a child that ends before midnight.
fn across_midnight() -> Batch {
    let body = json!({"resourceSpans": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": "checkout"}},
            {"key": "host.name", "value": {"stringValue": "web-1"}},
        ]},
        "scopeSpans": [{"spans": [
            {
                "traceId": "5b8efff798038103d269b633813fc60c",
                "spanId": "eee19b7ec3c1b174",
                "name": "GET /cart",
                "kind": 2,
                "startTimeUnixNano": "1796342399500000000",
                "endTimeUnixNano": "1796342400250000000",
                "status": {"code": 2},
                "attributes": [{"key": "http.route", "value": {"stringValue": "/cart"}}],
            },
            {
                "traceId": "5b8efff798038103d269b633813fc60c",
                "spanId": "eee19b7ec3c1b175",
                "parentSpanId": "eee19b7ec3c1b174",
                "name": "SELECT carts",
                "kind": 3,
                "startTimeUnixNano": "1796342399600000000",
                "endTimeUnixNano": "1796342399900000000",
                "attributes": [{"key": "db.rows", "value": {"intValue": "3"}}],
            },
        ]}],
    }]});
    let body = serde_json::to_vec(&body).unwrap();
    let price = otlp::price(&body, Encoding::Json).unwrap();
    let mut batch = Batch::new();
    otlp::parse(&body, Encoding::Json, price, 7, &mut otlp::keep, &mut batch).unwrap();
    assert_eq!(batch.spans.len(), 2);
    batch
}

#[test]
fn a_trace_across_midnight_is_written_to_both_days_and_read_back() {
    let root = scratch("trace-midnight");
    // A volume with room, so the test runs the same on a disk that is
    // below the floor.
    let writer = TraceWriter::start_on(root.clone(), roomy).unwrap();
    writer.queue.push(across_midnight()).unwrap();
    drop(writer.queue);
    writer.thread.join().unwrap();

    let child = StoredSpan {
        project_id: 7,
        trace_id: TRACE,
        span_id: CHILD,
        parent_span_id: Some(ROOT),
        end: MIDNIGHT - 100_000_000,
        duration: 300_000_000,
        name: "SELECT carts".into(),
        op: None,
        service: Some("checkout".into()),
        kind: SpanKind::Client,
        status: SpanStatus::Unset,
        segment: false,
        attributes: json!({"db.rows": 3}).as_object().unwrap().clone(),
    };
    let root_span = StoredSpan {
        project_id: 7,
        trace_id: TRACE,
        span_id: ROOT,
        parent_span_id: None,
        end: MIDNIGHT + 250_000_000,
        duration: 750_000_000,
        name: "GET /cart".into(),
        op: None,
        service: Some("checkout".into()),
        kind: SpanKind::Server,
        status: SpanStatus::Error,
        segment: true,
        attributes: json!({"http.route": "/cart", "resource.host.name": "web-1"})
            .as_object()
            .unwrap()
            .clone(),
    };
    assert_eq!(
        read_trace(&root, date(2026, 12, 3), 7, TRACE).unwrap(),
        [child]
    );
    assert_eq!(
        read_trace(&root, date(2026, 12, 4), 7, TRACE).unwrap(),
        [root_span]
    );
    assert_eq!(read_trace(&root, date(2026, 12, 5), 7, TRACE).unwrap(), []);
    assert_eq!(
        read_trace(&root, date(2026, 12, 4), 7, [1; 16]).unwrap(),
        []
    );
    // Another project's trace of the same id is not this one.
    assert_eq!(read_trace(&root, date(2026, 12, 4), 8, TRACE).unwrap(), []);
}

/// A bare span of the test trace that ends at `end`.
pub(super) fn span(span_id: u8, end: i64) -> Span {
    Span {
        project_id: 1,
        trace_id: TRACE,
        span_id: [span_id; 8],
        parent_span_id: None,
        end,
        duration: 1_000,
        name: "job".into(),
        op: Some("queue.process".into()),
        service: None,
        kind: SpanKind::Unspecified,
        status: SpanStatus::Ok,
        segment: true,
        source: SpanSource::SpanV2,
        attributes: Vec::new(),
        resource: None,
    }
}

/// The span ids of the test trace the index of `day` holds.
pub(super) fn ids(root: &std::path::Path, day: Date) -> Vec<[u8; 8]> {
    let spans = read_trace(root, day, 1, TRACE).unwrap();
    spans.into_iter().map(|s| s.span_id).collect()
}

#[test]
fn the_writer_keeps_two_days_open_and_closes_the_one_written_least_recently() {
    let root = scratch("trace-open-days");
    std::fs::create_dir_all(&root).unwrap();
    let mut state = State::new(root.clone());
    let (d2, d3, d4) = (date(2026, 12, 2), date(2026, 12, 3), date(2026, 12, 4));
    state.add(vec![span(2, MIDNIGHT - 2 * DAY_NS)]).unwrap();
    state.add(vec![span(3, MIDNIGHT - DAY_NS)]).unwrap();
    assert_eq!(state.open_days(), [d2, d3]);
    state.add(vec![span(4, MIDNIGHT)]).unwrap();
    assert_eq!(MAX_OPEN_DAYS, 2);
    assert_eq!(state.open_days(), [d3, d4]);
    // The closed day was committed as it closed.
    assert_eq!(ids(&root, d2), [[2; 8]]);
    state.add(vec![span(5, MIDNIGHT - DAY_NS)]).unwrap();
    state.add(vec![span(6, MIDNIGHT - 2 * DAY_NS)]).unwrap();
    assert_eq!(state.open_days(), [d2, d3]);
    state.close_all().unwrap();
    assert_eq!(state.open_days(), []);
    assert_eq!(ids(&root, d2), [[2; 8], [6; 8]]);
    assert_eq!(ids(&root, d3), [[3; 8], [5; 8]]);
    assert_eq!(ids(&root, d4), [[4; 8]]);
}

#[test]
fn a_day_that_cannot_open_loses_only_its_own_spans() {
    let root = scratch("trace-stray-day");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("2026-12-03"), "not an index").unwrap();
    let mut state = State::new(root.clone());
    let spans = vec![
        span(1, MIDNIGHT - 1),
        span(2, MIDNIGHT),
        span(3, MIDNIGHT - 2),
    ];
    assert!(state.add(spans).is_err());
    state.close_all().unwrap();
    assert_eq!(ids(&root, date(2026, 12, 4)), [[2; 8]]);
}

#[test]
fn the_trace_queue_refuses_spans_while_the_disk_is_low() {
    let floor = Floor::default();
    let (queue, inbox) = TraceQueue::bounded(10, 1 << 20, floor.clone());
    let one = || {
        let mut batch = Batch::new();
        batch.spans = vec![span(1, MIDNIGHT)];
        batch.recount();
        batch
    };
    assert_eq!(floor.read(0, 100 * GIB), Some(true));
    assert!(queue.low_disk());
    assert_eq!(queue.push(one()), Err(TraceQueueError::LowDisk));
    assert!(inbox.try_recv().is_none());
    assert_eq!(floor.read(back(100 * GIB), 100 * GIB), Some(false));
    assert_eq!(queue.push(one()), Ok(()));
    assert_eq!(inbox.try_recv().map(|b| b.spans.len()), Some(1));
}

#[test]
fn the_trace_queue_weighs_a_batch_whole() {
    let (queue, _inbox) = TraceQueue::bounded(10, 1 << 20, Floor::default());
    let mut batch = Batch::new();
    batch.spans = (1..=11).map(|i| span(i, MIDNIGHT)).collect();
    batch.recount();
    assert!(!queue.has_room(&batch));
    assert_eq!(queue.push(batch), Err(TraceQueueError::TooLarge));
}

#[test]
fn the_writer_commits_once_the_spans_it_handed_over_weigh_the_cap() {
    let root = scratch("trace-commit-heap");
    std::fs::create_dir_all(&root).unwrap();
    let mut state = State::new(root.clone());
    let heavy = |id: u8| {
        let mut s = span(id, MIDNIGHT);
        s.attributes = vec![("blob".into(), AttrValue::Str("x".repeat(1 << 20)))];
        s
    };
    assert_eq!(COMMIT_AT_HEAP, 32 << 20);
    // Each span weighs a little over 1 MiB, so 32 reach the cap and the
    // 33rd is written after a commit of the first 32.
    assert!(heap(&heavy(1)) > 1 << 20);
    state.add((1..=31).map(heavy).collect()).unwrap();
    assert_eq!(ids(&root, date(2026, 12, 4)).len(), 0);
    state.add((32..=33).map(heavy).collect()).unwrap();
    assert_eq!(ids(&root, date(2026, 12, 4)).len(), 32);
    state.close_all().unwrap();
    assert_eq!(ids(&root, date(2026, 12, 4)).len(), 33);
}

#[test]
fn a_queue_without_its_writer_refuses_spans_as_stopped() {
    let (queue, inbox) = TraceQueue::bounded(10, 1 << 20, Floor::default());
    drop(inbox);
    let mut batch = Batch::new();
    batch.spans = vec![span(1, MIDNIGHT)];
    batch.recount();
    assert_eq!(queue.push(batch), Err(TraceQueueError::Stopped));
}

#[test]
fn a_span_kept_at_a_keep_rate_stores_davy_keep() {
    let root = scratch("trace-keep");
    let writer = TraceWriter::start_on(root.clone(), roomy).unwrap();
    let mut batch = across_midnight();
    // The low 56 bits of the trace id are 0x69b6… of 2^56, about 0.41.
    batch.sample(Keep::of(500_000).unwrap());
    assert_eq!(batch.spans.len(), 2);
    writer.queue.push(batch).unwrap();
    drop(writer.queue);
    writer.thread.join().unwrap();
    let stored = read_trace(&root, date(2026, 12, 3), 7, TRACE).unwrap();
    assert_eq!(stored[0].attributes["davy.keep"], json!(0.5));
    assert_eq!(stored[0].attributes["db.rows"], json!(3));
}
