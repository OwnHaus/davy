//! The span budget's [`charge`] bounds what an adapter holds at its peak,
//! for what SDKs send and for input built to cost more than its bytes. A
//! batch keeps what it may within the charge and drops the rest as
//! `davy_too_large`; what clients send must never be dropped.

use davy::{
    envelope::{Envelope, Item, ItemKind},
    traces::{Batch, CHARGE, FIXED, MAX_CONTAINER, charge, sentry},
};
use peak_alloc::PeakAlloc;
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
    out.push((
        "too many spans".into(),
        ItemKind::Span,
        container((0..1001).map(|i| v2(i, &small))),
    ));
    out
}

fn table(costs: &[Cost]) -> String {
    let rows: Vec<_> = costs
        .iter()
        .map(|c| {
            format!(
                "{}: {} B in, peak {} B, kept {}, too large {}",
                c.name, c.len, c.peak, c.kept, c.too_large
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
    let table = table(&costs);
    for c in &costs {
        assert!(
            c.peak <= charge(c.len),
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
    let table = table(&costs);
    for c in &costs {
        assert!(
            c.peak <= charge(c.len),
            "{} past CHARGE {CHARGE}, FIXED {FIXED}:\n{table}",
            c.name
        );
    }
}
