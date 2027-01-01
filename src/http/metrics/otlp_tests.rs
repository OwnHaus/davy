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
            aggregation_temporality: AggregationTemporality::Delta as i32,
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
    let answer = metrics.otlp(1, &body, Encoding::Protobuf, &mut held, &usage);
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
