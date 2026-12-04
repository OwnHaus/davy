//! The OTLP adapter on what the OpenTelemetry JS exporters sent, captured
//! by `e2e/capture-traces.mjs` in both encodings, and on synthetic
//! requests for each row of the OTLP column of the field mapping in
//! "Traces" of `docs/design.md`.

use super::{
    otlp::{Price, parse, price, sample_rate},
    *,
};
use crate::{logs::otlp::Encoding, test_support::fixture};
use opentelemetry_proto::tonic::{
    collector::trace::v1::ExportTraceServiceRequest,
    common::v1::{
        AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList, any_value::Value as V,
    },
    resource::v1::Resource,
    trace::v1::{
        ResourceSpans, ScopeSpans, Span as Wire, Status,
        span::{Event, Link},
    },
};
use prost::Message;
use std::sync::Arc;

const TRACE: [u8; 16] = [0x4b; 16];
const ROOT: [u8; 8] = [0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7];
const CHILD: [u8; 8] = [0xb7, 0xad, 0x6b, 0x71, 0x69, 0x20, 0x33, 0x31];
const START: u64 = 1_795_165_575_000_000_000;
const END: u64 = START + 50_000_000;

fn run(body: &[u8], encoding: Encoding) -> Batch {
    let mut out = Batch::new();
    priced(body, encoding, &mut out).unwrap();
    out
}

/// Prices `body` and parses it, as a request is.
fn priced(body: &[u8], encoding: Encoding, out: &mut Batch) -> Result<Price, String> {
    let price = price(body, encoding)?;
    parse(body, encoding, price, 7, out)?;
    Ok(price)
}

/// Both encodings of `request`, parsed, checked to give the same spans.
fn both(request: &ExportTraceServiceRequest) -> Batch {
    let proto = run(&request.encode_to_vec(), Encoding::Protobuf);
    let json = run(&serde_json::to_vec(request).unwrap(), Encoding::Json);
    assert_eq!(proto.spans, json.spans);
    assert_eq!(
        (proto.invalid, proto.too_large),
        (json.invalid, json.too_large)
    );
    proto
}

fn kv(key: &str, value: V) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
        ..KeyValue::default()
    }
}

fn text(v: &str) -> V {
    V::StringValue(v.into())
}

fn wire(span_id: [u8; 8], parent: Option<[u8; 8]>) -> Wire {
    Wire {
        trace_id: TRACE.to_vec(),
        span_id: span_id.to_vec(),
        parent_span_id: parent.map(|p| p.to_vec()).unwrap_or_default(),
        name: "GET /cart".into(),
        start_time_unix_nano: START,
        end_time_unix_nano: END,
        ..Wire::default()
    }
}

fn request(resource: Vec<KeyValue>, spans: Vec<Wire>) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: resource,
                ..Resource::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "checkout.http".into(),
                    ..InstrumentationScope::default()
                }),
                spans,
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
}

/// The one span of a request of `span` alone, in both encodings.
fn one(span: Wire) -> Span {
    let mut out = both(&request(Vec::new(), vec![span]));
    assert_eq!((out.spans.len(), out.invalid), (1, 0));
    out.spans.remove(0)
}

/// Every attribute of a span: its own, then those of its resource.
fn attrs(span: &Span) -> impl Iterator<Item = (&str, &AttrValue)> {
    let own = span.attributes.iter().map(|(k, v)| (k.as_str(), v));
    own.chain(span.resource_attributes())
}

fn attr<'a>(span: &'a Span, key: &str) -> Option<&'a AttrValue> {
    attrs(span).find(|(k, _)| *k == key).map(|(_, v)| v)
}

fn keys(span: &Span) -> Vec<&str> {
    attrs(span).map(|(k, _)| k).collect()
}

fn str_attr<'a>(span: &'a Span, key: &str) -> &'a str {
    match attr(span, key) {
        Some(AttrValue::Str(s)) => s,
        other => panic!("{key}: {other:?}"),
    }
}

#[test]
fn the_captured_spans_are_the_same_in_both_encodings() {
    for i in 1..=3 {
        let proto = run(
            &fixture(&format!("otlp-traces-proto/{i}.body")),
            Encoding::Protobuf,
        );
        let json = run(
            &fixture(&format!("otlp-traces-json/{i}.body")),
            Encoding::Json,
        );
        assert_eq!((proto.spans.len(), proto.invalid), (1, 0), "{i}");
        assert_eq!(proto.spans, json.spans, "{i}");
    }
}

#[test]
fn a_captured_root_is_a_segment_with_its_resource() {
    let out = run(&fixture("otlp-traces-proto/3.body"), Encoding::Protobuf);
    let root = &out.spans[0];
    assert_eq!(hex(&root.trace_id), "5b8efff798038103d269b633813fc60c");
    assert_eq!(hex(&root.span_id), "eee19b7ec3c1b174");
    assert_eq!(root.parent_span_id, None);
    assert_eq!(root.name, "POST /checkout");
    assert_eq!(
        (root.end, root.duration),
        (1_795_165_575_050_000_000, 50_000_000)
    );
    assert_eq!(
        (root.op.as_deref(), root.service.as_deref()),
        (None, Some("checkout"))
    );
    assert_eq!(
        (root.kind, root.status),
        (SpanKind::Server, SpanStatus::Error)
    );
    assert!(root.segment);
    assert_eq!((root.source, root.project_id), (SpanSource::Otlp, 7));
    assert_eq!(
        root.attributes,
        vec![
            ("sentry.release".into(), "2.4.0".into()),
            ("sentry.environment".into(), "test".into()),
            ("http.request.method".into(), "POST".into()),
            ("http.response.status_code".into(), AttrValue::Int(502)),
            ("otel.scope.name".into(), "checkout.http".into()),
        ]
    );
    let resource: Vec<_> = root.resource_attributes().collect();
    assert_eq!(resource, [("resource.host.name", &"web-1".into())]);
}

#[test]
fn a_captured_child_keeps_its_events_links_and_status() {
    let out = run(&fixture("otlp-traces-proto/2.body"), Encoding::Protobuf);
    let child = &out.spans[0];
    assert_eq!(
        child.parent_span_id.map(|p| hex(&p)).as_deref(),
        Some("eee19b7ec3c1b174")
    );
    assert!(!child.segment, "flags 257 say the parent is local");
    assert_eq!(
        (child.kind, child.status),
        (SpanKind::Client, SpanStatus::Error)
    );
    assert_eq!(child.service.as_deref(), Some("checkout"));
    assert_eq!(
        keys(child),
        [
            "sentry.release",
            "sentry.environment",
            "url.full",
            "retry",
            "tags",
            "otel.scope.name",
            "otel.status_message",
            "events",
            "links"
        ]
    );
    assert_eq!(attr(child, "retry"), Some(&AttrValue::Bool(true)));
    assert_eq!(
        attr(child, "tags"),
        Some(&AttrValue::Array(vec!["pay".into(), "eu".into()]))
    );
    assert_eq!(str_attr(child, "otel.status_message"), "timed out");
    let event = r#"{"name":"exception","time_unix_nano":1795165575040000000,"attributes":{"exception.type":"TimeoutError","exception.message":"pay.example timed out"}}"#;
    assert_eq!(
        attr(child, "events"),
        Some(&AttrValue::Array(vec![event.into()]))
    );
    let link = r#"{"trace_id":"0af7651916cd43dd8448eb211c80319c","span_id":"b7ad6b7169203331","flags":257,"attributes":{"link.reason":"retry of"}}"#;
    assert_eq!(
        attr(child, "links"),
        Some(&AttrValue::Array(vec![link.into()]))
    );
    let out = run(&fixture("otlp-traces-proto/1.body"), Encoding::Protobuf);
    let db = &out.spans[0];
    assert_eq!(attr(db, "db.rows"), Some(&AttrValue::Int(3)));
    assert_eq!(attr(db, "ratio"), Some(&AttrValue::Float(0.5)));
    assert_eq!(
        attr(db, "resource.host.name"),
        None,
        "a child has no resource"
    );
}

#[test]
fn a_segment_is_a_root_or_has_a_remote_parent() {
    let remote = 0x100 | 0x200;
    for (parent, flags, kind, segment) in [
        (None, 0, SpanKind::Client, true),
        (Some(ROOT), 0x100, SpanKind::Server, false),
        (Some(ROOT), remote, SpanKind::Client, true),
        (Some(ROOT), 0x200, SpanKind::Client, false),
        (Some(ROOT), 0, SpanKind::Server, true),
        (Some(ROOT), 0, SpanKind::Consumer, true),
        (Some(ROOT), 0, SpanKind::Client, false),
        (Some(ROOT), 0, SpanKind::Internal, false),
        (Some(ROOT), 0, SpanKind::Unspecified, false),
    ] {
        let span = one(Wire {
            flags,
            kind: kind as i32,
            ..wire(CHILD, parent)
        });
        assert_eq!(span.segment, segment, "{parent:?} {flags:#x} {kind:?}");
        assert_eq!(span.kind, kind);
    }
}

#[test]
fn the_resource_gives_every_span_its_service_and_segments_the_rest() {
    let resource = vec![
        kv("service.name", text("shop")),
        kv("service.name", text("second")),
        kv("deployment.environment", text("old")),
        kv("deployment.environment.name", text("prod")),
        kv("service.version", V::IntValue(3)),
        kv("host.name", text("web-1")),
    ];
    let out = both(&request(
        resource,
        vec![wire(ROOT, None), wire(CHILD, Some(ROOT))],
    ));
    let [root, child] = &out.spans[..] else {
        panic!()
    };
    for span in [root, child] {
        assert_eq!(span.service.as_deref(), Some("shop"));
        assert_eq!(attr(span, "sentry.release"), Some(&AttrValue::Int(3)));
        assert_eq!(str_attr(span, "sentry.environment"), "prod");
    }
    assert_eq!(str_attr(root, "resource.host.name"), "web-1");
    assert_eq!(attr(child, "resource.host.name"), None);
    for key in ["resource.service.name", "resource.deployment.environment"] {
        assert_eq!(attr(root, key), None, "{key}");
    }
    let older = both(&request(
        vec![
            kv("deployment.environment", text("old")),
            kv("service.name", V::IntValue(1)),
        ],
        vec![wire(ROOT, None)],
    ));
    assert_eq!(str_attr(&older.spans[0], "sentry.environment"), "old");
    assert_eq!(older.spans[0].service, None, "a service name is a string");
    assert_eq!(attr(&older.spans[0], "resource.service.name"), None);
}

#[test]
fn a_huge_resource_is_read_up_to_what_a_segment_keeps() {
    let resource = (0..MAX_ATTRIBUTES + 50)
        .map(|i| kv(&format!("k{i}"), V::IntValue(1)))
        .collect();
    let out = both(&request(resource, vec![wire(ROOT, None)]));
    let root = &out.spans[0];
    assert_eq!(attr(root, "resource.k0"), Some(&AttrValue::Int(1)));
    let kept = root.resource_attributes().count();
    // The scope name came first.
    assert_eq!(kept, MAX_ATTRIBUTES - 1);
    assert_eq!(attr(root, DROPPED_ATTRIBUTES), Some(&AttrValue::Int(51)));
}

#[test]
fn segments_share_their_resource_and_keep_what_put_would() {
    let resource = vec![
        kv("host.name", text("web-1")),
        kv("host.name", text("web-2")),
        kv("k8s.pod.name", text(&"p".repeat(MAX_TEXT + 1))),
        kv("cloud.region", text("eu")),
        kv("cached", V::BoolValue(true)),
    ];
    let mut own = wire([3; 8], None);
    own.attributes = vec![kv("resource.cloud.region", text("mine"))];
    let out = both(&request(resource, vec![wire(ROOT, None), own]));
    let [first, second] = &out.spans[..] else {
        panic!()
    };
    // The first value of a key; the span's own value of a key it sets.
    assert_eq!(str_attr(first, "resource.host.name"), "web-1");
    assert_eq!(str_attr(first, "resource.cloud.region"), "eu");
    assert_eq!(str_attr(second, "resource.cloud.region"), "mine");
    assert_eq!(
        attr(second, "resource.cached"),
        Some(&AttrValue::Bool(true))
    );
    for span in [first, second] {
        assert_eq!(str_attr(span, "resource.k8s.pod.name").len(), MAX_TEXT);
        assert_eq!(attr(span, TRUNCATED), Some(&AttrValue::Bool(true)));
        assert_eq!(attr(span, DROPPED_ATTRIBUTES), None);
        assert_eq!(
            keys(span)
                .iter()
                .filter(|k| **k == "resource.cloud.region")
                .count(),
            1
        );
    }
    let (a, b) = (first.resource.as_ref(), second.resource.as_ref());
    let shared = |r: Option<&Box<ResourceAttrs>>| r.map(|r| Arc::as_ptr(r.shared()));
    assert_eq!(shared(a), shared(b), "one resource, held once");
}

#[test]
fn ids_and_times_that_do_not_fit_make_a_span_invalid() {
    let bad: [fn(&mut Wire); 6] = [
        |w| w.trace_id = vec![0; 16],
        |w| w.trace_id.truncate(15),
        |w| w.span_id = vec![0; 8],
        |w| w.span_id.push(1),
        |w| w.end_time_unix_nano = u64::MAX,
        |w| w.end_time_unix_nano = START - 1,
    ];
    for (i, f) in bad.into_iter().enumerate() {
        let mut span = wire(ROOT, None);
        f(&mut span);
        let out = both(&request(Vec::new(), vec![span, wire(CHILD, None)]));
        assert_eq!((out.spans.len(), out.invalid), (1, 1), "{i}");
    }
    for parent in [vec![0; 8], vec![1; 7], vec![1; 16]] {
        let span = one(Wire {
            parent_span_id: parent.clone(),
            ..wire(CHILD, None)
        });
        assert_eq!(span.parent_span_id, None, "{parent:?}");
        assert!(span.segment);
    }
}

#[test]
fn the_th_of_tracestate_is_the_sample_rate() {
    for (state, rate) in [
        ("ot=th:0", Some(1.0)),
        ("ot=th:8", Some(0.5)),
        ("ot=th:c", Some(0.25)),
        ("ot=th:fd70a4", Some(0.009_999_990_463_256_836)),
        ("vendor=x, ot=rv:abcdef01234567;th:4", Some(0.75)),
        // The largest threshold keeps one span in 2^56, and is not 0.
        ("ot=th:ffffffffffffff", Some(1.387_778_780_781_445_7e-17)),
        ("ot=th:fffffffffffffe", Some(2.775_557_561_562_891_4e-17)),
        ("ot=th:C", None),
        ("ot=th:FD70A4", None),
        ("ot=th:", None),
        ("ot=th:123456789012345", None),
        ("ot=th:xyz", None),
        ("ot=rv:abcdef01234567", None),
        ("th:8", None),
        ("", None),
    ] {
        assert_eq!(sample_rate(state), rate, "{state}");
    }
    let span = one(Wire {
        trace_state: "ot=th:8".into(),
        attributes: vec![kv(SAMPLE_RATE, V::DoubleValue(0.1))],
        ..wire(ROOT, None)
    });
    assert_eq!(
        span.attributes[0],
        (SAMPLE_RATE.into(), AttrValue::Float(0.5))
    );
    let span = one(wire(ROOT, None));
    assert_eq!(attr(&span, SAMPLE_RATE), None);
}

#[test]
fn each_kind_of_value_becomes_an_attribute() {
    let kvlist = V::KvlistValue(KeyValueList {
        values: vec![kv("a", V::IntValue(1)), kv("b", text("x"))],
    });
    let mixed = V::ArrayValue(ArrayValue {
        values: vec![
            AnyValue {
                value: Some(text("a")),
            },
            AnyValue { value: None },
        ],
    });
    let span = one(Wire {
        attributes: vec![
            kv("s", text("x")),
            kv("b", V::BoolValue(false)),
            kv("i", V::IntValue(-3)),
            kv("f", V::DoubleValue(1.5)),
            kv("nan", V::DoubleValue(f64::NAN)),
            kv("bytes", V::BytesValue(vec![0xde, 0xad])),
            kv("map", kvlist),
            kv("mixed", mixed),
            KeyValue {
                key: "empty".into(),
                ..KeyValue::default()
            },
            kv("s", text("second")),
        ],
        ..wire(ROOT, None)
    });
    assert_eq!(
        span.attributes[..7],
        [
            ("s".into(), "x".into()),
            ("b".into(), AttrValue::Bool(false)),
            ("i".into(), AttrValue::Int(-3)),
            ("f".into(), AttrValue::Float(1.5)),
            ("bytes".into(), "3q0=".into()),
            ("map".into(), r#"{"a":1,"b":"x"}"#.into()),
            ("mixed".into(), r#"["a",null]"#.into()),
        ]
    );
    assert_eq!(attr(&span, "nan"), None);
    assert_eq!(attr(&span, "empty"), None);
}

#[test]
fn a_huge_value_is_cut_to_the_text_limit_and_marked() {
    let big = V::KvlistValue(KeyValueList {
        values: (0..100_000)
            .map(|i| kv(&format!("k{i}"), V::IntValue(i)))
            .collect(),
    });
    let heavy = V::ArrayValue(ArrayValue {
        values: (0..10_000)
            .map(|i| AnyValue {
                value: Some(V::IntValue(i)),
            })
            .collect(),
    });
    let span = one(Wire {
        attributes: vec![
            kv("map", big),
            kv("bytes", V::BytesValue(vec![7; 1 << 20])),
            kv("heavy", heavy),
            kv("é", text(&"é".repeat(MAX_TEXT))),
        ],
        ..wire(ROOT, None)
    });
    assert_eq!(str_attr(&span, "map").len(), MAX_TEXT);
    assert!(str_attr(&span, "map").starts_with(r#"{"k0":0,"k1":1,"#));
    assert_eq!(str_attr(&span, "bytes").len(), MAX_TEXT);
    assert!(str_attr(&span, "é").len() <= MAX_TEXT);
    assert_eq!(attr(&span, "heavy"), None);
    assert_eq!(attr(&span, TRUNCATED), Some(&AttrValue::Bool(true)));
    assert_eq!(attr(&span, DROPPED_ATTRIBUTES), Some(&AttrValue::Int(1)));
}

#[test]
fn events_and_links_are_kept_up_to_their_limits() {
    let event = |i: u64| Event {
        name: format!("e{i}"),
        time_unix_nano: START + i,
        dropped_attributes_count: 2,
        ..Event::default()
    };
    let link = Link {
        trace_id: TRACE.to_vec(),
        span_id: vec![0xab; 9],
        trace_state: "ot=th:8".into(),
        attributes: vec![kv("n", V::IntValue(1))],
        ..Link::default()
    };
    let span = one(Wire {
        events: (0..200).map(event).collect(),
        links: vec![link],
        dropped_attributes_count: 3,
        dropped_events_count: 4,
        dropped_links_count: 0,
        ..wire(ROOT, None)
    });
    let Some(AttrValue::Array(events)) = attr(&span, "events") else {
        panic!()
    };
    assert_eq!(events.len(), MAX_EVENTS);
    assert_eq!(
        events[1],
        AttrValue::Str(format!(
            r#"{{"name":"e1","time_unix_nano":{},"attributes":{{}},"dropped_attributes_count":2}}"#,
            START + 1
        ))
    );
    assert_eq!(attr(&span, DROPPED_EVENTS), Some(&AttrValue::Int(72)));
    let link = format!(
        r#"{{"trace_id":"{}","span_id":"abababababababab","trace_state":"ot=th:8","attributes":{{"n":1}}}}"#,
        hex(&TRACE)
    );
    assert_eq!(
        attr(&span, "links"),
        Some(&AttrValue::Array(vec![link.into()]))
    );
    assert_eq!(
        attr(&span, "otel.dropped_attributes_count"),
        Some(&AttrValue::Int(3))
    );
    assert_eq!(
        attr(&span, "otel.dropped_events_count"),
        Some(&AttrValue::Int(4))
    );
    assert_eq!(attr(&span, "otel.dropped_links_count"), None);
}

#[test]
fn a_status_and_its_message_map_as_otlp_numbers_them() {
    for (code, status) in [
        (0, SpanStatus::Unset),
        (1, SpanStatus::Ok),
        (2, SpanStatus::Error),
        (9, SpanStatus::Unset),
    ] {
        let span = one(Wire {
            status: Some(Status {
                code,
                message: String::new(),
            }),
            ..wire(ROOT, None)
        });
        assert_eq!(span.status, status, "{code}");
        assert_eq!(attr(&span, "otel.status_message"), None);
    }
    let span = one(Wire {
        kind: 42,
        ..wire(ROOT, None)
    });
    assert_eq!(
        (span.kind, span.status),
        (SpanKind::Unspecified, SpanStatus::Unset)
    );
}

#[test]
fn a_body_that_does_not_decode_is_refused_whole() {
    let refused: [(&[u8], Encoding); 4] = [
        (b"\x0a\xff", Encoding::Protobuf),
        (b"{\"resourceSpans\":", Encoding::Json),
        (b"{\"resourceSpans\":[]}\xff", Encoding::Json),
        (
            b"{\"resourceSpans\":[{\"scopeSpans\":[{\"spans\":[{\"traceId\":\"zz\"}]}]}]}",
            Encoding::Json,
        ),
    ];
    for (body, encoding) in refused {
        let mut out = Batch::new();
        assert!(priced(body, encoding, &mut out).is_err(), "{body:?}");
        assert_eq!(out.spans.len(), 0);
    }
    for (body, encoding) in [(&b""[..], Encoding::Protobuf), (&b"{}"[..], Encoding::Json)] {
        let out = run(body, encoding);
        assert_eq!((out.spans.len(), out.invalid), (0, 0));
    }
}

/// The heap a decoded request holds, by the room of its strings and
/// lists, without the parts a trace adapter never reads.
fn held(r: &ExportTraceServiceRequest) -> usize {
    use super::otlp::cost::{held, pairs};
    let scope = |s: &ScopeSpans| {
        s.scope.as_ref().map_or(0, |s| {
            s.name.capacity() + s.version.capacity() + pairs(&s.attributes)
        }) + s.schema_url.capacity()
            + s.spans.capacity() * size_of::<Wire>()
            + s.spans.iter().map(held).sum::<usize>()
    };
    let resource = |r: &ResourceSpans| {
        r.resource.as_ref().map_or(0, |r| pairs(&r.attributes))
            + r.schema_url.capacity()
            + r.scope_spans.capacity() * size_of::<ScopeSpans>()
            + r.scope_spans.iter().map(scope).sum::<usize>()
    };
    r.resource_spans.capacity() * size_of::<ResourceSpans>()
        + r.resource_spans.iter().map(resource).sum::<usize>()
}

#[test]
fn the_cost_walk_reads_what_decode_reads() {
    for i in 1..=3 {
        for (encoding, dir) in [
            (Encoding::Protobuf, "otlp-traces-proto"),
            (Encoding::Json, "otlp-traces-json"),
        ] {
            let body = fixture(&format!("{dir}/{i}.body"));
            let request = match encoding {
                Encoding::Protobuf => ExportTraceServiceRequest::decode(&body[..]).unwrap(),
                Encoding::Json => serde_json::from_slice(&body).unwrap(),
            };
            let (held, decoded) = (held(&request), price(&body, encoding).unwrap().decoded);
            // The walk prices every list and string decode builds, and a
            // growth on top: never less, and not twice as much.
            assert!(
                held <= decoded && decoded < 2 * held,
                "{dir} {i}: {held} {decoded}"
            );
        }
    }
    assert!(price(b"\x0a\xff", Encoding::Protobuf).is_err());
    // Arrays in arrays, deeper than prost decodes.
    let mut value = AnyValue {
        value: Some(V::IntValue(1)),
    };
    for _ in 0..60 {
        value = AnyValue {
            value: Some(V::ArrayValue(ArrayValue {
                values: vec![value],
            })),
        };
    }
    let body = request(vec![kv("deep", value.value.unwrap())], Vec::new()).encode_to_vec();
    assert!(price(&body, Encoding::Protobuf).is_err());
    assert!(priced(&body, Encoding::Protobuf, &mut Batch::new()).is_err());
    // serde reads a message given as an array by the order of its fields.
    // OTLP never sends one, and the walk prices only what it names.
    let positional = br#"{"resourceSpans":[[null,[[null,[]]]]]}"#;
    assert!(serde_json::from_slice::<ExportTraceServiceRequest>(positional).is_ok());
    assert!(price(positional, Encoding::Json).is_err());
    assert!(priced(positional, Encoding::Json, &mut Batch::new()).is_err());
}
