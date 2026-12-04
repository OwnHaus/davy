//! OTLP requests as SDKs and a Collector send them, and as input built to
//! cost more than its bytes, and what one costs.

use super::{ALLOC, Cost};
use davy::{
    logs::otlp::Encoding,
    traces::{Batch, charge, otlp},
};
use opentelemetry_proto::tonic::{
    collector::trace::v1::ExportTraceServiceRequest,
    common::v1::{
        AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList, any_value::Value as V,
    },
    resource::v1::Resource,
    trace::v1::{ResourceSpans, ScopeSpans, Span as Wire, span::Event},
};
use prost::Message;

/// What one OTLP request cost, as [`measure`] does for an item.
/// The walk that prices a request is measured too: the budget is charged
/// [`charge`] of the body's bytes before it, so it must fit that.
pub fn measure_otlp(name: &str, body: &[u8], encoding: Encoding) -> Cost {
    ALLOC.reset_peak_usage();
    let before = ALLOC.current_usage();
    let price = otlp::price(body, encoding).expect("a request");
    let walk = ALLOC.peak_usage() - before;
    assert!(
        walk <= charge(body.len()),
        "{name}, {encoding:?}: the walk took {walk} B for {} B",
        body.len()
    );
    ALLOC.reset_peak_usage();
    let before = ALLOC.current_usage();
    let mut out = Batch::new();
    otlp::parse(body, encoding, price, 1, &mut otlp::keep, &mut out).expect("a request");
    let peak = ALLOC.peak_usage() - before;
    let charge = price.charge();
    assert!(
        out.heap() <= out.room(),
        "{name}: the batch passed its room"
    );
    // The trace queue weighs a batch by its heap, so it holds no more.
    let held = ALLOC.current_usage() - before;
    assert!(
        held <= out.heap(),
        "{name}: holds {held} B, heap {}",
        out.heap()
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
pub fn measure_both(name: &str, request: &ExportTraceServiceRequest) -> [Cost; 2] {
    let proto = request.encode_to_vec();
    let json = serde_json::to_vec(request).expect("JSON");
    [
        measure_otlp(name, &proto, Encoding::Protobuf),
        measure_otlp(name, &json, Encoding::Json),
    ]
}

pub fn kv(key: &str, value: V) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
        ..KeyValue::default()
    }
}

pub fn s(v: &str) -> V {
    V::StringValue(v.into())
}

pub fn array(values: impl IntoIterator<Item = V>) -> V {
    V::ArrayValue(ArrayValue {
        values: values
            .into_iter()
            .map(|v| AnyValue { value: Some(v) })
            .collect(),
    })
}

/// Span `i` of a trace, a segment every tenth, as a busy service's
/// requests each start one.
pub fn wire(i: usize, attributes: Vec<KeyValue>) -> Wire {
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

pub fn request(resource: Vec<KeyValue>, spans: Vec<Wire>) -> ExportTraceServiceRequest {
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
pub fn node_resource() -> Vec<KeyValue> {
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
pub fn busy_otlp() -> ExportTraceServiceRequest {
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

/// Many short attributes, the costliest shape per byte that SDKs send,
/// on `n` spans.
pub fn short_otlp(n: usize) -> ExportTraceServiceRequest {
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
    scoped(request(
        node_resource(),
        (0..n).map(|i| wire(i, attributes(i))).collect(),
    ))
}

/// Spans with nothing of their own, so what each copies from its resource
/// and scope weighs the most beside them.
pub fn bare_otlp(n: usize) -> ExportTraceServiceRequest {
    scoped(request(
        node_resource(),
        (0..n).map(|i| wire(i, Vec::new())).collect(),
    ))
}

/// `r` with the scope the OTel JS HTTP instrumentation names.
pub fn scoped(mut r: ExportTraceServiceRequest) -> ExportTraceServiceRequest {
    for resource in &mut r.resource_spans {
        for scope in &mut resource.scope_spans {
            scope.scope = Some(InstrumentationScope {
                name: "@opentelemetry/instrumentation-http".into(),
                version: "0.208.0".into(),
                ..InstrumentationScope::default()
            });
        }
    }
    r
}

/// A release and a scope name of 4 MiB each, which every one of 3,000
/// spans would copy if they were not cut as they are read.
pub fn long_release() -> ExportTraceServiceRequest {
    let long = "x".repeat(4 << 20);
    let mut release = scoped(request(
        vec![kv("service.version", s(&long))],
        (0..3000).map(|i| wire(i, Vec::new())).collect(),
    ));
    release.resource_spans[0].scope_spans[0]
        .scope
        .get_or_insert_default()
        .name = long;
    release
}

/// OTLP requests built to cost more than their bytes, each under the
/// 64 MiB a body may hold.
pub fn adversarial_otlp() -> Vec<(&'static str, ExportTraceServiceRequest)> {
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
        ("a long release and scope name", long_release()),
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
