//! The payloads below are written from the SDK developer documentation of
//! `trace_metric` ("Wire protocol" under "Metrics" in docs/design.md), in
//! the shape the JavaScript and the Python SDKs send. None was captured
//! from an SDK.

use super::*;
use crate::envelope::{Envelope, ItemKind};
use std::borrow::Cow;

const TRACE: &str = "5b8efff798038103d269b633813fc60c";
const SPAN: &str = "eee19b7ec3c1b174";

/// A JavaScript browser SDK's flush: a counter and a distribution of one
/// page, timestamps as float seconds, integers typed `integer`.
const JAVASCRIPT: &str = r#"{"items":[
{"timestamp":1735120800.123,"trace_id":"5b8efff798038103d269b633813fc60c","span_id":"eee19b7ec3c1b174","name":"checkout.click","type":"counter","value":1,"attributes":{
"sentry.release":{"value":"shop@1.4.0","type":"string"},
"sentry.environment":{"value":"production","type":"string"},
"sentry.sdk.name":{"value":"sentry.javascript.browser","type":"string"},
"sentry.sdk.version":{"value":"10.20.0","type":"string"},
"sentry.timestamp.sequence":{"value":0,"type":"integer"},
"user.id":{"value":"42","type":"string"},
"route":{"value":"/checkout","type":"string"}}},
{"timestamp":1735120801.5,"trace_id":"5b8efff798038103d269b633813fc60c","name":"checkout.duration","type":"distribution","value":312.5,"unit":"millisecond","attributes":{
"sentry.release":{"value":"shop@1.4.0","type":"string"},
"step":{"value":2,"type":"integer"}}}]}"#;

/// A Python SDK's flush: a gauge, its timestamp as float seconds.
const PYTHON: &str = r#"{"items":[
{"timestamp":1735120800.5,"trace_id":"5b8efff798038103d269b633813fc60c","span_id":"eee19b7ec3c1b174","name":"queue.depth","type":"gauge","value":17.0,"unit":"none","attributes":{
"sentry.environment":{"value":"production","type":"string"},
"sentry.sdk.name":{"value":"sentry.python","type":"string"},
"queue":{"value":"emails","type":"string"},
"retries":{"value":3,"type":"integer"},
"ratio":{"value":0.25,"type":"double"},
"warm":{"value":true,"type":"boolean"}}}]}"#;

fn item<'a>(payload: &'a str, count: Option<u64>, content_type: Option<&'static str>) -> Item<'a> {
    Item {
        kind: ItemKind::TraceMetric,
        content_type: content_type.map(Cow::Borrowed),
        item_count: count,
        payload: payload.as_bytes(),
    }
}

fn good(payload: &str, count: u64) -> Result<Parsed, Invalid> {
    parse(&item(payload, Some(count), Some(CONTENT_TYPE)), 7)
}

fn attrs(p: &Point) -> Vec<(&str, &AttrValue)> {
    let a = p.series.attrs().as_slice();
    a.iter().map(|(k, v)| (k.as_str(), v)).collect()
}

fn str(s: &str) -> AttrValue {
    AttrValue::Str(s.to_owned())
}

#[test]
fn a_javascript_flush_is_read_into_points() {
    let parsed = good(JAVASCRIPT, 2).expect("taken");
    assert_eq!(parsed.invalid, 0);
    let [click, duration] = parsed.points.as_slice() else {
        panic!("two points, got {:?}", parsed.points);
    };
    assert_eq!(click.project_id, 7);
    assert_eq!(click.series.name(), "checkout.click");
    assert_eq!(click.series.kind(), Kind::Counter);
    assert_eq!(click.series.unit(), "");
    assert_eq!(click.at, 1_735_120_800_123_000_000);
    assert_eq!(click.value, Value::Count(1.0));
    assert_eq!(
        attrs(click),
        vec![
            ("environment", &str("production")),
            ("release", &str("shop@1.4.0")),
            ("route", &str("/checkout")),
        ]
    );
    let exemplar = click.exemplar.as_ref().expect("exemplar");
    assert_eq!(Some(exemplar.trace_id()), crate::traces::trace_id(TRACE));
    assert_eq!(exemplar.span_id(), crate::traces::span_id(SPAN));
    assert_eq!(exemplar.value(), 1.0);
    assert_eq!((click.stream, click.span), (None, None));

    assert_eq!(duration.series.name(), "checkout.duration");
    assert_eq!(duration.series.kind(), Kind::Histogram);
    assert_eq!(duration.series.unit(), "millisecond");
    assert_eq!(duration.at, 1_735_120_801_500_000_000);
    assert_eq!(duration.value, Value::Measure(312.5));
    assert_eq!(
        attrs(duration),
        vec![
            ("release", &str("shop@1.4.0")),
            ("step", &AttrValue::Int(2))
        ]
    );
    let exemplar = duration.exemplar.as_ref().expect("exemplar");
    assert_eq!(exemplar.span_id(), None, "no span id was sent");
}

#[test]
fn a_python_flush_is_read_into_points() {
    let parsed = good(PYTHON, 1).expect("taken");
    assert_eq!(parsed.invalid, 0);
    let [depth] = parsed.points.as_slice() else {
        panic!("one point, got {:?}", parsed.points);
    };
    assert_eq!(depth.series.name(), "queue.depth");
    assert_eq!(depth.series.kind(), Kind::Gauge);
    assert_eq!(depth.series.unit(), "none");
    assert_eq!(depth.at, 1_735_120_800_500_000_000);
    assert_eq!(depth.value, Value::Gauge(17.0));
    assert_eq!(
        attrs(depth),
        vec![
            ("environment", &str("production")),
            ("queue", &str("emails")),
            ("ratio", &AttrValue::Double(0.25)),
            ("retries", &AttrValue::Int(3)),
            ("warm", &AttrValue::Bool(true)),
        ]
    );
}

/// Not an SDK's shape: the protocol allows `version` and `ingest_settings`
/// beside `items`, and an RFC 3339 timestamp, which no fixture above sends.
#[test]
fn what_the_protocol_allows_beside_the_items_is_ignored() {
    let payload = format!(
        r#"{{"version":2,"ingest_settings":{{"infer_ip":"auto"}},"items":[{{"timestamp":"2024-12-25T10:00:00.5Z","trace_id":"{TRACE}","name":"jobs","type":"counter","value":1}}]}}"#
    );
    let parsed = good(&payload, 1).expect("taken");
    assert_eq!(parsed.points[0].at, 1_735_120_800_500_000_000, "RFC 3339");
}

#[test]
fn both_timestamp_forms_give_the_same_time() {
    let metric = |ts: &str| {
        format!(
            r#"{{"items":[{{"timestamp":{ts},"trace_id":"{TRACE}","name":"jobs","type":"counter","value":2}}]}}"#
        )
    };
    for ts in [
        "1735120800.25",
        r#""2024-12-25T10:00:00.25Z""#,
        r#""2024-12-25T11:00:00.25+01:00""#,
    ] {
        let parsed = good(&metric(ts), 1).expect("taken");
        assert_eq!(parsed.points[0].at, 1_735_120_800_250_000_000, "{ts}");
    }
}

#[test]
fn a_wrong_count_refuses_the_item() {
    for count in [None, Some(1), Some(3)] {
        let err = parse(&item(JAVASCRIPT, count, Some(CONTENT_TYPE)), 7).expect_err("refused");
        let want = match count {
            None => "item_count is no, the item holds 2",
            Some(1) => "item_count is 1, the item holds 2",
            _ => "item_count is 3, the item holds 2",
        };
        assert_eq!(err.0, want);
    }
}

#[test]
fn a_wrong_content_type_refuses_the_item() {
    for content_type in [
        None,
        Some("application/json"),
        Some("application/vnd.sentry.items.log+json"),
    ] {
        let err = parse(&item(JAVASCRIPT, Some(2), content_type), 7).expect_err("refused");
        assert!(err.0.starts_with("content type"), "{err}");
    }
    let spelled = Some("Application/Vnd.Sentry.Items.Trace-Metric+JSON; charset=utf-8");
    let parsed = parse(&item(JAVASCRIPT, Some(2), spelled), 7).expect("the same type");
    assert_eq!(parsed.points.len(), 2);
}

#[test]
fn a_payload_without_items_refuses_the_item() {
    for payload in ["[]", r#"{"items":{}}"#, "{}", "not json"] {
        assert!(good(payload, 0).is_err(), "{payload}");
    }
    assert_eq!(good(r#"{"items":[]}"#, 0), Ok(Parsed::default()));
}

#[test]
fn one_bad_metric_drops_alone() {
    let ok = format!(
        r#"{{"timestamp":1735120800,"trace_id":"{TRACE}","name":"jobs","type":"counter","value":1}}"#
    );
    let bad = [
        "7".to_owned(),
        ok.replace(r#""timestamp":1735120800,"#, ""),
        ok.replace(r#""timestamp":1735120800"#, r#""timestamp":"yesterday""#),
        ok.replace(TRACE, "xyz"),
        ok.replace(r#","trace_id":"5b8efff798038103d269b633813fc60c""#, ""),
        ok.replace("counter", "set"),
        ok.replace(r#""value":1"#, r#""value":"1""#),
        ok.replace(r#""name":"jobs""#, r#""name":"9 jobs""#),
        ok.replace(r#""value":1"#, r#""value":1,"unit":7"#),
    ];
    let items = std::iter::once(ok.clone())
        .chain(bad.iter().cloned())
        .chain([ok.replace(r#""value":1"#, r#""value":1,"span_id":"nope""#)])
        .collect::<Vec<_>>();
    let payload = format!(r#"{{"items":[{}]}}"#, items.join(","));
    let parsed = good(&payload, items.len() as u64).expect("taken");
    assert_eq!(parsed.invalid, 9);
    assert_eq!(parsed.points.len(), 2, "a bad span id is no span id");
    let exemplar = parsed.points[1].exemplar.as_ref().expect("exemplar");
    assert_eq!(exemplar.span_id(), None);
}

#[test]
fn a_trace_id_of_zeros_is_taken_without_an_exemplar() {
    let zeros = "0".repeat(32);
    let payload = format!(
        r#"{{"items":[{{"timestamp":1735120800,"trace_id":"{zeros}","span_id":"{SPAN}","name":"jobs","type":"counter","value":1}}]}}"#
    );
    let parsed = good(&payload, 1).expect("taken");
    assert_eq!(parsed.invalid, 0);
    assert_eq!(parsed.points.len(), 1);
    assert_eq!(parsed.points[0].exemplar, None);
    for id in ["0".repeat(31), "0".repeat(33), "g".repeat(32)] {
        let parsed = good(&payload.replace(&zeros, &id), 1).expect("taken");
        assert_eq!((parsed.points.len(), parsed.invalid), (0, 1), "{id}");
    }
}

#[test]
fn attributes_are_read_by_their_declared_type() {
    let payload = format!(
        r#"{{"items":[{{"timestamp":1735120800,"trace_id":"{TRACE}","name":"jobs","type":"counter","value":1,"attributes":{{
"a":{{"value":"3","type":"integer"}},
"b":{{"value":3.0,"type":"integer"}},
"c":{{"value":3,"type":"double"}},
"d":{{"value":null,"type":"string"}},
"e":{{"value":[1,2],"type":"string"}},
"f":"bare",
"g":{{"value":"x","type":"integer"}},
"h":{{"type":"string"}},
"i":{{"value":"3.5","type":"double"}},
"j":{{"value":" 4 ","type":"double"}},
"k":{{"value":"x","type":"double"}},
"l":{{"value":"1e999","type":"double"}}}}}}]}}"#
    );
    let parsed = good(&payload, 1).expect("taken");
    assert_eq!(
        attrs(&parsed.points[0]),
        vec![
            ("a", &AttrValue::Int(3)),
            ("b", &AttrValue::Int(3)),
            ("c", &AttrValue::Double(3.0)),
            ("e", &str("[1,2]")),
            ("f", &str("bare")),
            ("g", &str("x")),
            ("i", &AttrValue::Double(3.5)),
            ("j", &AttrValue::Double(4.0)),
            ("k", &str("x")),
            ("l", &str("1e999")),
        ]
    );
}

#[test]
fn an_envelope_reads_the_item_type_and_count() {
    let body = format!(
        "{{}}\n{{\"type\":\"trace_metric\",\"item_count\":2,\"content_type\":\"{CONTENT_TYPE}\"}}\n{}\n{{\"type\":\"trace_metric\",\"item_count\":\"2\"}}\n{{}}\n",
        JAVASCRIPT.replace('\n', "")
    );
    let envelope = Envelope::parse(body.as_bytes()).expect("envelope");
    let [first, second] = envelope.items.as_slice() else {
        panic!("two items");
    };
    assert_eq!(first.kind, ItemKind::TraceMetric);
    assert_eq!(first.item_count, Some(2));
    assert_eq!(parse(first, 7).expect("taken").points.len(), 2);
    assert_eq!(second.item_count, None, "a count in a string is no count");
    assert_eq!(
        crate::envelope::disposition(&ItemKind::TraceMetric),
        crate::envelope::Disposition::StoreMetrics
    );
}

#[test]
fn a_huge_value_is_not_copied_whole() {
    let mut map = Map::new();
    map.insert("note".to_owned(), Json::String("b".repeat(1 << 20)));
    map.insert(
        "list".to_owned(),
        Json::Array(vec![Json::String("c".repeat(1 << 20))]),
    );
    for (key, value) in attributes(map) {
        let AttrValue::Str(text) = value else {
            panic!("{key} is a string");
        };
        assert!(
            text.len() <= super::super::identity::WINDOW + 4,
            "{key} keeps {} bytes",
            text.len()
        );
        assert!(text.len() > super::super::identity::WINDOW, "{key}");
    }
}

/// An array is written only up to the head, cut on a character boundary,
/// and a small one whole.
#[test]
fn an_array_is_written_only_up_to_the_head() {
    let small = serde_json::json!(["a", 1, {"b": true}]);
    assert_eq!(json_head(&small), small.to_string());
    // Each `é` is two bytes after the opening `["x`, so the head of an
    // even HEAD bytes ends inside one.
    let huge = Json::Array(vec![Json::String(format!("x{}", "é".repeat(1 << 19)))]);
    let text = json_head(&huge);
    assert_eq!(text.len(), HEAD - 1);
    assert!(text.starts_with("[\"xé"));
}
