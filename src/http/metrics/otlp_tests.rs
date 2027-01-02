use super::*;
use crate::http::body::{Budget, MEMORY};
use opentelemetry_proto::tonic::{
    collector::metrics::v1::ExportMetricsServiceRequest,
    common::v1::{AnyValue, KeyValue, any_value},
    metrics::v1::{
        AggregationTemporality, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
        metric::Data, number_data_point,
    },
};
use std::sync::Arc;

/// 2027-01-15 08:00:00 UTC.
const NOW: i64 = 1_800_000_000_000_000_000;

/// One delta sum of `n` points, each of its own series.
fn small_points(n: i64) -> Vec<u8> {
    sums(n, AggregationTemporality::Delta)
}

/// One sum of `n` points of `temporality`, each of its own series.
fn sums(n: i64, temporality: AggregationTemporality) -> Vec<u8> {
    let at = u64::try_from(NOW).unwrap();
    let data_points = (0..n)
        .map(|i| NumberDataPoint {
            attributes: vec![KeyValue {
                key: "shard".into(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::IntValue(i)),
                }),
                ..Default::default()
            }],
            start_time_unix_nano: at - 1_000_000_000,
            time_unix_nano: at,
            value: Some(number_data_point::Value::AsDouble(1.0)),
            ..Default::default()
        })
        .collect();
    let metric = Metric {
        name: "sent".into(),
        data: Some(Data::Sum(Sum {
            data_points,
            aggregation_temporality: temporality as i32,
            is_monotonic: true,
        })),
        ..Default::default()
    };
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![metric],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

use crate::http::body::METRIC_MEMORY;

/// What `n` small points of one request pay, and the answer, under a
/// budget of `memory`.
fn paid(n: i64, memory: usize) -> (usize, Result<Response, Failure>) {
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    let body = small_points(n);
    let budget = Budget::new(memory);
    let mut held = budget.hold();
    held.take(body.len()).unwrap();
    let usage = Counter::default();
    let answer = metrics.otlp(
        &Sender::of(1, &Policy::default()),
        &body,
        Encoding::Protobuf,
        &mut held,
        &usage,
    );
    (held.paid(), answer)
}

/// A Collector's batch of 8,192 small points, 0.35 MB of protobuf, pays
/// about a KiB a point, the decoded request most of it, so seven fit the
/// metric budget at once. 100,000 of them, 4.4 MB, pay about 100 MiB: they
/// are `413` under the metric budget, which a sender answers by
/// splitting, and under a larger budget the metric queue, which holds
/// 50,000 points, refuses them as `413` too.
#[test]
fn seven_collector_batches_fit_the_metric_budget_and_100k_points_do_not() {
    let (batch, answer) = paid(8_192, METRIC_MEMORY);
    assert!(answer.is_ok(), "{answer:?}");
    assert!(batch * 7 <= METRIC_MEMORY, "{batch}");
    assert!(batch > 8_192 * 900, "{batch}: the decoded request is paid");
    let (all, answer) = paid(100_000, MEMORY);
    let Err((status, _)) = answer else {
        panic!("100k points fit the metric queue");
    };
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!((100_000 * 900..100_000 * 1_150).contains(&all), "{all}");
    let (_, answer) = paid(100_000, METRIC_MEMORY);
    let Err((status, _)) = answer else {
        panic!("100k points fit the metric budget");
    };
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

/// A push that finds the disk below the metric floor, after the body was
/// read, refuses as the floor before the body does: the next point of
/// each of the project's streams is a baseline.
#[test]
fn a_push_below_the_floor_makes_the_next_points_baselines() {
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    let usage = Counter::default();
    assert_eq!(metrics.otlp.streams().horizon(1), None);
    let refused = (&MetricQueueError::LowDisk, 3);
    let answer = metrics.refuse(&usage, 1, NOW, refused, Encoding::Protobuf);
    let answer = answer.expect("an answer, not a busy failure");
    assert_eq!(answer.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(answer.headers()[header::RETRY_AFTER], "60");
    let flush = usage.gate().take();
    let points: Vec<_> = (flush.refused.iter())
        .map(|r| (r.reason, r.quantity))
        .collect();
    assert_eq!(
        (points, flush.requests.len()),
        (vec![("davy_low_disk", 3)], 0)
    );
    assert!(
        metrics.otlp.streams().horizon(1).is_some(),
        "refused in the streams"
    );
    assert_eq!(metrics.refusals().drain(i64::MAX).len(), 1);
}

/// A batch larger than the whole queue is the request's fault, as a body
/// past its limit is: no refusal of the server's, so no mark.
#[test]
fn a_batch_larger_than_the_queue_is_not_marked_refused() {
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    let usage = Counter::default();
    let refused = (&MetricQueueError::TooLarge, 3);
    let answer = metrics.refuse(&usage, 1, NOW, refused, Encoding::Protobuf);
    let Err((status, _)) = answer else {
        panic!("a failure, not an answer");
    };
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(metrics.refusals().drain(i64::MAX).len(), 0);
}

/// One delta sum of one point under each of `n` names.
fn names(n: usize) -> Vec<u8> {
    let at = u64::try_from(NOW).unwrap();
    let metrics = (0..n)
        .map(|i| Metric {
            name: format!("m{i}"),
            data: Some(Data::Sum(Sum {
                data_points: vec![NumberDataPoint {
                    start_time_unix_nano: at - 1_000_000_000,
                    time_unix_nano: at,
                    value: Some(number_data_point::Value::AsDouble(1.0)),
                    ..Default::default()
                }],
                aggregation_temporality: AggregationTemporality::Delta as i32,
                is_monotonic: true,
            })),
            ..Default::default()
        })
        .collect();
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

/// The answer of `body` pushed for project 1, with what it refused.
async fn pushed(metrics: &Metrics, body: &[u8]) -> (ExportMetricsServiceResponse, Counter) {
    let usage = Counter::default();
    let mut held = Budget::new(MEMORY).hold();
    let answer = metrics.otlp(
        &Sender::of(1, &Policy::default()),
        body,
        Encoding::Protobuf,
        &mut held,
        &usage,
    );
    let bytes = axum::body::to_bytes(answer.unwrap().into_body(), usize::MAX)
        .await
        .unwrap();
    (ExportMetricsServiceResponse::decode(bytes).unwrap(), usage)
}

/// Series past the cap fold into the overflow series of their name: every
/// point is taken, and the answer has no `partial_success`, as folding is
/// no fault of the request.
#[tokio::test]
async fn series_past_the_cap_fold_and_are_not_rejected() {
    use crate::metrics::cap::Caps;
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    metrics.book().set_caps(Caps {
        projects: [(1, 10)].into(),
        ..Caps::default()
    });
    let (answer, usage) = pushed(&metrics, &small_points(25)).await;
    assert_eq!(answer.partial_success, None);
    assert_eq!(usage.gate().take().refused, []);
    let kept = metrics.kept();
    let folded = kept.iter().filter(|p| p.series.is_overflow()).count();
    assert_eq!((kept.len(), folded), (25, 15));
}

/// A new name past the 1,000 of a day is refused as `davy_series_cap`, in
/// the answer's `partial_success` and in the refusals.
#[tokio::test]
async fn a_new_name_past_the_name_cap_is_rejected_as_series_cap() {
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    let (answer, usage) = pushed(&metrics, &names(1_001)).await;
    let partial = answer.partial_success.expect("a partial success");
    assert_eq!(partial.rejected_data_points, 1);
    assert_eq!(
        partial.error_message,
        "1 data points rejected: 1 series cap; \
         a new metric past the 1,000 metrics (name, kind and unit) a project may start in a day"
    );
    let refused: Vec<_> = (usage.gate().take().refused.into_iter())
        .map(|r| (r.reason, r.category, r.quantity))
        .collect();
    assert_eq!(refused, [("davy_series_cap", "trace_metric", 1)]);
    assert_eq!(metrics.kept().len(), 1_000);
}

/// A request the queue refuses leaves the series book as it was: no
/// series, no counts, no warning; sent again once there is room, it is
/// capped as if first sent.
#[tokio::test]
async fn a_request_the_queue_refuses_leaves_the_book_as_it_was() {
    use crate::metrics::cap::Caps;
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    let book = metrics.book();
    book.set_caps(Caps {
        projects: [(1, 10)].into(),
        ..Caps::default()
    });
    assert_eq!(metrics.floor().read(0, 1 << 40), Some(true));
    let usage = Counter::default();
    let mut held = Budget::new(MEMORY).hold();
    let body = small_points(25);
    let answer = metrics.otlp(
        &Sender::of(1, &Policy::default()),
        &body,
        Encoding::Protobuf,
        &mut held,
        &usage,
    );
    assert_eq!(answer.unwrap().status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(book.kept(1), (0, 0));
    assert_eq!(book.take_days(), []);
    assert_eq!(book.warnings(), []);

    assert_eq!(metrics.floor().read(1 << 40, 1 << 40), Some(false));
    let (answer, _) = pushed(&metrics, &body).await;
    assert_eq!(answer.partial_success, None);
    assert_eq!(book.kept(1), (10, 1));
    assert_eq!(book.take_days()[0].2.overflow, 15);
}

/// A request of baselines only has no point to push: it is answered
/// without the queue, so a disk below the floor does not refuse it.
#[tokio::test]
async fn a_request_of_baselines_only_is_not_pushed() {
    let metrics = Metrics::with([[1; 32], [2; 32], [3; 32]], Arc::new(|| NOW));
    assert_eq!(metrics.floor().read(0, 1 << 40), Some(true));
    let (answer, usage) = pushed(&metrics, &sums(3, AggregationTemporality::Cumulative)).await;
    assert_eq!(answer.partial_success, None);
    assert_eq!(usage.gate().take().refused, []);
    assert_eq!(metrics.kept(), []);
    assert!(
        metrics.otlp.streams().horizon(1).is_some(),
        "baselines kept"
    );
    assert_eq!(metrics.refusals().drain(i64::MAX).len(), 0);
}
