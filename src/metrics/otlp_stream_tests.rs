//! A stream's identity as a set of attributes, the price of a draft, a
//! monotonic sum below zero, and the JSON a protobuf body would read the
//! same as.

use super::tests::{
    AT, CUMULATIVE, DELTA, Fixture, NOW, P, START, metric, number, one, request, sum, text,
};
use super::*;
use crate::metrics::cumulative::Streams;
use opentelemetry_proto::tonic::{
    common::v1::InstrumentationScope, metrics::v1::ResourceMetrics, resource::v1::Resource,
};
use std::convert::Infallible;

const MINUTE: u64 = 60_000_000_000;

/// One cumulative total of `http.requests`, its attributes at the point,
/// the resource and the scope in one order or the other.
fn export(flipped: bool, total: f64, at: u64) -> ExportMetricsServiceRequest {
    let order = |mut attrs: Vec<KeyValue>| {
        if flipped {
            attrs.reverse();
        }
        attrs
    };
    let point = NumberDataPoint {
        attributes: order(vec![text("method", "GET"), text("route", "/cart")]),
        start_time_unix_nano: START - 10 * MINUTE,
        time_unix_nano: at,
        ..number(total)
    };
    let mut request = request(
        order(vec![
            text("service.name", "shop"),
            text("service.instance.id", "a"),
        ]),
        vec![metric("http.requests", sum(CUMULATIVE, true, vec![point]))],
    );
    request.resource_metrics[0].scope_metrics[0].scope = Some(InstrumentationScope {
        name: "app".into(),
        attributes: order(vec![text("x", "1"), text("y", "2")]),
        ..Default::default()
    });
    request
}

/// What a request's points come to through the stream state.
fn take(streams: &mut Streams, read: Read) -> Vec<Value> {
    let mut taken = Vec::new();
    let Ok(_) = streams.take(P, read.drafts, NOW, |points| {
        taken = points.points.into_iter().map(|p| p.value).collect();
        Ok::<_, Infallible>(())
    });
    taken
}

#[test]
fn attributes_in_another_order_are_the_same_stream() {
    let f = Fixture::new();
    let mut streams = Streams::default();
    let mut counted = Vec::new();
    let mut ids = Vec::new();
    for (i, total) in [1000.0, 1010.0, 1020.0, 1030.0].into_iter().enumerate() {
        let at = AT - (3 - i as u64) * MINUTE;
        let read = f.read(export(i % 2 == 1, total, at));
        ids.push(read.drafts[0].cumulative.expect("cumulative").id);
        counted.extend(take(&mut streams, read));
    }
    assert!(ids.windows(2).all(|w| w[0] == w[1]), "one stream: {ids:?}");
    assert_eq!(streams.len(P), 1);
    // The first total is a baseline, then each increment once.
    assert_eq!(counted, vec![Value::Count(10.0); 3]);
}

#[test]
fn a_repeated_key_keeps_its_first_value_in_the_stream_as_in_the_series() {
    let f = Fixture::new();
    let point = |attrs| NumberDataPoint {
        attributes: attrs,
        ..number(1.0)
    };
    let read = f.read(one(metric(
        "a.c",
        sum(
            CUMULATIVE,
            true,
            vec![
                point(vec![text("route", "/a"), text("route", "/b")]),
                point(vec![text("route", "/a")]),
                point(vec![text("route", "/b"), text("route", "/a")]),
            ],
        ),
    )));
    let [a, b, c] = read.drafts.as_slice() else {
        panic!("three drafts: {read:?}");
    };
    assert_eq!(a.point.series, b.point.series);
    assert_eq!(a.cumulative, b.cumulative);
    assert_ne!(a.point.series, c.point.series);
    assert_ne!(a.cumulative, c.cumulative);
}

#[test]
fn a_draft_is_paid_once_at_its_size() {
    assert!(size_of::<Draft>() <= 240, "{}", size_of::<Draft>());
    let f = Fixture::new();
    let points = (0..1_000)
        .map(|i| NumberDataPoint {
            attributes: vec![text("shard", &i.to_string())],
            ..number(1.0)
        })
        .collect();
    let mut paid = Vec::new();
    let read = f
        .reader()
        .read(one(metric("a.c", sum(DELTA, true, points))), &mut |n| {
            paid.push(n);
            Ok::<_, Infallible>(())
        })
        .unwrap_or_else(|e| match e {});
    assert_eq!(read.drafts.len(), 1_000);
    assert_eq!(read.drafts.capacity(), 1_000, "the list never grew");
    assert_eq!(paid[0], 1_000 * size_of::<Draft>());
    let heap: Vec<usize> = read.drafts.iter().map(weight).collect();
    assert_eq!(paid[1..], heap[..]);
    // A draft's heap is its key's text, tens of bytes, not its size again.
    assert!(heap.iter().all(|&n| n < 160), "{:?}", heap.iter().max());
}

#[test]
fn a_monotonic_sum_below_zero_is_invalid() {
    let f = Fixture::new();
    for (temporality, monotonic, taken) in [
        (DELTA, true, false),
        (CUMULATIVE, true, false),
        (DELTA, false, true),
        (CUMULATIVE, false, true),
    ] {
        let read = f.both(&one(metric(
            "a.c",
            sum(temporality, monotonic, vec![number(-1.0)]),
        )));
        assert_eq!(
            read.drafts.len(),
            usize::from(taken),
            "{temporality} {monotonic}"
        );
        if !taken {
            assert_eq!(read.invalid, 1);
            assert_eq!(
                read.reason.as_deref(),
                Some("a monotonic sum's value -1 is below zero")
            );
        }
    }
    // Zero is no decrease.
    let read = f.read(one(metric("a.c", sum(DELTA, true, vec![number(0.0)]))));
    assert_eq!((read.drafts.len(), read.invalid), (1, 0));
}

#[test]
fn a_lower_total_of_a_monotonic_stream_is_still_a_reset() {
    let f = Fixture::new();
    let mut streams = Streams::default();
    let mut counted = Vec::new();
    for (i, total) in [100.0, 130.0, 50.0].into_iter().enumerate() {
        let at = AT - (2 - i as u64) * MINUTE;
        counted.extend(take(&mut streams, f.read(export(false, total, at))));
    }
    assert_eq!(counted, [Value::Count(30.0), Value::Count(50.0)]);
}

/// A JSON request of one metric, `a.c`, with `members` after its name.
fn json(members: &str) -> Decoded {
    let body = format!(
        r#"{{"resourceMetrics":[{{"scopeMetrics":[{{"metrics":[{{"name":"a.c",{members}}},
        {{"name":"b.c","gauge":{{"dataPoints":[{{"timeUnixNano":"{AT}","asDouble":1}}]}}}}]}}]}}]}}"#
    );
    decode(body.as_bytes(), Encoding::Json).expect("json")
}

/// A point of a JSON sum at [`AT`], with `more` members.
fn json_point(more: &str) -> String {
    format!(r#"{{"timeUnixNano":"{AT}","startTimeUnixNano":"{START}",{more}}}"#)
}

fn json_sum(points: &str) -> String {
    format!(r#""sum":{{"aggregationTemporality":1,"isMonotonic":true,"dataPoints":{points}}}"#)
}

#[test]
fn json_doubles_may_be_strings_and_one_that_is_not_finite_is_refused_alone() {
    let f = Fixture::new();
    let read = f.read(json(&json_sum(&format!(
        "[{},{}]",
        json_point(r#""asDouble":"1.5""#),
        json_point(r#""asDouble":2.5"#)
    ))));
    let values: Vec<_> = read.drafts.iter().map(|d| d.point.value.clone()).collect();
    assert_eq!(
        values,
        [Value::Count(1.5), Value::Count(2.5), Value::Gauge(1.0)]
    );
    for (text, v) in [
        ("NaN", f64::NAN),
        ("Infinity", f64::INFINITY),
        ("-Infinity", f64::NEG_INFINITY),
    ] {
        let points = format!(
            "[{},{}]",
            json_point(&format!(r#""asDouble":"{text}""#)),
            json_point(r#""asDouble":"3""#)
        );
        let read = f.read(json(&json_sum(&points)));
        let proto = f.read(one(metric("a.c", sum(DELTA, true, vec![number(v)]))));
        assert_eq!((read.invalid, read.drafts.len()), (1, 2), "{text}");
        assert_eq!(read.reason, proto.reason, "{text}: the words of protobuf");
        assert_eq!(read.drafts[0].point.value, Value::Count(3.0));
    }
    // A histogram's doubles too.
    let histogram = format!(
        r#""histogram":{{"aggregationTemporality":1,"dataPoints":[{}]}}"#,
        json_point(r#""count":"2","sum":"4.5","bucketCounts":["1","1"],"explicitBounds":["2"]"#)
    );
    let read = f.read(json(&histogram));
    assert_eq!(read.invalid, 0, "{:?}", read.reason);
    let Value::Buckets(b) = &read.drafts[0].point.value else {
        panic!("buckets: {read:?}");
    };
    assert_eq!((b.sum(), b.bounds().bounds()), (Some(4.5), &[2.0][..]));
}

#[test]
fn a_json_exemplar_that_does_not_read_drops_only_itself() {
    let f = Fixture::new();
    let exemplars = format!(
        r#""asDouble":1,"exemplars":[
        {{"timeUnixNano":"{AT}","traceId":"AQIDBAUGBwgJCgsMDQ4PEA==","asDouble":9}},
        {{"timeUnixNano":"{}","traceId":"0102030405060708090a0b0c0d0e0f10","asDouble":"2"}}]"#,
        AT - 1
    );
    let read = f.read(json(&json_sum(&format!("[{}]", json_point(&exemplars)))));
    assert_eq!(
        (read.invalid, read.drafts.len()),
        (0, 2),
        "{:?}",
        read.reason
    );
    let e = read.drafts[0]
        .point
        .exemplar
        .as_ref()
        .expect("the good one");
    assert_eq!((e.trace_id()[15], e.value()), (0x10, 2.0));
}

#[test]
fn json_data_points_of_null_are_none() {
    let f = Fixture::new();
    let read = f.read(json(&json_sum("null")));
    assert_eq!(
        (read.invalid, read.drafts.len()),
        (0, 1),
        "{:?}",
        read.reason
    );
    let read = f.read(json(r#""gauge":{"dataPoints":null}"#));
    assert_eq!((read.invalid, read.drafts.len()), (0, 1));
}

#[test]
fn a_json_exponential_histogram_with_a_named_temporality_is_unsupported() {
    let f = Fixture::new();
    let points = format!(
        "[{},{}]",
        json_point(r#""count":"1""#),
        json_point("\"count\":2")
    );
    for temporality in [r#""AGGREGATION_TEMPORALITY_DELTA""#, "2"] {
        let read = f.read(json(&format!(
            r#""exponentialHistogram":{{"aggregationTemporality":{temporality},"dataPoints":{points}}}"#
        )));
        assert_eq!((read.unsupported, read.invalid), (2, 0), "{temporality}");
    }
}

#[test]
fn a_json_metric_that_repeats_a_member_refuses_only_its_points() {
    let f = Fixture::new();
    let points = format!(
        "[{},{}]",
        json_point("\"asInt\":\"1\""),
        json_point("\"asInt\":\"2\"")
    );
    let twice = format!(
        "{},{}",
        json_sum(&points),
        json_sum(&format!("[{}]", json_point("\"asInt\":\"3\"")))
    );
    let decoded = json(&twice);
    assert_eq!(decoded.invalid, 3, "the points of both");
    assert_eq!(
        decoded.reason.as_deref(),
        Some(r#"metric "a.c" repeats its member "sum""#)
    );
    let read = f.read(decoded);
    let [draft] = read.drafts.as_slice() else {
        panic!("the other metric: {read:?}");
    };
    assert_eq!(draft.point.series.name(), "b.c");
    // A member of the metric itself that does not read refuses it too.
    let bad = json(&format!(r#""unit":7,{}"#, json_sum(&points)));
    assert_eq!(bad.invalid, 2);
    assert!(
        bad.reason
            .expect("a reason")
            .starts_with("a metric does not read")
    );
}

#[test]
fn a_resource_or_scope_in_another_order_is_the_same_stream_in_protobuf() {
    let f = Fixture::new();
    let a = f.read(export(false, 1.0, AT));
    let mut flipped = export(false, 1.0, AT);
    let ResourceMetrics {
        resource: Some(Resource { attributes, .. }),
        ..
    } = &mut flipped.resource_metrics[0]
    else {
        panic!("a resource");
    };
    attributes.reverse();
    let b = f.read(flipped.clone());
    let scope = flipped.resource_metrics[0].scope_metrics[0]
        .scope
        .as_mut()
        .expect("scope");
    scope.attributes.reverse();
    let c = f.read(flipped);
    let id = |r: &Read| r.drafts[0].cumulative.expect("cumulative").id;
    assert_eq!((id(&a), id(&a)), (id(&b), id(&c)));
    assert_eq!(a.drafts[0].point.stream, c.drafts[0].point.stream);
    // Another value is another stream.
    let mut other = export(false, 1.0, AT);
    other.resource_metrics[0].scope_metrics[0]
        .scope
        .as_mut()
        .expect("scope")
        .attributes[0] = text("x", "9");
    assert_ne!(id(&f.read(other)), id(&a));
}
