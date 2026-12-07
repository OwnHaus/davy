//! The Sentry adapters on the older and the other-language shapes
//! `e2e/capture-traces.mjs` captured: the transaction of `@sentry/node` 7
//! and the v2 container sentry-python 3 streams by default.

use super::{sentry::parse, *};
use crate::{envelope::Envelope, test_support::fixture};

/// The spans of every item of a captured envelope, its header's sample
/// rate read as ingest reads it.
fn envelope(path: &str) -> Batch {
    let body = fixture(path);
    let e = Envelope::parse(&body).unwrap();
    let cx = sentry::Context {
        project_id: 7,
        sample_rate: e.header.sample_rate,
    };
    let mut out = Batch::new();
    for item in &e.items {
        parse(item, &cx, &mut out);
    }
    out
}

fn attr<'a>(span: &'a Span, key: &str) -> Option<&'a AttrValue> {
    span.attributes
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn find<'a>(out: &'a Batch, name: &str) -> &'a Span {
    out.spans.iter().find(|s| s.name == name).unwrap()
}

fn text(v: &str) -> AttrValue {
    AttrValue::Str(v.into())
}

#[test]
fn a_captured_node_7_transaction_is_its_root_and_children() {
    let out = envelope("sentry-node-7-transaction/1.body");
    assert_eq!((out.spans.len(), out.invalid, out.too_large), (3, 0, 0));
    let root = find(&out, "POST /checkout");
    assert_eq!(hex(&root.trace_id), "4a2f186d90f54cf3a6456f534bc46573");
    assert_eq!(hex(&root.span_id), "ab88ba1ca3ead184");
    assert_eq!((root.parent_span_id, root.segment), (None, true));
    assert_eq!(
        (root.status, root.source),
        (SpanStatus::Error, SpanSource::Transaction)
    );
    assert_eq!(root.op.as_deref(), Some("http.server"));
    for (key, value) in [
        (SAMPLE_RATE, AttrValue::Float(1.0)),
        ("sentry.release", text("shop@2.4.0")),
        ("sentry.status", text("internal_error")),
        ("http.response.status_code", AttrValue::Int(502)),
        ("tags.region", text("eu-1")),
        ("measurements.cart.items", AttrValue::Int(3)),
        ("user.id", text("u-17")),
        ("sentry.sdk.version", text("7.107.0")),
    ] {
        assert_eq!(attr(root, key), Some(&value), "{key}");
    }
    let db = find(&out, "SELECT * FROM carts WHERE id = ?");
    assert_eq!(db.parent_span_id, Some(root.span_id));
    // @sentry/node 7 sends no status for a child span that set none.
    assert_eq!((db.status, db.segment), (SpanStatus::Unset, false));
    assert_eq!(attr(db, "db.system"), Some(&text("postgresql")));
    let pay = find(&out, "POST https://pay.example/charge");
    assert_eq!(
        (pay.status, pay.op.as_deref()),
        (SpanStatus::Error, Some("http.client"))
    );
    assert_eq!(attr(pay, "retry"), Some(&AttrValue::Bool(true)));
}

#[test]
fn a_captured_python_container_is_its_spans() {
    let out = envelope("sentry-python-3-spans-v2/1.body");
    assert_eq!((out.spans.len(), out.invalid, out.too_large), (3, 0, 0));
    assert!(out.spans.iter().all(|s| s.source == SpanSource::SpanV2));
    let root = find(&out, "POST /checkout");
    assert_eq!(hex(&root.trace_id), "6030c10daff140368883b9b7a1b001f0");
    assert_eq!(hex(&root.span_id), "be9775047b8cdb7a");
    assert_eq!((root.segment, root.status), (true, SpanStatus::Error));
    assert_eq!(root.op.as_deref(), Some("http.server"));
    assert_eq!(attr(root, SAMPLE_RATE), Some(&AttrValue::Float(1.0)));
    assert_eq!(attr(root, "sentry.sdk.name"), Some(&text("sentry.python")));
    let db = find(&out, "SELECT * FROM carts WHERE id = ?");
    assert_eq!((db.segment, db.status), (false, SpanStatus::Ok));
    assert_eq!(db.parent_span_id, Some(root.span_id));
    assert_eq!(attr(db, "db.rows"), Some(&AttrValue::Int(3)));
    let pay = find(&out, "POST https://pay.example/charge");
    assert_eq!(pay.status, SpanStatus::Error);
    let tags = AttrValue::Array(vec![text("pay"), text("eu")]);
    assert_eq!(attr(pay, "tags"), Some(&tags));
}
