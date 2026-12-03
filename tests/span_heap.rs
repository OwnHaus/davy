//! The span budget's [`charge`] bounds what an adapter holds at its peak,
//! for what SDKs send and for input built to cost more than its bytes. A
//! batch keeps what it may within the charge and drops the rest as
//! `davy_too_large`; what clients send must never be dropped. An OTLP
//! request is charged [`otlp::charge`], which adds what decoding it holds.

use davy::{
    envelope::{Envelope, Item, ItemKind},
    logs::otlp::Encoding,
    traces::{Batch, CHARGE, FIXED, MAX_CONTAINER, charge, otlp, sentry},
};
use opentelemetry_proto::tonic::{
    collector::trace::v1::ExportTraceServiceRequest,
    common::v1::{AnyValue, ArrayValue, KeyValue, KeyValueList, any_value::Value as V},
    resource::v1::Resource,
    trace::v1::{ResourceSpans, ScopeSpans, Span as Wire, span::Event},
};
use peak_alloc::PeakAlloc;
use prost::Message;
use serde_json::{Value, json};
use std::borrow::Cow;

#[global_allocator]
static ALLOC: PeakAlloc = PeakAlloc;

/// The allocator counts every thread, so the tests take turns.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn alone() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What one item cost: its bytes, the most the adapter held at once
/// beyond what was held before, and the spans it kept and dropped.
struct Cost {
    name: String,
    len: usize,
    /// What the span budget was charged for it.
    charge: usize,
    peak: usize,
    kept: usize,
    too_large: u64,
}

fn measure(name: &str, item: &Item<'_>) -> Cost {
    let cx = sentry::Context {
        project_id: 1,
        sample_rate: Some(1.0),
    };
    ALLOC.reset_peak_usage();
    let before = ALLOC.current_usage();
    let mut out = Batch::new();
    sentry::parse(item, &cx, &mut out);
    let peak = ALLOC.peak_usage() - before;
    assert!(
        out.heap() <= out.room(),
        "{name}: the batch passed its room"
    );
    Cost {
        name: name.into(),
        len: item.payload.len(),
        charge: charge(item.payload.len()),
        peak,
        kept: out.spans.len(),
        too_large: out.too_large,
    }
}

fn item(kind: ItemKind, payload: &[u8]) -> Item<'_> {
    let content_type = (kind == ItemKind::Span && payload.starts_with(b"{\"items\""))
        .then_some(Cow::Borrowed(sentry::SPAN_V2));
    Item {
        kind,
        content_type,
        payload,
    }
}

fn fixture(path: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("e2e/fixtures")
            .join(path),
    )
    .expect("a captured fixture")
}

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

fn v2(i: usize, attributes: &Value) -> Value {
    json!({
        "trace_id": TRACE, "span_id": format!("{:016x}", i + 1), "parent_span_id": "00f067aa0ba902b7",
        "name": format!("SELECT * FROM table_{i} WHERE id = ?"), "status": "ok", "is_segment": false,
        "start_timestamp": 1_700_000_000.0, "end_timestamp": 1_700_000_000.5, "attributes": attributes
    })
}

fn container(spans: impl IntoIterator<Item = Value>) -> Vec<u8> {
    let items: Vec<_> = spans.into_iter().collect();
    json!({"version": 2, "items": items})
        .to_string()
        .into_bytes()
}

/// What a busy service streams: a full container of 1,000 spans with the
/// attributes an SDK sets, close to the 10 MiB a container may hold.
fn busy_container() -> Vec<u8> {
    let attributes = |i: usize| -> Value {
        let mut map = serde_json::Map::new();
        for (k, v) in [
            ("sentry.op", json!("db.query")),
            ("sentry.origin", json!("auto.db.otel.postgres")),
            ("sentry.release", json!("shop@2.4.0")),
            ("sentry.environment", json!("production")),
            ("sentry.segment.id", json!("00f067aa0ba902b7")),
            ("sentry.segment.name", json!("POST /checkout")),
            ("db.system.name", json!("postgresql")),
            ("db.rows", json!(i)),
            (
                "db.query.text",
                json!(format!(
                    "SELECT {} FROM carts WHERE id = $1",
                    "a, b, c".repeat(1000)
                )),
            ),
            ("user_agent.original", json!("Mozilla/5.0 ".repeat(125))),
            ("server.address", json!("db-1.internal")),
            ("server.port", json!(5432)),
            ("retry", json!(false)),
            ("tags", json!(["pay", "eu", "checkout"])),
        ] {
            map.insert(k.into(), json!({"value": v, "type": "string"}));
        }
        Value::Object(map)
    };
    container((0..1000).map(|i| v2(i, &attributes(i))))
}

/// The spans the Node SDK streamed, 1,000 of them: many short attributes,
/// the costliest shape per byte that SDKs send.
fn streamed_container() -> Vec<u8> {
    let body = fixture("sentry-node-10-stream/1.body");
    let e = Envelope::parse(&body).expect("an envelope");
    let sent: Value = serde_json::from_slice(e.items[0].payload).expect("a container");
    let spans = sent["items"].as_array().expect("spans");
    container((0..1000).map(|i| {
        let mut span = spans[i % spans.len()].clone();
        span["span_id"] = json!(format!("{:016x}", i + 1));
        span
    }))
}

/// Input built to cost far more than its bytes.
fn adversarial() -> Vec<(String, ItemKind, Vec<u8>)> {
    let mut out = Vec::new();
    let small: serde_json::Map<_, _> = (0..128).map(|i| (format!("{i}"), json!(1))).collect();
    let small = Value::Object(small);
    for (name, attributes) in [
        ("tiny attributes", small.clone()),
        (
            "arrays of zeros",
            json!({"a": vec![0; 2000], "b": vec![0; 2000]}),
        ),
        ("arrays of empty strings", json!({"a": vec![""; 3000]})),
        (
            "nested objects",
            json!({"a": vec![json!({"b": [[[]]]}); 700]}),
        ),
        ("escaped strings", json!({"a": "\n".repeat(4000)})),
    ] {
        out.push((
            format!("container of {name}"),
            ItemKind::Span,
            container((0..1000).map(|i| v2(i, &attributes))),
        ));
        let one = json!({"trace_id": TRACE, "span_id": "00f067aa0ba902b7", "start_timestamp": 1, "timestamp": 2, "data": attributes});
        out.push((
            format!("span of {name}"),
            ItemKind::Span,
            one.to_string().into_bytes(),
        ));
        let child = json!({"span_id": "00f067aa0ba902b7", "start_timestamp": 1, "timestamp": 2, "data": attributes});
        let tx = json!({
            "start_timestamp": 1, "timestamp": 2, "tags": attributes, "contexts": {"trace": {"trace_id": TRACE, "span_id": "00f067aa0ba902b7", "data": attributes}},
            "spans": vec![child; 1000]
        });
        out.push((
            format!("transaction of {name}"),
            ItemKind::Transaction,
            tx.to_string().into_bytes(),
        ));
    }
    let contexts: serde_json::Map<_, _> = (0..10_000)
        .map(|i| (format!("c{i}"), small.clone()))
        .collect();
    let tx = json!({"start_timestamp": 1, "timestamp": 2, "contexts": {"trace": {"trace_id": TRACE, "span_id": "00f067aa0ba902b7"}, "many": contexts}});
    out.push((
        "transaction of many contexts".into(),
        ItemKind::Transaction,
        tx.to_string().into_bytes(),
    ));
    let bare = json!({"trace_id": TRACE, "span_id": "00f067aa0ba902b7", "start_timestamp": 1, "end_timestamp": 2});
    out.push((
        "container of bare spans".into(),
        ItemKind::Span,
        container(vec![bare; 1000]),
    ));
    // A batch nearly full when a long escaped name comes, which is
    // unescaped only as far as it is kept.
    let late = v2(999, &json!({})).as_object().map(|span| {
        let mut span = span.clone();
        span.insert("name".into(), json!("\n".repeat(2 << 20)));
        Value::Object(span)
    });
    out.push((
        "a long escaped name after 999 spans".into(),
        ItemKind::Span,
        container((0..999).map(|i| v2(i, &small)).chain(late)),
    ));
    out.push((
        "too many spans".into(),
        ItemKind::Span,
        container((0..1001).map(|i| v2(i, &small))),
    ));
    out
}

/// What one OTLP request cost, as [`measure`] does for an item.
fn measure_otlp(name: &str, body: &[u8], encoding: Encoding) -> Cost {
    let charge = otlp::charge(body, encoding).expect("a request");
    ALLOC.reset_peak_usage();
    let before = ALLOC.current_usage();
    let mut out = Batch::new();
    otlp::parse(body, encoding, 1, &mut out).expect("a request");
    let peak = ALLOC.peak_usage() - before;
    assert!(
        out.heap() <= out.room(),
        "{name}: the batch passed its room"
    );
    Cost {
        name: format!("{name}, {encoding:?}"),
        len: body.len(),
        charge,
        peak,
        kept: out.spans.len(),
        too_large: out.too_large,
    }
}

/// The costs of `request` in both encodings.
fn measure_both(name: &str, request: &ExportTraceServiceRequest) -> [Cost; 2] {
    let proto = request.encode_to_vec();
    let json = serde_json::to_vec(request).expect("JSON");
    [
        measure_otlp(name, &proto, Encoding::Protobuf),
        measure_otlp(name, &json, Encoding::Json),
    ]
}

fn kv(key: &str, value: V) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
        ..KeyValue::default()
    }
}

fn s(v: &str) -> V {
    V::StringValue(v.into())
}

fn array(values: impl IntoIterator<Item = V>) -> V {
    V::ArrayValue(ArrayValue {
        values: values
            .into_iter()
            .map(|v| AnyValue { value: Some(v) })
            .collect(),
    })
}

/// Span `i` of a trace, a segment every tenth, as a busy service's
/// requests each start one.
fn wire(i: usize, attributes: Vec<KeyValue>) -> Wire {
    let id = u64::try_from(i + 1).expect("an id").to_be_bytes().to_vec();
    Wire {
        trace_id: vec![0x4b; 16],
        span_id: id,
        parent_span_id: if i.is_multiple_of(10) {
            Vec::new()
        } else {
            vec![0xb7; 8]
        },
        name: format!("SELECT * FROM table_{i} WHERE id = ?"),
        kind: if i.is_multiple_of(10) { 2 } else { 3 },
        start_time_unix_nano: 1_700_000_000_000_000_000,
        end_time_unix_nano: 1_700_000_000_500_000_000,
        attributes,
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
                spans,
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    }
}

/// The resource the OTel JS SDK sends from a Node service.
fn node_resource() -> Vec<KeyValue> {
    let mut resource = vec![
        kv("service.name", s("checkout")),
        kv("service.version", s("2.4.0")),
        kv("deployment.environment.name", s("production")),
        kv("host.name", s("web-1.eu-central.internal")),
        kv("host.arch", s("arm64")),
        kv("process.pid", V::IntValue(4242)),
        kv("process.executable.name", s("node")),
        kv("process.executable.path", s("/usr/local/bin/node")),
        kv(
            "process.command_args",
            array([
                s("/usr/local/bin/node"),
                s("--enable-source-maps"),
                s("dist/server.js"),
            ]),
        ),
        kv("process.runtime.version", s("24.11.0")),
        kv("process.runtime.name", s("nodejs")),
        kv("process.owner", s("app")),
    ];
    for (k, v) in [
        ("telemetry.sdk.name", "opentelemetry"),
        ("telemetry.sdk.language", "nodejs"),
        ("telemetry.sdk.version", "3.1.1"),
    ] {
        resource.push(kv(k, s(v)));
    }
    resource
}

/// What a busy service exports: 1,000 spans with long attributes, as the
/// busy container holds them.
fn busy_otlp() -> ExportTraceServiceRequest {
    let attributes = |i: usize| {
        vec![
            kv("db.system.name", s("postgresql")),
            kv("db.rows", V::IntValue(i64::try_from(i).expect("a count"))),
            kv(
                "db.query.text",
                s(&format!(
                    "SELECT {} FROM carts WHERE id = $1",
                    "a, b, c".repeat(1000)
                )),
            ),
            kv("user_agent.original", s(&"Mozilla/5.0 ".repeat(125))),
            kv("server.address", s("db-1.internal")),
            kv("server.port", V::IntValue(5432)),
            kv("retry", V::BoolValue(false)),
            kv("tags", array([s("pay"), s("eu"), s("checkout")])),
        ]
    };
    request(
        node_resource(),
        (0..1000).map(|i| wire(i, attributes(i))).collect(),
    )
}

/// Many short attributes, the costliest shape per byte that SDKs send.
fn short_otlp() -> ExportTraceServiceRequest {
    let attributes = |i: usize| {
        let mut out = vec![
            kv("http.request.method", s("GET")),
            kv("http.response.status_code", V::IntValue(200)),
            kv("url.path", s("/cart")),
            kv("url.scheme", s("https")),
            kv("network.peer.port", V::IntValue(52_000)),
            kv("network.protocol.version", s("1.1")),
            kv("db.rows", V::IntValue(i64::try_from(i).expect("a count"))),
        ];
        out.extend((0..13).map(|k| kv(&format!("app.flag.{k}"), V::BoolValue(true))));
        out
    };
    request(
        node_resource(),
        (0..1000).map(|i| wire(i, attributes(i))).collect(),
    )
}

/// OTLP requests built to cost more than their bytes, each under the
/// 64 MiB a body may hold.
fn adversarial_otlp() -> Vec<(&'static str, ExportTraceServiceRequest)> {
    let spans = |attributes: &dyn Fn() -> Vec<KeyValue>| {
        (0..150).map(|i| wire(i, attributes())).collect::<Vec<_>>()
    };
    let tiny = || {
        (0..128)
            .map(|i| kv(&i.to_string(), V::IntValue(1)))
            .collect()
    };
    let zeros = || {
        let zeros = || array((0..2000).map(|_| V::IntValue(0)));
        vec![kv("a", zeros()), kv("b", zeros())]
    };
    let empty = || vec![kv("a", array((0..3000).map(|_| s(""))))];
    let nested = || {
        let inner = || {
            V::KvlistValue(KeyValueList {
                values: vec![kv("b", array([array([array([])])]))],
            })
        };
        vec![kv("a", array((0..700).map(|_| inner())))]
    };
    let big: Vec<_> = (0..128)
        .map(|i| kv(&format!("r{i}"), s(&"x".repeat(400))))
        .collect();
    let roots = (0..10_000)
        .map(|i| Wire {
            parent_span_id: Vec::new(),
            attributes: Vec::new(),
            ..wire(i, Vec::new())
        })
        .collect();
    let events = (0..150)
        .map(|i| Wire {
            events: (0..200)
                .map(|_| Event {
                    attributes: (0..10)
                        .map(|k| kv(&k.to_string(), V::IntValue(0)))
                        .collect(),
                    ..Event::default()
                })
                .collect(),
            ..wire(i, Vec::new())
        })
        .collect();
    let bare = (0..10_000)
        .map(|i| Wire {
            name: String::new(),
            ..wire(i, Vec::new())
        })
        .collect();
    // serde copies an AnyValue into a buffer for each one around it.
    let deep = || {
        let mut value = array((0..500).map(|_| s("a\nb")));
        for _ in 0..35 {
            value = array([value]);
        }
        vec![kv("a", value)]
    };
    vec![
        (
            "deep arrays of escaped strings",
            request(Vec::new(), spans(&deep)),
        ),
        ("tiny attributes", request(Vec::new(), spans(&tiny))),
        ("arrays of zeros", request(Vec::new(), spans(&zeros))),
        (
            "arrays of empty strings",
            request(Vec::new(), spans(&empty)),
        ),
        ("nested kvlists", request(Vec::new(), spans(&nested))),
        ("a big resource on 10,000 segments", request(big, roots)),
        ("many events", request(Vec::new(), events)),
        ("bare spans", request(Vec::new(), bare)),
    ]
}

fn table(costs: &[Cost]) -> String {
    let rows: Vec<_> = costs
        .iter()
        .map(|c| {
            format!(
                "{}: {} B in, charged {} B, peak {} B, kept {}, too large {}",
                c.name, c.len, c.charge, c.peak, c.kept, c.too_large
            )
        })
        .collect();
    rows.join("\n")
}

#[test]
fn what_sdks_send_fits_the_charge_and_keeps_every_span() {
    let _alone = alone();
    let mut costs = Vec::new();
    for path in [
        "sentry-node-10-traces/1.body",
        "sentry-browser-10-span/1.body",
        "sentry-node-10-stream/1.body",
        "sentry-node-10/5.body",
        "sentry-node-10/6.body",
    ] {
        let body = fixture(path);
        let e = Envelope::parse(&body).unwrap();
        for item in &e.items {
            costs.push(measure(path, item));
        }
    }
    let busy = busy_container();
    assert!(
        busy.len() > MAX_CONTAINER * 9 / 10 && busy.len() <= MAX_CONTAINER,
        "{}",
        busy.len()
    );
    costs.push(measure("busy container", &item(ItemKind::Span, &busy)));
    assert_eq!(costs.last().map(|c| c.kept), Some(1000));
    let streamed = streamed_container();
    costs.push(measure(
        "streamed container",
        &item(ItemKind::Span, &streamed),
    ));
    assert_eq!(costs.last().map(|c| c.kept), Some(1000));
    for i in 1..=3 {
        let proto = fixture(&format!("otlp-traces-proto/{i}.body"));
        costs.push(measure_otlp(
            &format!("otlp {i}"),
            &proto,
            Encoding::Protobuf,
        ));
        let json = fixture(&format!("otlp-traces-json/{i}.body"));
        costs.push(measure_otlp(&format!("otlp {i}"), &json, Encoding::Json));
    }
    for (name, request) in [("busy OTLP", busy_otlp()), ("short OTLP", short_otlp())] {
        for c in measure_both(name, &request) {
            assert_eq!(c.kept, 1000, "{}", c.name);
            costs.push(c);
        }
    }
    let table = table(&costs);
    for c in &costs {
        assert!(
            c.peak <= c.charge,
            "{} past CHARGE {CHARGE}, FIXED {FIXED}:\n{table}",
            c.name
        );
        assert_eq!(c.too_large, 0, "{}:\n{table}", c.name);
    }
}

#[test]
fn input_built_to_cost_more_is_held_to_the_charge() {
    let _alone = alone();
    let mut costs = Vec::new();
    for (name, kind, payload) in adversarial() {
        costs.push(measure(&name, &item(kind, &payload)));
    }
    for (name, request) in adversarial_otlp() {
        costs.extend(measure_both(name, &request));
    }
    let table = table(&costs);
    for c in &costs {
        assert!(
            c.peak <= c.charge,
            "{} past CHARGE {CHARGE}, FIXED {FIXED}:\n{table}",
            c.name
        );
    }
}
