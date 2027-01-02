use super::*;
use crate::metrics::{Attrs, keys::KeyMap};
use opentelemetry_proto::tonic::{
    common::v1::{AnyValue, InstrumentationScope, any_value},
    metrics::v1::{
        Exemplar as OtlpExemplar, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge,
        Histogram, Metric, ResourceMetrics, Sum, Summary, SummaryDataPoint,
    },
    resource::v1::Resource,
};
use std::convert::Infallible;

/// 2027-01-15 08:00:00 UTC.
pub(super) const NOW: i64 = 1_800_000_000_000_000_000;
pub(super) const AT: u64 = NOW as u64;
pub(super) const START: u64 = AT - 30_000_000_000;
pub(super) const P: i64 = 7;
pub(super) const DELTA: i32 = AggregationTemporality::Delta as i32;
pub(super) const CUMULATIVE: i32 = AggregationTemporality::Cumulative as i32;

pub(super) struct Fixture {
    bounds: HashKey,
    streams: HashKey,
    keys: KeyMap,
}

impl Fixture {
    pub(super) fn new() -> Self {
        Self {
            bounds: HashKey::new([1; 32]),
            streams: HashKey::new([2; 32]),
            keys: KeyMap::new(HashKey::new([3; 32])),
        }
    }

    pub(super) fn reader(&self) -> Reader<'_> {
        Reader {
            project: P,
            bounds: &self.bounds,
            streams: &self.streams,
            keys: &self.keys,
            now: NOW,
            policy: None,
        }
    }

    pub(super) fn read(&self, request: impl Into<Decoded>) -> Read {
        let mut paid = 0;
        let read = self
            .reader()
            .read(request, &mut |n| {
                paid += n;
                Ok::<_, Infallible>(())
            })
            .unwrap_or_else(|e| match e {});
        // The list once, for a draft of every point, then each draft's
        // heap: the list never grows past what was paid.
        let heap: usize = read.drafts.iter().map(weight).sum();
        let slots = read.drafts.capacity() * size_of::<Draft>();
        assert!(paid >= slots + heap, "every draft is paid: {paid}");
        read
    }

    /// `request` sent in both encodings, read the same.
    pub(super) fn both(&self, request: &ExportMetricsServiceRequest) -> Read {
        let proto = decode(&request.encode_to_vec(), Encoding::Protobuf).expect("protobuf");
        let json = serde_json::to_vec(request).expect("json");
        let json = decode(&json, Encoding::Json).expect("json");
        assert_eq!(proto, json, "both encodings decode to one request");
        let read = self.read(proto);
        let again = self.read(json);
        assert_eq!(read.drafts, again.drafts);
        read
    }
}

pub(super) fn text(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
        ..Default::default()
    }
}

pub(super) fn request(
    resource: Vec<KeyValue>,
    metrics: Vec<Metric>,
) -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: resource,
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: "app".into(),
                    ..Default::default()
                }),
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

pub(super) fn one(metric: Metric) -> ExportMetricsServiceRequest {
    request(vec![text("service.name", "shop")], vec![metric])
}

pub(super) fn metric(name: &str, data: Data) -> Metric {
    Metric {
        name: name.into(),
        unit: "ms".into(),
        data: Some(data),
        ..Default::default()
    }
}

pub(super) fn number(v: f64) -> NumberDataPoint {
    NumberDataPoint {
        attributes: vec![text("route", "/cart")],
        start_time_unix_nano: START,
        time_unix_nano: AT,
        value: Some(number_data_point::Value::AsDouble(v)),
        ..Default::default()
    }
}

pub(super) fn sum(temporality: i32, monotonic: bool, points: Vec<NumberDataPoint>) -> Data {
    Data::Sum(Sum {
        data_points: points,
        aggregation_temporality: temporality,
        is_monotonic: monotonic,
    })
}

pub(super) fn histogram_point(bounds: Vec<f64>, counts: Vec<u64>) -> HistogramDataPoint {
    HistogramDataPoint {
        attributes: vec![text("route", "/cart")],
        start_time_unix_nano: START,
        time_unix_nano: AT,
        count: counts.iter().sum(),
        sum: Some(42.0),
        bucket_counts: counts,
        explicit_bounds: bounds,
        min: Some(1.0),
        max: Some(30.0),
        ..Default::default()
    }
}

pub(super) fn histogram(temporality: i32, points: Vec<HistogramDataPoint>) -> Data {
    Data::Histogram(Histogram {
        data_points: points,
        aggregation_temporality: temporality,
    })
}

fn kept(attrs: &Attrs) -> Vec<(&str, String)> {
    attrs
        .as_slice()
        .iter()
        .map(|(k, v)| (k.as_str(), format!("{v:?}")))
        .collect()
}

/// Each row of "What is taken": the kind, the value and whether it is
/// turned into increments.
#[test]
fn each_row_of_the_table_in_protobuf_and_json() {
    let f = Fixture::new();
    let rows: [(Data, Kind, Value, bool); 5] = [
        (
            sum(DELTA, true, vec![number(3.0)]),
            Kind::Counter,
            Value::Count(3.0),
            false,
        ),
        (
            sum(CUMULATIVE, true, vec![number(3.0)]),
            Kind::Counter,
            Value::Count(3.0),
            true,
        ),
        (
            sum(CUMULATIVE, false, vec![number(-2.0)]),
            Kind::Gauge,
            Value::Gauge(-2.0),
            false,
        ),
        (
            sum(DELTA, false, vec![number(-2.0)]),
            Kind::Counter,
            Value::Count(-2.0),
            false,
        ),
        (
            Data::Gauge(Gauge {
                data_points: vec![number(0.5)],
            }),
            Kind::Gauge,
            Value::Gauge(0.5),
            false,
        ),
    ];
    for (data, kind, value, cumulative) in rows {
        let read = f.both(&one(metric("app.requests", data)));
        let [draft] = read.drafts.as_slice() else {
            panic!("one draft: {read:?}");
        };
        let series = &draft.point.series;
        assert_eq!(
            (series.name(), series.kind(), series.unit()),
            ("app.requests", kind, "ms")
        );
        assert_eq!(draft.point.value, value);
        assert_eq!(draft.point.at, NOW);
        assert!(draft.point.stream.is_some());
        assert_eq!(draft.cumulative.is_some(), cumulative, "{kind:?}");
        if let Some(c) = draft.cumulative {
            assert_eq!(c.start, i64::try_from(START).unwrap());
        }
        assert_eq!(read.invalid + read.unsupported + read.out_of_window, 0);
    }
}

#[test]
fn histograms_keep_min_and_max_only_as_deltas() {
    let f = Fixture::new();
    for (temporality, cumulative) in [(DELTA, false), (CUMULATIVE, true)] {
        let point = histogram_point(vec![10.0, 20.0], vec![1, 2, 3]);
        let read = f.both(&one(metric(
            "app.latency",
            histogram(temporality, vec![point]),
        )));
        let [draft] = read.drafts.as_slice() else {
            panic!("one draft: {read:?}");
        };
        assert_eq!(draft.point.series.kind(), Kind::Histogram);
        let Value::Buckets(b) = &draft.point.value else {
            panic!("buckets");
        };
        assert_eq!(
            (b.counts(), b.count(), b.sum()),
            (&[1, 2, 3][..], 6, Some(42.0))
        );
        assert_eq!(b.bounds().bounds(), [10.0, 20.0]);
        let edges = if cumulative {
            (None, None)
        } else {
            (Some(1.0), Some(30.0))
        };
        assert_eq!((b.min(), b.max()), edges);
        assert_eq!(draft.cumulative.is_some(), cumulative);
    }
}

#[test]
fn exponential_histograms_and_summaries_are_unsupported() {
    let f = Fixture::new();
    let exp = Data::ExponentialHistogram(ExponentialHistogram {
        data_points: vec![ExponentialHistogramDataPoint::default(); 2],
        aggregation_temporality: DELTA,
    });
    let summary = Data::Summary(Summary {
        data_points: vec![SummaryDataPoint::default(); 3],
    });
    let read = f.both(&request(
        vec![],
        vec![metric("a.exp", exp), metric("a.summary", summary)],
    ));
    assert_eq!(read.drafts, []);
    assert_eq!(read.unsupported, 5);
    assert_eq!(
        read.reason.as_deref(),
        Some("an exponential histogram is not supported; send explicit-bucket histograms")
    );
}

#[test]
fn no_recorded_value_ends_a_gauge_and_skips_the_rest() {
    let f = Fixture::new();
    let stale = || NumberDataPoint {
        flags: NO_RECORDED_VALUE,
        value: None,
        ..number(0.0)
    };
    let mut hist = histogram_point(vec![], vec![]);
    hist.flags = NO_RECORDED_VALUE;
    hist.count = 0;
    let read = f.both(&request(
        vec![],
        vec![
            metric(
                "a.gauge",
                Data::Gauge(Gauge {
                    data_points: vec![stale()],
                }),
            ),
            metric("a.level", sum(CUMULATIVE, false, vec![stale()])),
            metric("a.count", sum(CUMULATIVE, true, vec![stale()])),
            metric("a.delta", sum(DELTA, true, vec![stale()])),
            metric("a.hist", histogram(CUMULATIVE, vec![hist])),
        ],
    ));
    let values: Vec<_> = read.drafts.iter().map(|d| &d.point.value).collect();
    assert_eq!(values, [&Value::Stale, &Value::Stale]);
    assert_eq!(read.skipped, 3);
    assert_eq!(read.invalid, 0, "skipped, not refused");
}

#[test]
fn more_than_128_bounds_are_refused_with_the_limit() {
    let f = Fixture::new();
    let bounds: Vec<f64> = (0..129).map(f64::from).collect();
    let mut counts = vec![0; 130];
    counts[0] = 1;
    let fits = histogram_point(bounds[..128].to_vec(), counts[..129].to_vec());
    let over = histogram_point(bounds, counts);
    let read = f.both(&one(metric("a.h", histogram(DELTA, vec![fits, over]))));
    assert_eq!(read.drafts.len(), 1);
    assert_eq!(read.invalid, 1);
    assert_eq!(
        read.reason.as_deref(),
        Some("129 histogram bounds, at most 128")
    );
}

#[test]
fn a_point_without_temporality_a_value_or_a_time_is_invalid() {
    let f = Fixture::new();
    let no_time = NumberDataPoint {
        time_unix_nano: 0,
        ..number(1.0)
    };
    let no_value = NumberDataPoint {
        value: None,
        ..number(1.0)
    };
    let infinite = number(f64::INFINITY);
    let read = f.read(request(
        vec![],
        vec![
            metric("a.s", sum(0, true, vec![number(1.0), number(2.0)])),
            metric("a.h", histogram(0, vec![histogram_point(vec![], vec![])])),
            metric(
                "a.g",
                Data::Gauge(Gauge {
                    data_points: vec![no_time, no_value, infinite],
                }),
            ),
        ],
    ));
    assert_eq!(read.drafts, []);
    assert_eq!(read.invalid, 6);
    assert_eq!(
        read.reason.as_deref(),
        Some("a sum or a histogram without its aggregation temporality")
    );
}

#[test]
fn a_point_out_of_the_window_is_refused() {
    let f = Fixture::new();
    let at = |t: i64| NumberDataPoint {
        time_unix_nano: t.unsigned_abs(),
        start_time_unix_nano: 0,
        ..number(1.0)
    };
    let points = vec![
        at(NOW - BEHIND - 1),
        at(NOW - BEHIND),
        at(NOW + AHEAD),
        at(NOW + AHEAD + 1),
    ];
    let read = f.read(one(metric(
        "a.g",
        Data::Gauge(Gauge {
            data_points: points,
        }),
    )));
    assert_eq!(read.drafts.len(), 2);
    assert_eq!(read.out_of_window, 2);
}

#[test]
fn a_bad_name_refuses_its_points_once() {
    let f = Fixture::new();
    let long = "a".repeat(1 << 16);
    let points = vec![number(1.0); 1_000];
    let read = f.read(request(
        vec![],
        vec![
            metric(&long, sum(DELTA, true, points)),
            metric("1st", sum(DELTA, true, vec![number(1.0)])),
        ],
    ));
    assert_eq!(read.drafts, []);
    assert_eq!(read.invalid, 1_001);
    assert_eq!(
        read.reason.as_deref(),
        Some("metric name is 65536 bytes, at most 255")
    );
}

#[test]
fn the_resource_gives_its_few_keys_and_the_point_wins() {
    let f = Fixture::new();
    let mut point = number(1.0);
    point.attributes.push(text("service.name", "cart"));
    let read = f.read(request(
        vec![
            text("service.name", "shop"),
            text("service.version", "1.2.0"),
            text("service.version", "9.9.9"),
            text("process.pid", "41"),
            text("host.name", "node-1"),
            text("k8s.pod.name", "shop-7d"),
        ],
        vec![metric("a.c", sum(DELTA, true, vec![point]))],
    ));
    let attrs = read.drafts[0].point.series.attrs();
    let kept = kept(attrs);
    assert!(
        kept.contains(&("service.name", "Str(\"cart\")".into())),
        "{kept:?}"
    );
    assert!(
        kept.contains(&("release", "Str(\"1.2.0\")".into())),
        "{kept:?}"
    );
    assert!(
        !kept
            .iter()
            .any(|(k, _)| *k == "host.name" || *k == "process.pid"),
        "{kept:?}"
    );
}

#[test]
fn the_key_map_holds_one_entry_for_points_that_share_attributes() {
    let f = Fixture::new();
    let points = vec![number(1.0), number(2.0), number(3.0)];
    let read = f.read(one(metric("a.c", sum(DELTA, true, points))));
    assert_eq!(read.drafts.len(), 3);
    assert_eq!(f.keys.held(P).1, 1);
    let series: Vec<_> = read.drafts.iter().map(|d| &d.point.series).collect();
    assert!(series.windows(2).all(|w| w[0] == w[1]));
}

#[test]
fn the_start_tells_streams_apart_in_one_series() {
    let f = Fixture::new();
    let later = NumberDataPoint {
        start_time_unix_nano: START + 1,
        ..number(1.0)
    };
    let read = f.read(one(metric(
        "a.c",
        sum(CUMULATIVE, true, vec![number(1.0), later]),
    )));
    let [a, b] = read.drafts.as_slice() else {
        panic!("two drafts");
    };
    assert_eq!(a.point.series, b.point.series);
    let (ca, cb) = (a.cumulative.expect("a"), b.cumulative.expect("b"));
    assert_ne!(ca.id, cb.id);
    assert_ne!(a.point.stream, b.point.stream);
    // Another scope is another stream of the same series.
    let mut other = one(metric("a.c", sum(CUMULATIVE, true, vec![number(1.0)])));
    other.resource_metrics[0].scope_metrics[0].scope = None;
    let read = f.read(other);
    assert_eq!(read.drafts[0].point.series, a.point.series);
    assert_ne!(read.drafts[0].cumulative.expect("c").id, ca.id);
}

#[test]
fn exemplars_are_the_latest_number_and_the_largest_histogram_value() {
    let f = Fixture::new();
    let ex = |at: u64, v: f64, trace: u8| OtlpExemplar {
        time_unix_nano: at,
        trace_id: vec![trace; 16],
        span_id: vec![1; 8],
        value: Some(exemplar::Value::AsDouble(v)),
        ..Default::default()
    };
    let bad = OtlpExemplar {
        trace_id: vec![9; 15],
        ..ex(AT + 5, 99.0, 9)
    };
    let mut n = number(1.0);
    n.exemplars = vec![ex(AT - 2, 5.0, 1), ex(AT - 1, 3.0, 2), bad.clone()];
    let mut h = histogram_point(vec![10.0], vec![1, 1]);
    h.exemplars = vec![ex(AT - 2, 5.0, 3), ex(AT - 1, 3.0, 4), bad];
    let read = f.both(&request(
        vec![],
        vec![
            metric("a.c", sum(DELTA, true, vec![n])),
            metric("a.h", histogram(DELTA, vec![h])),
        ],
    ));
    let traces: Vec<_> = read
        .drafts
        .iter()
        .map(|d| {
            d.point
                .exemplar
                .as_ref()
                .map(|e| (e.trace_id()[0], e.value()))
        })
        .collect();
    assert_eq!(traces, [Some((2, 3.0)), Some((3, 5.0))]);
}

#[test]
fn an_int_value_is_a_float() {
    let f = Fixture::new();
    let p = NumberDataPoint {
        value: Some(number_data_point::Value::AsInt(-12)),
        ..number(0.0)
    };
    let read = f.both(&one(metric(
        "a.g",
        Data::Gauge(Gauge {
            data_points: vec![p],
        }),
    )));
    assert_eq!(read.drafts[0].point.value, Value::Gauge(-12.0));
}

#[test]
fn a_refused_payment_stops_the_read() {
    let f = Fixture::new();
    let points = vec![number(1.0); 10];
    let mut paid = 0;
    let read = f
        .reader()
        .read(one(metric("a.c", sum(DELTA, true, points))), &mut |n| {
            paid += 1;
            if paid > 3 { Err(n) } else { Ok(()) }
        });
    assert!(matches!(read, Err(n) if n > 0));
    assert_eq!(paid, 4);
}

#[test]
fn a_body_that_does_not_decode_is_an_error() {
    assert!(decode(&[0xff, 0xff, 0xff], Encoding::Protobuf).is_err());
    assert!(decode(b"{\"resourceMetrics\":[", Encoding::Json).is_err());
    assert!(decode(&[b'{', 0xff, b'}'], Encoding::Json).is_err());
    // A JSON error quotes the text it could not read: it is cut.
    let long = format!("{{\"resourceMetrics\":\"{}\"}}", "é".repeat(4096));
    let error = decode(long.as_bytes(), Encoding::Json).expect_err("a string is no list");
    assert!(
        error.len() <= MAX_ERROR && error.len() > MAX_ERROR - 2,
        "{}",
        error.len()
    );
    let empty = decode(b"{}", Encoding::Json).expect("empty");
    assert_eq!(empty, Decoded::default());
}

#[test]
fn json_reads_hex_ids_and_string_numbers() {
    let f = Fixture::new();
    let body = format!(
        r#"{{"resourceMetrics":[{{"scopeMetrics":[{{"metrics":[{{"name":"a.c","sum":{{
        "aggregationTemporality":1,"isMonotonic":true,"dataPoints":[{{
        "timeUnixNano":"{AT}","asInt":"5","exemplars":[{{"timeUnixNano":"{AT}",
        "traceId":"0102030405060708090a0b0c0d0e0f10","spanId":"0102030405060708","asDouble":5}}]
        }}]}}}}]}}]}}]}}"#
    );
    let request = decode(body.as_bytes(), Encoding::Json).expect("json");
    let read = f.read(request);
    let [draft] = read.drafts.as_slice() else {
        panic!("one draft: {read:?}");
    };
    assert_eq!(draft.point.value, Value::Count(5.0));
    let e = draft.point.exemplar.as_ref().expect("exemplar");
    assert_eq!(e.trace_id()[15], 0x10);
    assert_eq!(e.span_id(), Some([1, 2, 3, 4, 5, 6, 7, 8]));
}
