//! The Sentry adapters on what the SDKs sent, captured by
//! `e2e/capture-traces.mjs`, and on synthetic items for each row of the
//! field mapping in "Traces" of `docs/design.md`, both with the field and
//! without it.

use super::{
    sentry::{Context, SPAN_V2, container, parse, span, transaction},
    *,
};
use crate::{
    envelope::{Envelope, Item, ItemKind},
    test_support::fixture,
};
use serde_json::{Value, json};
use std::borrow::Cow;

const CX: Context = Context {
    project_id: 7,
    sample_rate: None,
};
const TRACE_HEX: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const ROOT_HEX: &str = "00f067aa0ba902b7";
const CHILD_HEX: &str = "b7ad6b7169203331";

/// The spans of every item of a captured envelope.
fn envelope(path: &str) -> Batch {
    let body = fixture(path);
    let e = Envelope::parse(&body).unwrap();
    let cx = Context {
        project_id: 7,
        sample_rate: e.header.sample_rate,
    };
    let mut out = Batch::new();
    for item in &e.items {
        parse(item, &cx, &mut out);
    }
    out
}

fn run(f: fn(&[u8], &Context, &mut Batch), item: &Value) -> Batch {
    let mut out = Batch::new();
    f(item.to_string().as_bytes(), &CX, &mut out);
    out
}

fn attr<'a>(span: &'a Span, key: &str) -> Option<&'a AttrValue> {
    span.attributes
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "rows compare with attributes that may be absent"
)]
fn s(v: &str) -> Option<AttrValue> {
    Some(AttrValue::Str(v.into()))
}

fn find<'a>(out: &'a Batch, name: &str) -> &'a Span {
    out.spans.iter().find(|s| s.name == name).unwrap()
}

#[test]
fn a_captured_transaction_is_its_root_and_children() {
    let out = envelope("sentry-node-10-traces/1.body");
    assert_eq!((out.spans.len(), out.invalid, out.too_large), (3, 0, 0));
    let root = find(&out, "POST /checkout");
    assert_eq!(hex(&root.trace_id), "5dc29010d8cd4cc2a9ae0d5f0b76c481");
    assert_eq!(hex(&root.span_id), "8a4494b811e432d5");
    assert_eq!(root.parent_span_id, None);
    assert_eq!(root.op.as_deref(), Some("http.server"));
    assert_eq!(root.status, SpanStatus::Error);
    assert!(root.segment);
    assert_eq!(root.source, SpanSource::Transaction);
    assert_eq!(root.project_id, 7);
    for (key, value) in [
        (SAMPLE_RATE, Some(AttrValue::Float(1.0))),
        ("sentry.release", s("shop@2.4.0")),
        ("sentry.environment", s("test")),
        ("sentry.status", s("internal_error")),
        ("sentry.origin", s("manual")),
        ("sentry.source", s("custom")),
        ("http.response.status_code", Some(AttrValue::Int(502))),
        ("tags.region", s("eu-1")),
        ("measurements.cart.items", Some(AttrValue::Int(3))),
        ("user.id", s("u-17")),
        ("sentry.sdk.name", s("sentry.javascript.node")),
        ("os.name", s("macOS")),
        ("runtime.name", s("node")),
    ] {
        assert_eq!(attr(root, key), value.as_ref(), "{key}");
    }
    let db = find(&out, "SELECT * FROM carts WHERE id = ?");
    assert_eq!(db.trace_id, root.trace_id);
    assert_eq!(db.parent_span_id, Some(root.span_id));
    assert_eq!((db.status, db.segment), (SpanStatus::Ok, false));
    assert_eq!(db.op.as_deref(), Some("db.query"));
    assert_eq!(db.source, SpanSource::Transaction);
    assert_eq!(attr(db, "db.rows"), Some(&AttrValue::Int(3)));
    assert_eq!(attr(db, "sentry.release"), s("shop@2.4.0").as_ref());
    assert_eq!(
        attr(db, "user.id"),
        None,
        "event fields go on the root only"
    );
    let pay = find(&out, "POST https://pay.example/charge");
    assert_eq!(pay.status, SpanStatus::Error);
    assert_eq!(attr(pay, "retry"), Some(&AttrValue::Bool(true)));
    let tags = AttrValue::Array(vec![
        AttrValue::Str("pay".into()),
        AttrValue::Str("eu".into()),
    ]);
    assert_eq!(attr(pay, "tags"), Some(&tags));
}

#[test]
fn older_captured_transactions_carry_their_kind() {
    for n in [5, 6] {
        let out = envelope(&format!("sentry-node-10/{n}.body"));
        assert_eq!((out.spans.len(), out.invalid), (1, 0), "{n}");
        let root = &out.spans[0];
        assert_eq!(root.name, "POST /api/1/envelope/");
        assert_eq!(root.status, SpanStatus::Ok);
        assert_eq!(attr(root, "sentry.source"), s("url").as_ref());
    }
    let out = envelope("sentry-node-10/5.body");
    assert_eq!(out.spans[0].kind, SpanKind::Server);
}

#[test]
fn a_captured_single_span_is_a_segment() {
    let out = envelope("sentry-browser-10-span/1.body");
    assert_eq!((out.spans.len(), out.invalid), (1, 0));
    let span = &out.spans[0];
    assert_eq!(span.name, "button.buy");
    assert_eq!(span.op.as_deref(), Some("ui.interaction.click"));
    assert_eq!(hex(&span.span_id), "a0dbd2b11f3e6124");
    assert_eq!((span.segment, span.source), (true, SpanSource::SpanV1));
    assert_eq!(span.status, SpanStatus::Unset);
    assert_eq!(attr(span, "ui.component_name"), s("BuyButton").as_ref());
    assert_eq!(
        attr(span, "sentry.segment.id"),
        s("a0dbd2b11f3e6124").as_ref()
    );
    assert_eq!(attr(span, SAMPLE_RATE), Some(&AttrValue::Float(1.0)));
}

#[test]
fn a_captured_container_is_its_spans() {
    let body = fixture("sentry-node-10-stream/1.body");
    let e = Envelope::parse(&body).unwrap();
    assert_eq!(e.items[0].content_type.as_deref(), Some(SPAN_V2));
    let out = envelope("sentry-node-10-stream/1.body");
    assert_eq!((out.spans.len(), out.invalid), (3, 0));
    assert!(out.spans.iter().all(|s| s.source == SpanSource::SpanV2));
    let root = find(&out, "POST /checkout");
    assert_eq!((root.segment, root.status), (true, SpanStatus::Error));
    assert_eq!(root.op.as_deref(), Some("http.server"));
    assert_eq!(
        attr(root, "sentry.status.message"),
        s("internal_error").as_ref()
    );
    let db = find(&out, "SELECT * FROM carts WHERE id = ?");
    assert_eq!((db.segment, db.status), (false, SpanStatus::Ok));
    assert_eq!(db.parent_span_id, Some(root.span_id));
    assert_eq!(attr(db, "db.rows"), Some(&AttrValue::Int(3)));
    let pay = find(&out, "POST https://pay.example/charge");
    let tags = AttrValue::Array(vec![
        AttrValue::Str("pay".into()),
        AttrValue::Str("eu".into()),
    ]);
    assert_eq!(attr(pay, "tags"), Some(&tags));
}

/// A transaction with every field Davy reads.
fn full_transaction() -> Value {
    json!({
        "type": "transaction",
        "transaction": "GET /cart",
        "start_timestamp": 1_700_000_000.0,
        "timestamp": "2023-11-14T22:13:20.5Z",
        "release": "shop@1",
        "environment": "prod",
        "transaction_info": {"source": "route"},
        "tags": {"region": "eu", "n": 3},
        "measurements": {"lcp": {"value": 1.5, "unit": "millisecond"}},
        "user": {"id": "u1", "email": "a@b.c", "username": "ann", "ip_address": "10.0.0.1", "geo": {}},
        "request": {"url": "https://shop/cart", "method": "GET", "headers": {}},
        "sdk": {"name": "sentry.python", "version": "2.0"},
        "contexts": {
            "trace": {
                "trace_id": TRACE_HEX, "span_id": ROOT_HEX, "parent_span_id": CHILD_HEX,
                "op": "http.server", "status": "not_found", "origin": "auto.http",
                "data": {"otel.kind": "SERVER", "http.route": "/cart"}
            },
            "os": {"name": "Linux", "nested": {"a": 1}}
        },
        "spans": [{
            "span_id": CHILD_HEX, "parent_span_id": ROOT_HEX,
            "start_timestamp": 1_700_000_000.1, "timestamp": 1_700_000_000.2,
            "description": "SELECT 1", "op": "db", "status": "ok", "origin": "auto.db",
            "data": {"otel.kind": "CLIENT", "db.rows": 2}, "measurements": {"m": {"value": 4}},
            "exclusive_time": 12.5, "tags": {"shard": "b"}
        }]
    })
}

#[test]
fn a_transaction_maps_each_field() {
    let mut out = Batch::new();
    let cx = Context {
        sample_rate: Some(0.25),
        ..CX
    };
    transaction(full_transaction().to_string().as_bytes(), &cx, &mut out);
    assert_eq!((out.spans.len(), out.invalid), (2, 0));
    let root = &out.spans[0];
    assert_eq!(root.trace_id, trace_id(TRACE_HEX).unwrap());
    assert_eq!(root.span_id, span_id(ROOT_HEX).unwrap());
    assert_eq!(root.parent_span_id, span_id(CHILD_HEX));
    assert_eq!(root.end, 1_700_000_000_500_000_000);
    assert_eq!(root.duration, 500_000_000);
    assert_eq!(
        (root.name.as_str(), root.op.as_deref()),
        ("GET /cart", Some("http.server"))
    );
    assert_eq!(
        (root.kind, root.status),
        (SpanKind::Server, SpanStatus::Error)
    );
    assert_eq!((root.segment, root.service.as_deref()), (true, None));
    for (key, value) in [
        (SAMPLE_RATE, Some(AttrValue::Float(0.25))),
        ("sentry.release", s("shop@1")),
        ("sentry.environment", s("prod")),
        ("sentry.status", s("not_found")),
        ("sentry.origin", s("auto.http")),
        ("sentry.source", s("route")),
        ("http.route", s("/cart")),
        ("tags.region", s("eu")),
        ("tags.n", Some(AttrValue::Int(3))),
        ("measurements.lcp", Some(AttrValue::Float(1.5))),
        ("user.id", s("u1")),
        ("user.email", s("a@b.c")),
        ("user.name", s("ann")),
        ("client.address", s("10.0.0.1")),
        ("url.full", s("https://shop/cart")),
        ("http.request.method", s("GET")),
        ("sentry.sdk.name", s("sentry.python")),
        ("sentry.sdk.version", s("2.0")),
        ("os.name", s("Linux")),
        ("os.nested", s(r#"{"a":1}"#)),
    ] {
        assert_eq!(attr(root, key), value.as_ref(), "{key}");
    }
    let child = &out.spans[1];
    assert_eq!(child.trace_id, root.trace_id);
    assert_eq!(child.parent_span_id, Some(root.span_id));
    assert_eq!(
        (child.name.as_str(), child.op.as_deref()),
        ("SELECT 1", Some("db"))
    );
    assert_eq!(
        (child.kind, child.status, child.segment),
        (SpanKind::Client, SpanStatus::Ok, false)
    );
    for (key, value) in [
        (SAMPLE_RATE, Some(AttrValue::Float(0.25))),
        ("sentry.release", s("shop@1")),
        ("sentry.environment", s("prod")),
        ("sentry.status", s("ok")),
        ("sentry.origin", s("auto.db")),
        ("sentry.exclusive_time", Some(AttrValue::Float(12.5))),
        ("db.rows", Some(AttrValue::Int(2))),
        ("measurements.m", Some(AttrValue::Int(4))),
        ("tags.shard", s("b")),
        ("tags.region", None),
        ("user.id", None),
        ("os.name", None),
    ] {
        assert_eq!(attr(child, key), value.as_ref(), "{key}");
    }
}

#[test]
fn tags_may_be_an_array_of_pairs() {
    let mut tx = full_transaction();
    tx["tags"] = json!([["region", "eu"], ["n", 3], [1, "no key"], ["alone"], "x"]);
    let out = run(transaction, &tx);
    let root = &out.spans[0];
    assert_eq!(attr(root, "tags.region"), s("eu").as_ref());
    assert_eq!(attr(root, "tags.n"), Some(&AttrValue::Int(3)));
    assert_eq!(attr(root, DROPPED_ATTRIBUTES), Some(&AttrValue::Int(3)));
    let many: Vec<_> = (0..MAX_ATTRIBUTES + 2)
        .map(|i| json!([format!("k{i}"), i]))
        .collect();
    let one = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "timestamp": 2, "tags": many});
    let sp = &run(span, &one).spans[0];
    assert_eq!(attr(sp, "tags.k0"), Some(&AttrValue::Int(0)));
    assert_eq!(attr(sp, DROPPED_ATTRIBUTES), Some(&AttrValue::Int(2)));
}

#[test]
fn a_minimal_transaction_has_defaults() {
    let tx = json!({
        "start_timestamp": 1.0, "timestamp": 2.0,
        "contexts": {"trace": {"trace_id": TRACE_HEX, "span_id": ROOT_HEX}},
        "spans": [{"span_id": CHILD_HEX, "start_timestamp": 1.0, "timestamp": 1.5, "op": "db"}]
    });
    let out = run(transaction, &tx);
    assert_eq!((out.spans.len(), out.invalid), (2, 0));
    let root = &out.spans[0];
    assert_eq!((root.name.as_str(), root.op.as_deref()), ("", None));
    assert_eq!(
        (root.kind, root.status, root.parent_span_id),
        (SpanKind::Unspecified, SpanStatus::Unset, None)
    );
    assert_eq!(root.attributes, []);
    let child = &out.spans[1];
    assert_eq!(
        child.name, "db",
        "a child without a description is named by its op"
    );
    assert_eq!(child.parent_span_id, None);
    assert_eq!(child.attributes, []);
}

#[test]
fn statuses_map_as_sentry_names_them() {
    for (status, want) in [
        (json!("ok"), SpanStatus::Ok),
        (json!("unknown"), SpanStatus::Unset),
        (json!("cancelled"), SpanStatus::Unset),
        (json!("deadline_exceeded"), SpanStatus::Error),
        (json!(null), SpanStatus::Unset),
        (json!(3), SpanStatus::Unset),
    ] {
        let one = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "timestamp": 2, "status": status});
        assert_eq!(run(span, &one).spans[0].status, want, "{status}");
        let v2 = json!({"items": [{"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "end_timestamp": 2, "status": status}]});
        assert_eq!(run(container, &v2).spans[0].status, want, "v2 {status}");
    }
    let v2 = json!({"items": [{"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "end_timestamp": 2, "status": "error"}]});
    assert_eq!(run(container, &v2).spans[0].status, SpanStatus::Error);
}

#[test]
fn a_single_span_maps_each_field() {
    let full = json!({
        "trace_id": TRACE_HEX, "span_id": ROOT_HEX, "parent_span_id": CHILD_HEX,
        "start_timestamp": 1.0, "timestamp": 3.0, "description": "INP", "op": "ui.inp",
        "status": "ok", "origin": "auto.ui", "segment_id": ROOT_HEX, "exclusive_time": 2,
        "data": {"otel.kind": "internal", "a": "b"}, "measurements": {"inp": {"value": 80, "unit": "millisecond"}}
    });
    let out = run(span, &full);
    let sp = &out.spans[0];
    assert_eq!(sp.parent_span_id, span_id(CHILD_HEX));
    assert_eq!(
        (sp.name.as_str(), sp.op.as_deref()),
        ("INP", Some("ui.inp"))
    );
    assert_eq!(
        (sp.kind, sp.status, sp.segment),
        (SpanKind::Internal, SpanStatus::Ok, true)
    );
    assert_eq!((sp.end, sp.duration), (3_000_000_000, 2_000_000_000));
    assert_eq!(sp.source, SpanSource::SpanV1);
    for (key, value) in [
        ("sentry.origin", s("auto.ui")),
        ("sentry.segment.id", s(ROOT_HEX)),
        ("sentry.exclusive_time", Some(AttrValue::Int(2))),
        ("sentry.status", s("ok")),
        ("a", s("b")),
        ("measurements.inp", Some(AttrValue::Int(80))),
    ] {
        assert_eq!(attr(sp, key), value.as_ref(), "{key}");
    }
    let minimal = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1.0, "timestamp": 1.0});
    let out = run(span, &minimal);
    let sp = &out.spans[0];
    assert_eq!(
        (sp.name.as_str(), sp.op.as_deref(), sp.segment),
        ("", None, false)
    );
    assert_eq!(sp.attributes, []);
}

#[test]
fn a_single_span_is_a_segment_by_its_flag_or_its_segment_id() {
    let base = || json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "timestamp": 2});
    for (field, value, want) in [
        ("is_segment", json!(true), true),
        ("is_segment", json!(false), false),
        ("segment_id", json!(ROOT_HEX), true),
        ("segment_id", json!(CHILD_HEX), false),
    ] {
        let mut sp = base();
        sp[field] = value;
        assert_eq!(run(span, &sp).spans[0].segment, want, "{field}");
    }
    let mut sp = base();
    sp["is_segment"] = json!(false);
    sp["segment_id"] = json!(ROOT_HEX);
    assert!(!run(span, &sp).spans[0].segment, "the flag wins");
}

#[test]
fn a_v2_span_maps_each_field() {
    let full = json!({"version": 2, "ingest_settings": {"x": 1}, "items": [{
        "trace_id": TRACE_HEX, "span_id": ROOT_HEX, "parent_span_id": CHILD_HEX,
        "start_timestamp": 1.0, "end_timestamp": 1.25, "name": "GET /", "status": "ok", "is_segment": true,
        "attributes": {
            "sentry.op": {"value": "http.server", "type": "string"},
            "otel.kind": {"value": "SERVER", "type": "string"},
            "size": {"value": 12, "type": "integer", "unit": "byte"},
            "ratio": {"value": 0.5, "type": "double"},
            "ok": {"value": true, "type": "boolean"},
            "bare": "x"
        }
    }]});
    let out = run(container, &full);
    assert_eq!((out.spans.len(), out.invalid), (1, 0));
    let sp = &out.spans[0];
    assert_eq!(sp.parent_span_id, span_id(CHILD_HEX));
    assert_eq!(
        (sp.name.as_str(), sp.op.as_deref()),
        ("GET /", Some("http.server"))
    );
    assert_eq!(
        (sp.kind, sp.status, sp.segment),
        (SpanKind::Server, SpanStatus::Ok, true)
    );
    assert_eq!(sp.duration, 250_000_000);
    for (key, value) in [
        ("size", Some(AttrValue::Int(12))),
        ("size.unit", s("byte")),
        ("ratio", Some(AttrValue::Float(0.5))),
        ("ok", Some(AttrValue::Bool(true))),
        ("bare", s("x")),
        ("sentry.op", s("http.server")),
    ] {
        assert_eq!(attr(sp, key), value.as_ref(), "{key}");
    }
    let minimal = json!({"items": [{"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1.0, "end_timestamp": 1.0}]});
    let out = run(container, &minimal);
    let sp = &out.spans[0];
    assert_eq!((sp.name.as_str(), sp.op.as_deref()), ("", None));
    assert_eq!(
        (sp.kind, sp.status, sp.segment),
        (SpanKind::Unspecified, SpanStatus::Unset, false)
    );
    assert_eq!(sp.attributes, []);
}

#[test]
fn a_span_container_is_told_by_its_content_type() {
    let v2 = json!({"version": 2, "items": [{"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "end_timestamp": 2}]}).to_string();
    for (content_type, spans) in [
        (Some(SPAN_V2), 1),
        (
            Some("Application/VND.sentry.items.span.v2+json; charset=utf-8"),
            1,
        ),
        (Some("application/json"), 0),
        (None, 0),
    ] {
        let item = Item {
            kind: ItemKind::Span,
            content_type: content_type.map(Cow::Borrowed),
            item_count: None,
            payload: v2.as_bytes(),
        };
        let mut out = Batch::new();
        parse(&item, &CX, &mut out);
        assert_eq!(out.spans.len(), spans, "{content_type:?}");
        assert_eq!(
            out.invalid,
            1 - spans as u64,
            "read as a single span, it is invalid"
        );
    }
    let item = Item {
        kind: ItemKind::Event,
        content_type: None,
        item_count: None,
        payload: v2.as_bytes(),
    };
    let mut out = Batch::new();
    parse(&item, &CX, &mut out);
    assert_eq!(
        (out.spans.len(), out.invalid, out.room()),
        (0, 0, FIXED - SCRATCH)
    );
}

#[test]
fn a_bad_span_is_dropped_and_its_neighbours_kept() {
    let good = json!({"span_id": CHILD_HEX, "start_timestamp": 1, "timestamp": 2});
    let mut tx = full_transaction();
    tx["spans"] = json!([good, {"span_id": "nope", "start_timestamp": 1, "timestamp": 2}, {"span_id": CHILD_HEX, "start_timestamp": 2, "timestamp": 1}, 7, good]);
    let out = run(transaction, &tx);
    assert_eq!((out.spans.len(), out.invalid), (3, 3));
    let item = |trace| json!({"trace_id": trace, "span_id": ROOT_HEX, "start_timestamp": 1, "end_timestamp": 2});
    let v2 = json!({"items": [item(TRACE_HEX), item("0".repeat(32).as_str()), item(TRACE_HEX)]});
    let out = run(container, &v2);
    assert_eq!((out.spans.len(), out.invalid), (2, 1));
}

#[test]
fn a_transaction_with_a_bad_root_drops_its_children() {
    let mut tx = full_transaction();
    tx["contexts"]["trace"]["span_id"] = json!("zz");
    let out = run(transaction, &tx);
    assert_eq!((out.spans.len(), out.invalid), (0, 2));
    for bad in [
        json!({"spans": []}),
        json!([1]),
        json!({"start_timestamp": "never"}),
    ] {
        let out = run(transaction, &bad);
        assert_eq!((out.spans.len(), out.invalid), (0, 1), "{bad}");
    }
    let mut tx = full_transaction();
    tx["spans"] = json!({"not": "an array"});
    assert_eq!(run(transaction, &tx).spans.len(), 1);
}

#[test]
fn children_past_the_limit_are_too_large() {
    let child = json!({"span_id": CHILD_HEX, "start_timestamp": 1, "timestamp": 2});
    let mut tx = full_transaction();
    tx["spans"] = Value::Array(vec![child; MAX_CHILDREN + 5]);
    let out = run(transaction, &tx);
    assert_eq!((out.spans.len(), out.too_large), (MAX_CHILDREN + 1, 5));
}

#[test]
fn a_container_that_breaks_a_rule_is_dropped_whole() {
    let item = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "end_timestamp": 2});
    let ok = json!({"version": 2, "items": [item]});
    assert_eq!(run(container, &ok).spans.len(), 1);
    let many = json!({"items": vec![item.clone(); MAX_CONTAINER_SPANS + 1]});
    let out = run(container, &many);
    assert_eq!(
        (out.spans.len(), out.invalid, out.heap()),
        (0, MAX_CONTAINER_SPANS as u64 + 1, 0)
    );
    let bad_item = json!({"items": [item, {"span_id": 1}, item]});
    assert_eq!(
        run(container, &bad_item).spans.len(),
        2,
        "one bad span is not a bad container"
    );
    for (bad, invalid) in [
        (json!({"version": 1, "items": [item, item]}), 2),
        (json!({"version": "2", "items": [item]}), 1),
        (json!({"items": 3}), 1),
        (json!({"version": 2}), 1),
        (json!({}), 1),
        (json!([item]), 1),
    ] {
        let out = run(container, &bad);
        assert_eq!((out.spans.len(), out.invalid), (0, invalid), "{bad}");
    }
    let mut out = Batch::new();
    let cut = ok.to_string();
    container(&cut.as_bytes()[..cut.len() - 1], &CX, &mut out);
    assert_eq!((out.spans.len(), out.invalid), (0, 1));
    container(&vec![b' '; MAX_CONTAINER + 1], &CX, &mut out);
    assert_eq!(
        (out.too_large, out.room()),
        (1, charge(cut.len() - 1) - SCRATCH)
    );
}

#[test]
fn spans_past_the_room_of_their_items_are_too_large() {
    // An array of small numbers costs far more as attribute values than as
    // bytes; the batch keeps spans only while they fit what the item
    // granted.
    let numbers = vec![json!(1); 8000];
    let one = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "end_timestamp": 2, "attributes": {"k": numbers}});
    let v2 = json!({"items": vec![one; 200]});
    let out = run(container, &v2);
    assert!(!out.spans.is_empty() && out.too_large > 0);
    assert_eq!(out.spans.len() as u64 + out.too_large, 200);
    // Each span is alike, so the batch kept as many as the room of the
    // item holds and not one more.
    assert_eq!(out.room(), charge(v2.to_string().len()) - SCRATCH);
    let each = heap(&out.spans[0]);
    assert_eq!(out.heap(), each * out.spans.len());
    assert!(out.heap() + each > out.room());
}

#[test]
fn a_lone_surrogate_is_kept_as_a_replacement_char() {
    let one = format!(
        r#"{{"trace_id":"{TRACE_HEX}","span_id":"{ROOT_HEX}","start_timestamp":1,"timestamp":2,"description":"caf\ud83d","data":{{"a":1,"k\ud83d":"emoji \ud83d","c":3}}}}"#
    );
    let mut out = Batch::new();
    span(one.as_bytes(), &CX, &mut out);
    let sp = &out.spans[0];
    assert_eq!(sp.name, "caf\u{fffd}");
    assert_eq!(attr(sp, "k\u{fffd}"), s("emoji \u{fffd}").as_ref());
    assert_eq!(attr(sp, "c"), Some(&AttrValue::Int(3)));
    let v2 = format!(
        r#"{{"items":[{{"trace_id":"{TRACE_HEX}","span_id":"{ROOT_HEX}","name":"n","start_timestamp":1,"end_timestamp":2,"attributes":{{"k\ud83d":{{"type":"integer","value":2}},"c":{{"type":"integer","value":3}}}}}}]}}"#
    );
    let mut out = Batch::new();
    container(v2.as_bytes(), &CX, &mut out);
    let sp = &out.spans[0];
    assert_eq!(attr(sp, "k\u{fffd}"), Some(&AttrValue::Int(2)));
    assert_eq!(attr(sp, "c"), Some(&AttrValue::Int(3)));
}

#[test]
fn keys_davy_writes_itself_are_not_taken_from_a_client() {
    let one = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "timestamp": 2,
        "data": {"davy.truncated": "no", "davy.dropped_attributes": "none", "events": "mine", "sentry.sample_rate": -5, "ok": 1}});
    let sp = &run(span, &one).spans[0];
    let keys: Vec<_> = sp.attributes.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["ok", DROPPED_ATTRIBUTES]);
    assert_eq!(attr(sp, DROPPED_ATTRIBUTES), Some(&AttrValue::Int(4)));
    let rated = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "timestamp": 2, "data": {"sentry.sample_rate": 0.25}});
    let sp = &run(span, &rated).spans[0];
    assert_eq!(attr(sp, SAMPLE_RATE), Some(&AttrValue::Float(0.25)));
}

#[test]
fn huge_strings_are_cut_and_huge_objects_counted() {
    let long = "x".repeat(MAX_TEXT * 4);
    let fields: serde_json::Map<_, _> = (0..MAX_ATTRIBUTES + 10)
        .map(|i| (format!("k{i}"), json!(i)))
        .collect();
    let one = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "timestamp": 2, "description": long, "origin": long, "data": fields});
    let sp = &run(span, &one).spans[0];
    assert_eq!(sp.name.len(), MAX_NAME);
    assert_eq!(attr(sp, TRUNCATED), Some(&AttrValue::Bool(true)));
    assert!(matches!(attr(sp, "sentry.origin"), Some(AttrValue::Str(o)) if o.len() == MAX_TEXT));
    let dropped = sp
        .attributes
        .iter()
        .filter(|(k, _)| k.starts_with('k'))
        .count();
    assert_eq!(dropped, MAX_ATTRIBUTES - 1);
    assert_eq!(attr(sp, DROPPED_ATTRIBUTES), Some(&AttrValue::Int(11)));
}

#[test]
fn an_array_heavier_than_a_span_may_hold_is_dropped_unbuilt() {
    let ints = |n: usize| json!(vec![1; n]);
    let data = json!({"light": ints(100), "heavy": ints(MAX_ATTRIBUTE_BYTES / 8 + 1), "empty": vec![""; 100], "mixed": [1, null]});
    let one = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "timestamp": 2, "data": data});
    let sp = &run(span, &one).spans[0];
    assert!(matches!(attr(sp, "light"), Some(AttrValue::Array(a)) if a.len() == 100));
    assert_eq!(attr(sp, "heavy"), None);
    assert_eq!(attr(sp, DROPPED_ATTRIBUTES), Some(&AttrValue::Int(1)));
    assert!(matches!(attr(sp, "empty"), Some(AttrValue::Array(a)) if a.len() == 100));
    assert_eq!(attr(sp, "mixed"), s("[1,null]").as_ref());
    let twice = r#"{"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7","start_timestamp":1,"timestamp":2,"origin":"a","data":{"sentry.origin":[HEAVY]}}"#;
    let twice = twice.replace("HEAVY", &vec!["1"; MAX_ATTRIBUTE_BYTES / 8 + 1].join(","));
    let mut out = Batch::new();
    span(twice.as_bytes(), &CX, &mut out);
    assert_eq!(
        attr(&out.spans[0], DROPPED_ATTRIBUTES),
        None,
        "a key that is there already is not dropped"
    );
}

#[test]
fn serde_jsons_private_key_is_an_ordinary_attribute() {
    let key = "$serde_json::private::RawValue";
    let nested = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let one = json!({"trace_id": TRACE_HEX, "span_id": ROOT_HEX, "start_timestamp": 1, "timestamp": 2, "data": {key: nested}});
    let out = run(span, &one);
    assert_eq!(attr(&out.spans[0], key), s(&nested).as_ref());
}
