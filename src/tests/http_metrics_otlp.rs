//! OTLP's `/v1/metrics` with and without `--unstable-metrics`. The bodies
//! are built from the protocol's messages, and the server's clock is
//! stopped at [`NOW`] and moved by hand.

use super::*;
use crate::metrics::{Kind, Point, Value};
use crate::traces::store::{QUEUE_BYTES, QUEUE_SPANS, TraceQueue, floor::Floor};
use opentelemetry_proto::tonic::{
    collector::metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse},
    metrics::v1::{
        AggregationTemporality, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge,
        Histogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
        metric::Data, number_data_point,
    },
};
use prost::Message;
use serde_json::Value as Json;
use std::sync::atomic::{AtomicI64, Ordering};

const PROTOBUF: &str = "application/x-protobuf";
const JSON: &str = "application/json";
/// 2027-01-15 08:00:00 UTC.
const NOW: i64 = 1_800_000_000_000_000_000;
const SECOND: i64 = 1_000_000_000;
const DELTA: i32 = AggregationTemporality::Delta as i32;
const CUMULATIVE: i32 = AggregationTemporality::Cumulative as i32;

/// A server with metrics on, where it hands their points, and its clock.
struct Metered {
    s: Server,
    metrics: Metrics,
    clock: Arc<AtomicI64>,
}

fn metered() -> Metered {
    let clock = Arc::new(AtomicI64::new(NOW));
    let read = Arc::clone(&clock);
    let metrics = Metrics::with(
        [[1; 32], [2; 32], [3; 32]],
        Arc::new(move || read.load(Ordering::Relaxed)),
    );
    let (queue, inbox) = TraceQueue::bounded(QUEUE_SPANS, QUEUE_BYTES, Floor::default());
    let s = Server {
        _spans: Some(inbox),
        ..server_with(Traces::new(queue), Some(metrics.clone()))
    };
    Metered { s, metrics, clock }
}

fn ns(at: i64) -> u64 {
    u64::try_from(at).unwrap()
}

fn number(start: i64, at: i64, value: f64) -> NumberDataPoint {
    NumberDataPoint {
        start_time_unix_nano: ns(start),
        time_unix_nano: ns(at),
        value: Some(number_data_point::Value::AsDouble(value)),
        ..Default::default()
    }
}

fn metric(name: &str, data: Data) -> Metric {
    Metric {
        name: name.into(),
        data: Some(data),
        ..Default::default()
    }
}

fn sum(name: &str, temporality: i32, monotonic: bool, point: NumberDataPoint) -> Metric {
    metric(
        name,
        Data::Sum(Sum {
            data_points: vec![point],
            aggregation_temporality: temporality,
            is_monotonic: monotonic,
        }),
    )
}

fn histogram(name: &str, temporality: i32, start: i64, at: i64, counts: [u64; 3]) -> Metric {
    let point = HistogramDataPoint {
        start_time_unix_nano: ns(start),
        time_unix_nano: ns(at),
        count: counts.iter().sum(),
        sum: Some(12.0),
        bucket_counts: counts.to_vec(),
        explicit_bounds: vec![1.0, 10.0],
        min: Some(0.5),
        max: Some(11.0),
        ..Default::default()
    };
    let data_points = vec![point];
    let aggregation_temporality = temporality;
    metric(
        name,
        Data::Histogram(Histogram {
            data_points,
            aggregation_temporality,
        }),
    )
}

fn request(metrics: Vec<Metric>) -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn encoded(content_type: &str, request: &ExportMetricsServiceRequest) -> Vec<u8> {
    match content_type {
        PROTOBUF => request.encode_to_vec(),
        _ => serde_json::to_vec(request).unwrap(),
    }
}

fn metrics_post(content_type: &str, body: impl Into<Body>) -> Request<Body> {
    post(
        "/v1/metrics",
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

/// The points refused as an answer's `partial_success` says, and its
/// message, or none for an answer without one.
fn rejected(content_type: &str, body: &[u8]) -> Option<(i64, String)> {
    if content_type == PROTOBUF {
        let answer = ExportMetricsServiceResponse::decode(body).unwrap();
        return answer
            .partial_success
            .map(|p| (p.rejected_data_points, p.error_message));
    }
    let answer: Json = serde_json::from_slice(body).unwrap();
    let partial = answer.get("partialSuccess")?;
    let n = partial["rejectedDataPoints"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    Some((n, partial["errorMessage"].as_str().unwrap().to_owned()))
}

/// The name, kind and value of each point.
fn seen(points: &[Point]) -> Vec<(&str, Kind, &Value)> {
    points
        .iter()
        .map(|p| (p.series.name(), p.series.kind(), &p.value))
        .collect()
}

#[tokio::test]
async fn without_the_flag_v1_metrics_is_not_served() {
    let s = server();
    let body = encoded(PROTOBUF, &request(Vec::new()));
    let r = s.send(metrics_post(PROTOBUF, body)).await;
    assert_eq!(r.status, 404);
    assert_eq!(refused(&s), []);
}

/// One metric of each row of the table at `at`. The cumulative ones
/// grow by 15 and by one point in the middle bucket each minute.
fn rows(at: i64) -> ExportMetricsServiceRequest {
    let start = NOW - 60 * SECOND;
    let minutes = u32::try_from((at - NOW) / (60 * SECOND)).unwrap();
    let grown = f64::from(minutes);
    let middle = u64::from(minutes);
    request(vec![
        sum("sent", DELTA, true, number(start, at, 3.0)),
        sum("moved", DELTA, false, number(start, at, -2.0)),
        sum("queued", CUMULATIVE, false, number(start, at, 7.0)),
        sum(
            "served",
            CUMULATIVE,
            true,
            number(start, at, 40.0 + 15.0 * grown),
        ),
        metric(
            "heat",
            Data::Gauge(Gauge {
                data_points: vec![number(0, at, 21.5)],
            }),
        ),
        histogram("took", DELTA, start, at, [1, 2, 0]),
        histogram("waited", CUMULATIVE, start, at, [1, middle, 1]),
    ])
}

/// Each row, sent twice a minute apart. A new project's cumulative
/// streams start before its horizon, so their first points are
/// baselines and their second ones count what they grew by.
#[tokio::test]
async fn each_row_of_the_table_is_taken_in_both_encodings() {
    for content_type in [PROTOBUF, JSON] {
        let m = metered();
        for at in [NOW, NOW + 60 * SECOND] {
            m.clock.store(at, Ordering::Relaxed);
            let body = encoded(content_type, &rows(at));
            let r = m.s.send(metrics_post(content_type, body)).await;
            assert_eq!((r.status, r.content_type()), (200, content_type));
            assert_eq!(rejected(content_type, &r.body), None);
        }
        let points = m.metrics.kept();
        let kinds: Vec<_> = seen(&points).iter().map(|(n, k, _)| (*n, *k)).collect();
        let (first, second) = kinds.split_at(5);
        let fresh = [
            ("sent", Kind::Counter),
            ("moved", Kind::Counter),
            ("queued", Kind::Gauge),
            ("heat", Kind::Gauge),
            ("took", Kind::Histogram),
        ];
        assert_eq!(first, fresh, "{content_type}");
        let mut every = fresh.to_vec();
        every.insert(3, ("served", Kind::Counter));
        every.push(("waited", Kind::Histogram));
        assert_eq!(second, every, "{content_type}");
        assert_eq!(points[0].value, Value::Count(3.0));
        assert_eq!(points[2].value, Value::Gauge(7.0));
        assert_eq!(points[8].value, Value::Count(15.0));
        let Value::Buckets(waited) = &points[11].value else {
            panic!("a histogram has buckets");
        };
        let delta = (waited.counts(), waited.count(), waited.min());
        assert_eq!(delta, ([0, 1, 0].as_slice(), 1, None));
        assert_eq!(refused(&m.s), []);
    }
}

/// A cumulative sum sent in two requests: the first point of a new
/// project's stream is a baseline, the second counts the increase.
#[tokio::test]
async fn a_cumulative_sum_counts_its_increase_across_requests() {
    let m = metered();
    let start = NOW - 60 * SECOND;
    let send = |value: f64, at: i64| {
        let body = request(vec![sum(
            "served",
            CUMULATIVE,
            true,
            number(start, at, value),
        )]);
        metrics_post(PROTOBUF, encoded(PROTOBUF, &body))
    };
    assert_eq!(m.s.send(send(10.0, NOW)).await.status, 200);
    assert_eq!(m.metrics.taken(), 0);
    m.clock.store(NOW + 60 * SECOND, Ordering::Relaxed);
    assert_eq!(m.s.send(send(25.0, NOW + 60 * SECOND)).await.status, 200);
    let points = m.metrics.kept();
    let values: Vec<_> = points.iter().map(|p| (p.at, &p.value)).collect();
    assert_eq!(values, [(NOW + 60 * SECOND, &Value::Count(15.0))]);
}

#[tokio::test]
async fn refused_points_answer_partial_success_and_are_counted() {
    for content_type in [PROTOBUF, JSON] {
        let m = metered();
        let exponential = Data::ExponentialHistogram(ExponentialHistogram {
            data_points: vec![ExponentialHistogramDataPoint {
                time_unix_nano: ns(NOW),
                ..Default::default()
            }],
            aggregation_temporality: DELTA,
        });
        let old = NOW - 49 * 3600 * SECOND;
        let body = request(vec![
            metric("spread", exponential),
            sum("sent", DELTA, true, number(old, old, 1.0)),
            sum("sent", DELTA, true, number(NOW, NOW, f64::NAN)),
            sum("sent", DELTA, true, number(NOW - SECOND, NOW, 2.0)),
        ]);
        let r =
            m.s.send(metrics_post(content_type, encoded(content_type, &body)))
                .await;
        assert_eq!((r.status, r.content_type()), (200, content_type));
        let (n, message) = rejected(content_type, &r.body).unwrap();
        assert_eq!(n, 3, "{message}");
        assert!(
            message
                .starts_with("3 data points rejected: 1 invalid, 1 unsupported, 1 out of window; "),
            "{message}"
        );
        assert_eq!(m.metrics.taken(), 1);
        assert_eq!(
            refused(&m.s),
            [
                ("davy_invalid", "trace_metric", 1),
                ("davy_out_of_window", "trace_metric", 1),
                ("davy_unsupported", "trace_metric", 1),
            ]
        );
    }
}

/// In JSON a temporality may be its enum name, and a metric whose data
/// does not read refuses its points as invalid instead of dropping them.
#[tokio::test]
async fn json_data_that_does_not_read_is_refused_not_dropped() {
    let m = metered();
    let point = |v: u32| format!(r#"{{"timeUnixNano":"{NOW}","asDouble":{v}}}"#);
    let body = format!(
        r#"{{"resourceMetrics":[{{"scopeMetrics":[{{"metrics":[
        {{"name":"sent","sum":{{"aggregationTemporality":"AGGREGATION_TEMPORALITY_DELTA",
          "isMonotonic":true,"dataPoints":[{}]}}}},
        {{"name":"lost","sum":{{"aggregationTemporality":1,"isMonotonic":"yes",
          "dataPoints":[{},{}]}}}}]}}]}}]}}"#,
        point(3),
        point(1),
        point(2),
    );
    let r = m.s.send(metrics_post(JSON, body)).await;
    assert_eq!((r.status, r.content_type()), (200, JSON));
    let (n, message) = rejected(JSON, &r.body).unwrap();
    assert_eq!(n, 2, "{message}");
    assert!(
        message.starts_with("2 data points rejected: 2 invalid; metric \"lost\""),
        "{message}"
    );
    let points = m.metrics.kept();
    assert_eq!(seen(&points), [("sent", Kind::Counter, &Value::Count(3.0))]);
    assert_eq!(refused(&m.s), [("davy_invalid", "trace_metric", 2)]);
}

/// A body that does not decode answers as `/v1/traces` answers it: `400`
/// with a `google.rpc.Status` of `INVALID_ARGUMENT` in the request's own
/// encoding, as do a missing or wrong key and an unknown content type.
#[tokio::test]
async fn refusals_answer_as_v1_traces_does() {
    let m = metered();
    let unauthorized = |key: Option<&str>| {
        let auth = key.map(|k| format!("Bearer {k}"));
        let mut headers = vec![("content-type", PROTOBUF)];
        headers.extend(auth.as_deref().map(|a| ("authorization", a)));
        post("/v1/metrics", &headers, Body::empty())
    };
    for (key, status) in [(None, 401), (Some("wrong"), 403)] {
        let r = m.s.send(unauthorized(key)).await;
        assert_eq!((r.status, r.content_type()), (status, PROTOBUF));
    }
    assert_eq!(m.s.send(metrics_post("text/plain", "x")).await.status, 415);
    let r =
        m.s.send(metrics_post(JSON, "{\"resourceMetrics\":7}"))
            .await;
    assert_eq!((r.status, r.content_type()), (400, JSON));
    let status: Json = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(status["code"], 3);
    let r =
        m.s.send(metrics_post(PROTOBUF, vec![0xff, 0xff, 0xff]))
            .await;
    assert_eq!((r.status, r.content_type()), (400, PROTOBUF));
    // Field 1 of a `google.rpc.Status`, its code, is 3.
    assert_eq!(r.body.get(..2), Some([0x08, 3].as_slice()));
    assert_eq!(m.metrics.taken(), 0);
    assert_eq!(refused(&m.s), []);
}

/// Below the metric floor a request is refused before its body is read:
/// `429` with the floor in its own encoding, `Retry-After: 60`, counted
/// and marked refused, and the next point of each stream is a baseline.
#[tokio::test]
async fn the_metric_floor_refuses_a_request_whole() {
    let m = metered();
    let start = NOW - 60 * SECOND;
    let send = |value: f64, at: i64| {
        let body = request(vec![sum(
            "served",
            CUMULATIVE,
            true,
            number(start, at, value),
        )]);
        metrics_post(JSON, encoded(JSON, &body))
    };
    assert_eq!(m.s.send(send(10.0, NOW)).await.status, 200);
    assert_eq!(m.metrics.floor().read(0, 1 << 40), Some(true));
    m.clock.store(NOW + 60 * SECOND, Ordering::Relaxed);
    let r = m.s.send(send(25.0, NOW + 60 * SECOND)).await;
    assert_eq!((r.status, r.content_type()), (429, JSON));
    assert_eq!(r.headers["retry-after"], "60");
    let status: Json = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(status["message"], m.metrics.floor().refusal().as_str());
    let flush = m.s.usage.gate().take();
    let requests: Vec<_> = (flush.requests.iter())
        .map(|r| (r.reason, r.quantity))
        .collect();
    assert_eq!(requests, [("davy_low_disk", 1)]);
    let minutes = m.metrics.refusals().drain(i64::MAX);
    assert_eq!(minutes.len(), 1, "marked refused in its minute");

    assert_eq!(m.metrics.floor().read(1 << 40, 1 << 40), Some(false));
    m.clock.store(NOW + 120 * SECOND, Ordering::Relaxed);
    assert_eq!(m.s.send(send(40.0, NOW + 120 * SECOND)).await.status, 200);
    assert_eq!(m.metrics.kept(), [], "a baseline after the refusal");
}

/// A full metric queue refuses a request with `429`, marked refused in
/// its minute: the sender retries it later.
#[tokio::test]
async fn a_full_metric_queue_answers_429() {
    let m = metered();
    let points = (0..8_192).map(|i| number(NOW - SECOND, NOW, f64::from(i)));
    let body = request(vec![metric(
        "sent",
        Data::Sum(Sum {
            data_points: points.collect(),
            aggregation_temporality: DELTA,
            is_monotonic: true,
        }),
    )]);
    let body = encoded(PROTOBUF, &body);
    let mut statuses = Vec::new();
    while statuses.last() != Some(&429) && statuses.len() < 10 {
        statuses.push(m.s.send(metrics_post(PROTOBUF, body.clone())).await.status);
    }
    assert_eq!(
        statuses,
        [200, 200, 200, 200, 200, 200, 429],
        "50,000 points held"
    );
    assert_eq!(m.metrics.taken(), 6 * 8_192);
    assert_eq!(m.metrics.refusals().drain(i64::MAX).len(), 1);
    let flush = m.s.usage.gate().take();
    let requests: Vec<_> = (flush.requests.iter())
        .map(|r| (r.reason, r.quantity))
        .collect();
    assert_eq!(requests, [], "its points are counted, not a busy request");
    let points: Vec<_> = (flush.refused.iter())
        .map(|r| (r.reason, r.quantity))
        .collect();
    assert_eq!(points, [("davy_busy", 8_192)]);
}

/// A request that finds the metric budget spent by others is `429`,
/// counted as a busy request and marked refused in its minute.
#[tokio::test]
async fn a_spent_metric_budget_answers_429_marked_refused() {
    let m = metered();
    let mut others = m.metrics.budget().hold();
    others.take(crate::http::body::METRIC_MEMORY).unwrap();
    let body = request(vec![sum(
        "served",
        DELTA,
        true,
        number(NOW - SECOND, NOW, 1.0),
    )]);
    let r =
        m.s.send(metrics_post(PROTOBUF, encoded(PROTOBUF, &body)))
            .await;
    assert_eq!(r.status, 429);
    let flush = m.s.usage.gate().take();
    let requests: Vec<_> = (flush.requests.iter())
        .map(|r| (r.reason, r.quantity))
        .collect();
    assert_eq!(requests, [("davy_busy", 1)]);
    assert_eq!(m.metrics.refusals().drain(i64::MAX).len(), 1);
}

#[path = "http_metrics_quota.rs"]
mod quota;
