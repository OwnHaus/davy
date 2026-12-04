//! Spans past a project's span quota or spike rate: refused unread with
//! `429`, counted as Sentry counts them, a transaction once under
//! `transaction` and its root and children under `span`.

use super::*;
use crate::{
    quota::{Settings, SpanQuota, Spike},
    time,
    usage::{Count, Signal},
};

/// A transaction that ended now, of its root and `children` spans.
fn transaction_of(children: usize) -> (Value, String) {
    let t = now();
    let spans: Vec<Value> = (1..=children)
        .map(|i| json!({"span_id": format!("{i:016x}"), "parent_span_id": ROOT, "start_timestamp": t - 0.5, "timestamp": t}))
        .collect();
    let tx = json!({
        "type": "transaction", "transaction": "GET /cart",
        "start_timestamp": t - 1.0, "timestamp": t,
        "contexts": {"trace": {"trace_id": TRACE, "span_id": ROOT}},
        "spans": spans
    });
    (json!({"type": "transaction"}), tx.to_string())
}

/// Gives project `a` (id 1) `settings`, out of reach of midnight UTC,
/// which would reset its count.
async fn set(t: &Traced, settings: Settings) {
    crate::test_support::away_from_midnight().await;
    let gate = t.s.usage.gate();
    gate.load(HashMap::from([(1, settings)]), time::now_ns());
}

/// Project `a` with a span quota of one span, used up.
async fn over_span_quota(t: &Traced) {
    let quota = Settings {
        spans: SpanQuota::Count(1),
        ..Settings::default()
    };
    set(t, quota).await;
    let gate = t.s.usage.gate();
    gate.used(1, Signal::Spans, Count::new(1, 1), time::now_ns());
}

/// Davy's own rate limit entries, the wait of each as `S` once checked
/// against `Retry-After`, which counts down to midnight UTC, at most 5 min.
fn own_entries(r: &Reply) -> String {
    let retry: u64 = retry_after(r).parse().unwrap();
    assert!((1..=300).contains(&retry), "{retry}");
    let limits = r.headers["x-sentry-rate-limits"].to_str().unwrap();
    let own = limits.strip_prefix(&format!("{TRACE_RATE}, ")).unwrap();
    own.replace(&format!("{retry}:"), "S:")
}

#[tokio::test]
async fn past_the_span_quota_a_transaction_counts_1_and_n_plus_1() {
    let t = traced(100);
    over_span_quota(&t).await;
    let body = envelope(&[transaction_of(3), single(), container(4, 0)]);
    let r = t.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 429);
    assert_eq!(own_entries(&r), "S:transaction;span:project:davy_quota");
    holds_back_spans(&r, retry_after(&r).parse().unwrap());
    assert_eq!(
        refused(&t.s),
        [("davy_quota", "span", 9), ("davy_quota", "transaction", 1)],
        "the transaction counts its root and 3 children, the container its 4 spans"
    );
    assert!(t.inbox.try_recv().is_none());
    assert!(whole(&t));
}

#[tokio::test]
async fn past_the_span_quota_an_error_beside_spans_is_taken() {
    let t = traced(100);
    over_span_quota(&t).await;
    let both = post(ENVELOPE, &[], envelope(&[error(), transaction_of(2)]));
    let (r, ()) = tokio::join!(t.s.send(both), store_one(&t.s));
    assert_eq!(r.status, 200, "the error is taken");
    let limits = r.headers["x-sentry-rate-limits"].to_str().unwrap();
    let own = limits.strip_prefix(&format!("{TRACE_RATE}, ")).unwrap();
    let (secs, entry) = own.split_once(':').unwrap();
    assert_eq!(entry, "transaction;span:project:davy_quota");
    assert!((1..=300).contains(&secs.parse::<u64>().unwrap()), "{secs}");
    assert_eq!(
        refused(&t.s),
        [("davy_quota", "span", 3), ("davy_quota", "transaction", 1)]
    );
}

#[tokio::test]
async fn past_the_span_quota_otlp_is_resource_exhausted_and_counts_a_request() {
    let t = traced(100);
    over_span_quota(&t).await;
    let r = t.s.send(traces(JSON, "{\"resourceSpans\":[]}")).await;
    assert_eq!((r.status, r.content_type()), (429, JSON));
    let status: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(status["code"], 8, "RESOURCE_EXHAUSTED");
    assert_eq!(status["message"], "over the project's daily quota");
    assert_eq!(own_entries(&r), "S:transaction;span:project:davy_quota");
    let flush = t.s.usage.gate().take();
    let requests: Vec<_> = (flush.requests.iter())
        .map(|r| (r.project, r.reason, r.quantity))
        .collect();
    assert_eq!(requests, [(1, "davy_quota", 1)]);
    assert_eq!(flush.refused, []);
    assert!(t.inbox.try_recv().is_none());
}

#[tokio::test]
async fn the_default_span_quota_holds() {
    let t = traced(100);
    crate::test_support::away_from_midnight().await;
    t.s.usage.gate().set_span_default(Some(3));
    let one = || post(ENVELOPE, &[], envelope(&[transaction_of(2)]));
    assert_eq!(t.s.send(one()).await.status, 200);
    assert_eq!(t.inbox.try_recv().unwrap().spans.len(), 3);
    let r = t.s.send(one()).await;
    assert_eq!(r.status, 429);
    assert_eq!(own_entries(&r), "S:transaction;span:project:davy_quota");
    assert_eq!(
        refused(&t.s),
        [("davy_quota", "span", 3), ("davy_quota", "transaction", 1)]
    );
    let other = post(
        "/api/2/envelope/?sentry_key=key-b",
        &[],
        envelope(&[transaction_of(2)]),
    );
    assert_eq!(
        t.s.send(other).await.status,
        200,
        "another project is taken"
    );
}

#[tokio::test]
async fn past_the_span_spike_rate_spans_wait_for_the_bucket() {
    let t = traced(100);
    let rate = Settings {
        spike_spans: Spike::Rate(1),
        ..Settings::default()
    };
    set(&t, rate).await;
    let burst = post(ENVELOPE, &[], envelope(&[container(11, 0)]));
    assert_eq!(
        t.s.send(burst).await.status,
        200,
        "a burst of 10 s is taken"
    );
    let r = t.s.send(post(ENVELOPE, &[], envelope(&[single()]))).await;
    assert_eq!(r.status, 429);
    assert_eq!(own_entries(&r), "S:transaction;span:project:davy_spike");
    assert_eq!(refused(&t.s), [("davy_spike", "span", 1)]);
    let both = post(ENVELOPE, &[], envelope(&[error(), single()]));
    let (r, ()) = tokio::join!(t.s.send(both), store_one(&t.s));
    assert_eq!(r.status, 200);
    assert_eq!(
        r.headers["x-sentry-rate-limits"], TRACE_RATE,
        "a spike rate is not told on a 200"
    );
}

#[tokio::test]
async fn past_both_quotas_an_error_and_a_transaction_answer_429() {
    let t = traced(100);
    let quotas = Settings {
        errors: Some(1),
        spans: SpanQuota::Count(1),
        ..Settings::default()
    };
    set(&t, quotas).await;
    let gate = t.s.usage.gate();
    gate.used(1, Signal::Errors, Count::new(1, 1), time::now_ns());
    gate.used(1, Signal::Spans, Count::new(1, 1), time::now_ns());
    let both = post(ENVELOPE, &[], envelope(&[error(), transaction_of(2)]));
    let r = t.s.send(both).await;
    assert_eq!(r.status, 429, "nothing was taken");
    assert_eq!(
        own_entries(&r),
        "S:error:project:davy_quota, S:transaction;span:project:davy_quota"
    );
    assert_eq!(
        refused(&t.s),
        [
            ("davy_quota", "error", 1),
            ("davy_quota", "span", 3),
            ("davy_quota", "transaction", 1)
        ]
    );
    assert!(t.s.error_inbox.try_recv().is_err());
    assert!(t.inbox.try_recv().is_none());
}

#[tokio::test]
async fn an_error_past_its_quota_waits_for_the_quota_not_a_span_spike() {
    let t = traced(100);
    let settings = Settings {
        errors: Some(1),
        spike_spans: Spike::Rate(1),
        ..Settings::default()
    };
    set(&t, settings).await;
    let gate = t.s.usage.gate();
    gate.used(1, Signal::Errors, Count::new(1, 1), time::now_ns());
    let burst = post(ENVELOPE, &[], envelope(&[container(11, 0)]));
    assert_eq!(t.s.send(burst).await.status, 200);
    let spans = t.s.send(post(ENVELOPE, &[], envelope(&[single()]))).await;
    let span_wait: u64 = retry_after(&spans).parse().unwrap();
    assert!(
        span_wait < 5,
        "the span bucket refills in seconds: {span_wait}"
    );
    let r = t.s.send(post(ENVELOPE, &[], envelope(&[error()]))).await;
    assert_eq!(r.status, 429);
    let retry: u64 = retry_after(&r).parse().unwrap();
    assert!((5..=300).contains(&retry), "until midnight UTC: {retry}");
    assert_eq!(r.body, b"over the project's daily quota");
}

#[tokio::test]
async fn past_the_error_quota_store_takes_a_transaction_and_refuses_an_error() {
    let t = traced(100);
    set(
        &t,
        Settings {
            errors: Some(1),
            ..Settings::default()
        },
    )
    .await;
    let gate = t.s.usage.gate();
    gate.used(1, Signal::Errors, Count::new(1, 1), time::now_ns());
    let store = "/api/1/store/?sentry_key=key-a";
    let r = t.s.send(post(store, &[], transaction_of(2).1)).await;
    assert_eq!(r.status, 200, "the span quota has room");
    assert_eq!(t.inbox.try_recv().unwrap().spans.len(), 3);
    let r = t.s.send(post(store, &[], error().1)).await;
    assert_eq!(r.status, 429);
    assert_eq!(own_entries(&r), "S:error:project:davy_quota");
    assert_eq!(refused(&t.s), [("davy_quota", "error", 1)]);
    assert!(t.s.error_inbox.try_recv().is_err());
}
