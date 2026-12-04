//! The span routes' back-off, refusals and scrubbing, read as a client
//! reads them: a Sentry SDK's rate limits, an OTLP exporter's status.

use super::*;
use crate::{
    logs::otlp::Encoding,
    traces::{self, otlp},
};
use futures::StreamExt;
use opentelemetry_proto::tonic::{
    common::v1::{AnyValue, KeyValue, any_value},
    trace::v1::span::{Event, Link},
};
use std::{collections::HashMap, io::Write};

/// The seconds each category is held back by `X-Sentry-Rate-Limits`, read
/// as Sentry SDKs read it (`updateRateLimits` in `@sentry/core`): entries
/// split on `,`, each `seconds:categories:scope:reason`, the categories
/// split on `;`, and an entry of no category holding back all of them,
/// under `all`.
fn held_back(r: &Reply) -> HashMap<String, u64> {
    let header = r.headers["x-sentry-rate-limits"].to_str().unwrap();
    let mut held = HashMap::new();
    for entry in header.split(',') {
        let mut parts = entry.trim().splitn(5, ':');
        let secs: u64 = parts.next().unwrap().parse().unwrap();
        let categories = parts.next().unwrap_or("");
        let categories: Vec<&str> = if categories.is_empty() {
            vec!["all"]
        } else {
            categories.split(';').collect()
        };
        for category in categories {
            let held = held.entry(category.to_owned()).or_insert(0);
            *held = (*held).max(secs);
        }
    }
    held
}

/// Asserts the answer holds back transactions and spans for `secs`, and
/// never errors or everything: SDKs read `Retry-After` only without the
/// header, so it must not hold back what Davy still takes.
fn holds_back_spans(r: &Reply, secs: u64) {
    let held = held_back(r);
    assert_eq!(held.get("transaction"), Some(&secs), "{held:?}");
    assert_eq!(held.get("span"), Some(&secs), "{held:?}");
    for kept in ["all", "error", "default", "log_item", "session", "monitor"] {
        assert!(!held.contains_key(kept), "{kept} held back: {held:?}");
    }
}

fn retry_after(r: &Reply) -> &str {
    r.headers[header::RETRY_AFTER].to_str().unwrap()
}

/// Stores the next error-queue write, as the writer would.
async fn store_one(s: &Server) {
    loop {
        if let Ok(write) = s.error_inbox.try_recv() {
            drop(write.done.send(Ok(())));
            return;
        }
        tokio::task::yield_now().await;
    }
}

/// [`traced`] with a span budget of `bytes`.
fn traced_with(spans: usize, bytes: usize) -> Traced {
    let floor = Floor::default();
    let (queue, inbox) = TraceQueue::bounded(spans, QUEUE_BYTES, floor.clone());
    let budget = Budget::new(bytes);
    let traces = Traces {
        queue,
        budget: budget.clone(),
    };
    Traced {
        s: server_with(Some(traces)),
        inbox,
        floor,
        budget,
    }
}

fn error() -> (Value, String) {
    (
        json!({"type": "event"}),
        "{\"message\":\"boom\"}".to_owned(),
    )
}

#[tokio::test]
async fn a_spans_only_429_holds_back_spans_and_nothing_else() {
    let t = traced(2);
    let one = || post(ENVELOPE, &[], envelope(&[transaction()]));
    assert_eq!(t.s.send(one()).await.status, 200);
    let r = t.s.send(one()).await;
    assert_eq!(r.status, 429);
    holds_back_spans(&r, 1);
    assert_eq!(retry_after(&r), "1");
    let header = r.headers["x-sentry-rate-limits"].to_str().unwrap();
    assert_eq!(
        header,
        format!("{TRACE_RATE}, 1:transaction;span:organization:davy_busy")
    );

    let both = post(ENVELOPE, &[], envelope(&[error(), transaction()]));
    let (r, ()) = tokio::join!(t.s.send(both), store_one(&t.s));
    assert_eq!(r.status, 200, "the error is taken");
    holds_back_spans(&r, 1);

    assert!(t.floor.read(0, 1 << 40).unwrap());
    let r = t.s.send(one()).await;
    assert_eq!(r.status, 429);
    holds_back_spans(&r, 60);
    assert_eq!(retry_after(&r), "60");
}

#[tokio::test]
async fn a_413_tells_no_client_to_wait() {
    let t = traced(1);
    let r =
        t.s.send(post(ENVELOPE, &[], envelope(&[transaction()])))
            .await;
    assert_eq!(r.status, 413);
    assert_eq!(r.headers["x-sentry-rate-limits"], TRACE_RATE);
    assert!(r.headers.get(header::RETRY_AFTER).is_none());
}

#[tokio::test]
async fn a_stopped_trace_writer_answers_503_and_counts_the_spans() {
    let Traced { s, inbox, .. } = traced(100);
    drop(inbox);
    let r = s
        .send(post(ENVELOPE, &[], envelope(&[transaction()])))
        .await;
    assert_eq!(r.status, 503);
    holds_back_spans(&r, 60);
    assert_eq!(retry_after(&r), "60");
    let r = s.send(traces(PROTOBUF, spans(3).encode_to_vec())).await;
    assert_eq!((r.status, r.content_type()), (503, PROTOBUF));
    assert_eq!(retry_after(&r), "60");

    let both = post(ENVELOPE, &[], envelope(&[error(), transaction()]));
    let (r, ()) = tokio::join!(s.send(both), store_one(&s));
    assert_eq!(r.status, 200, "the error is taken");
    holds_back_spans(&r, 60);
    assert_eq!(
        refused(&s),
        [("davy_busy", "span", 7), ("davy_busy", "transaction", 2)]
    );
}

#[tokio::test]
async fn items_davy_drops_leave_the_spans_refusal_the_answer() {
    let t = traced(2);
    let one = post(ENVELOPE, &[], envelope(&[transaction()]));
    assert_eq!(t.s.send(one).await.status, 200);
    for kind in ["profile", "attachment", "replay_event"] {
        let dropped = (json!({"type": kind}), "{}".to_owned());
        let body = envelope(&[transaction(), dropped]);
        let r = t.s.send(post(ENVELOPE, &[], body)).await;
        assert_eq!(r.status, 429, "{kind}");
    }
    let report = json!({"timestamp": now(), "discarded_events": [
        {"reason": "ratelimit_backoff", "category": "transaction", "quantity": 1}
    ]});
    let report = (json!({"type": "client_report"}), report.to_string());
    let body = post(ENVELOPE, &[], envelope(&[transaction(), report]));
    let (r, ()) = tokio::join!(t.s.send(body), store_one(&t.s));
    assert_eq!(r.status, 429, "a client report rides along");
    holds_back_spans(&r, 1);
}

#[tokio::test]
async fn a_bad_event_beside_spans_counts_them_invalid() {
    let t = traced(100);
    let bad = (json!({"type": "event"}), "{not json".to_owned());
    let r =
        t.s.send(post(ENVELOPE, &[], envelope(&[bad, transaction()])))
            .await;
    assert_eq!(r.status, 400);
    assert_eq!(
        refused(&t.s),
        [
            ("davy_invalid", "span", 1),
            ("davy_invalid", "transaction", 1)
        ],
        "an item refused unread counts as one span"
    );
    assert!(t.inbox.try_recv().is_none());
}

#[tokio::test]
async fn a_transaction_posted_to_store_is_spans() {
    let t = traced(100);
    let store = "/api/1/store/?sentry_key=key-a";
    let (_, tx) = transaction();
    let r = t.s.send(post(store, &[], tx)).await;
    assert_eq!(r.status, 200);
    let batch = t.inbox.try_recv().unwrap();
    assert_eq!((batch.spans.len(), batch.transactions()), (2, 1));
    assert!(t.s.error_inbox.try_recv().is_err(), "not an error");
    assert_eq!(taken(&t.s), 2);

    let (r, ()) = tokio::join!(t.s.send(post(store, &[], error().1)), store_one(&t.s));
    assert_eq!(r.status, 200);
    assert!(t.inbox.try_recv().is_none());

    let Traced { s, inbox, .. } = t;
    drop(inbox);
    let (_, tx) = transaction();
    let r = s.send(post(store, &[], tx)).await;
    assert_eq!(r.status, 503);
    assert_eq!(
        refused(&s),
        [("davy_busy", "span", 2), ("davy_busy", "transaction", 1)]
    );
}

#[tokio::test]
async fn otlp_spans_land_in_the_key_s_project() {
    let t = traced(100);
    let r =
        t.s.send(post(
            "/v1/traces",
            &[
                ("authorization", "Bearer key-b"),
                ("content-type", PROTOBUF),
            ],
            spans(2).encode_to_vec(),
        ))
        .await;
    assert_eq!(r.status, 200);
    let batch = t.inbox.try_recv().unwrap();
    assert!(batch.spans.iter().all(|s| s.project_id == 2));
    let usage: Vec<_> = (t.s.usage.take().into_iter())
        .filter(|r| r.signal.name() == "spans")
        .map(|r| (r.project, r.count.records))
        .collect();
    assert_eq!(usage, [(2, 2)]);
}

#[tokio::test]
async fn gzip_otlp_is_decoded() {
    let t = traced(100);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&spans(3).encode_to_vec()).unwrap();
    let r =
        t.s.send(post(
            "/v1/traces",
            &[
                ("authorization", "Bearer key-a"),
                ("content-type", PROTOBUF),
                ("content-encoding", "gzip"),
            ],
            gz.finish().unwrap(),
        ))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(t.inbox.try_recv().unwrap().spans.len(), 3);
    assert!(whole(&t));
}

#[tokio::test]
async fn otlp_413s_count_what_they_refuse() {
    let over = spans(u64::try_from(MAX_SPANS).unwrap() + 1).encode_to_vec();
    let body = spans(100).encode_to_vec();
    let price = otlp::price(&body, Encoding::Protobuf).unwrap().charge();
    let bytes = traces::charge(body.len()) + 1024;
    assert!(price > bytes, "the walk fits the budget, the spans do not");
    let all = traced(100);
    let r = all.s.send(traces(PROTOBUF, over)).await;
    assert_eq!(r.status, 413);
    assert_eq!(refused(&all.s), [("davy_too_large", "span", 10_001)]);

    let t = traced_with(100, bytes);
    let r = t.s.send(traces(PROTOBUF, body)).await;
    assert_eq!(r.status, 413);
    assert!(r.headers.get(header::RETRY_AFTER).is_none());
    assert_eq!(refused(&t.s), [("davy_too_large", "span", 100)]);

    let walk = spans(1000).encode_to_vec();
    assert!(traces::charge(walk.len()) > bytes);
    let r = t.s.send(traces(PROTOBUF, walk)).await;
    assert_eq!(r.status, 413);
    let requests: Vec<_> = (t.s.usage.gate().take().requests.into_iter())
        .map(|r| (r.reason, r.quantity))
        .collect();
    assert_eq!(
        requests,
        [("davy_too_large", 1)],
        "not priced, so one request"
    );
    assert!(t.inbox.try_recv().is_none());
}

/// A body still arriving holds only the shared budget, so slow clients
/// cannot hold the span budget from those whose spans are read.
#[tokio::test]
async fn a_slow_otlp_body_holds_none_of_the_span_budget() {
    let t = traced(100);
    let body = spans(2).encode_to_vec();
    let (first, rest) = body.split_at(body.len() / 2);
    let (send, last) = tokio::sync::oneshot::channel::<Vec<u8>>();
    let stream = futures::stream::iter([Ok::<_, std::io::Error>(first.to_vec())])
        .chain(futures::stream::once(async { Ok(last.await.unwrap()) }));
    let req = traces(PROTOBUF, Body::from_stream(stream));
    let app = t.s.app.clone();
    let answered = tokio::spawn(async move { app.oneshot(req).await.unwrap().status() });
    while t.s.budget.hold().take(BUDGET).is_ok() {
        tokio::task::yield_now().await;
    }
    assert!(t.budget.hold().take(SPAN_MEMORY).is_ok());
    send.send(rest.to_vec()).unwrap();
    assert_eq!(answered.await.unwrap(), 200);
    assert_eq!(t.inbox.try_recv().unwrap().spans.len(), 2);
    assert!(whole(&t));
}

fn kv(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
        ..KeyValue::default()
    }
}

/// The text of a span's `events` or `links`.
fn list(span: &traces::Span, key: &str) -> String {
    let Some((_, traces::AttrValue::Array(items))) = span.attributes.iter().find(|(k, _)| k == key)
    else {
        panic!("no {key}");
    };
    let texts = items.iter().map(|item| match item {
        traces::AttrValue::Str(text) => text.as_str(),
        other => panic!("{key}: {other:?}"),
    });
    format!("[{}]", texts.collect::<Vec<_>>().join(","))
}

#[tokio::test]
async fn ops_events_and_links_are_scrubbed_on_each_route() {
    let t = traced(100);
    let (header, tx) = transaction();
    let tx = tx.replace("\"op\":\"db\"", "\"op\":\"db from 203.0.113.9\"");
    let r =
        t.s.send(post(ENVELOPE, &[], envelope(&[(header, tx)])))
            .await;
    assert_eq!(r.status, 200);
    let batch = t.inbox.try_recv().unwrap();
    let child = batch.spans.iter().find(|s| !s.segment).unwrap();
    assert_eq!(child.op.as_deref(), Some("db from [Filtered: ip]"));

    let mut span = wire(1, now_ns());
    let nested = KeyValue {
        key: "request".into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::KvlistValue(
                opentelemetry_proto::tonic::common::v1::KeyValueList {
                    values: vec![kv("password", "hunter2")],
                },
            )),
        }),
        ..KeyValue::default()
    };
    span.events = vec![Event {
        name: "login from 203.0.113.9".into(),
        attributes: vec![kv("password", "hunter2"), nested, kv("peer", "203.0.113.9")],
        ..Event::default()
    }];
    span.links = vec![Link {
        trace_id: vec![0x4b; 16],
        span_id: vec![7; 8],
        attributes: vec![kv("authorization", "Bearer abc")],
        ..Link::default()
    }];
    let r =
        t.s.send(traces(PROTOBUF, request(vec![span]).encode_to_vec()))
            .await;
    assert_eq!(r.status, 200);
    let batch = t.inbox.try_recv().unwrap();
    let events = list(&batch.spans[0], "events");
    let links = list(&batch.spans[0], "links");
    for secret in ["hunter2", "203.0.113.9", "Bearer abc"] {
        assert!(!events.contains(secret), "{secret} in {events}");
        assert!(!links.contains(secret), "{secret} in {links}");
    }
    let events: Value = serde_json::from_str(&events).unwrap();
    let event = &events[0];
    assert_eq!(event["name"], "login from [Filtered: ip]");
    assert_eq!(event["attributes"]["password"], "[Filtered: sensitive]");
    assert_eq!(
        event["attributes"]["request"]["password"],
        "[Filtered: sensitive]"
    );
    assert_eq!(event["attributes"]["peer"], "[Filtered: ip]");
}

#[path = "http_traces_keep.rs"]
mod keep;
#[path = "http_traces_quota.rs"]
mod quota;
