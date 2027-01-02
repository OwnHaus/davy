//! Metric points past a quota or a spike rate, judged by drop rules, and
//! scrubbed before their series key, from both sources: OTLP's
//! `/v1/metrics` and Sentry's `trace_metric` items.

use super::super::{
    AT, CONTENT_TYPE, ENVELOPE, envelope, item, metric as sentry_metric, metrics_at, spanned,
};
use super::*;
use crate::{
    drops::{self, By, Key, Live, Spec},
    metrics::{AttrValue, cap::Day},
    quota::{Settings, SpanQuota, Spike},
    time,
    usage::{Count, Signal},
};
use opentelemetry_proto::tonic::{
    common::v1::{AnyValue, KeyValue, any_value},
    resource::v1::Resource,
};
use std::collections::HashMap;

/// The day of [`NOW`], on which OTLP's points are counted.
fn today() -> jiff::civil::Date {
    time::day_of(NOW)
}

/// Gives project `a` (id 1) `settings`, out of reach of midnight UTC,
/// which would reset its count.
async fn set(s: &Server, settings: Settings) {
    crate::test_support::away_from_midnight().await;
    let gate = s.usage.gate();
    gate.load(HashMap::from([(1, settings)]), time::now_ns());
}

/// Project `a` past its metric quota of one point, or its spike rate of
/// one point a second, by `reason`.
async fn over(s: &Server, reason: &str) {
    let settings = match reason {
        "davy_quota" => Settings {
            metrics: SpanQuota::Count(1),
            ..Settings::default()
        },
        _ => Settings {
            spike_metrics: Spike::Rate(1),
            ..Settings::default()
        },
    };
    set(s, settings).await;
    let gate = s.usage.gate();
    gate.used(1, Signal::Metrics, Count::new(100, 1), time::now_ns());
}

/// The requests counted as refused unread, emptying the gate.
fn requests(s: &Server) -> Vec<(&'static str, i64)> {
    let flush = s.usage.gate().take();
    (flush.requests.iter())
        .map(|r| (r.reason, r.quantity))
        .collect()
}

/// The points of `a` counted as received.
fn received(s: &Server) -> Vec<(i64, Count)> {
    (s.usage.take().into_iter())
        .filter(|r| r.signal == Signal::Metrics)
        .map(|r| (r.project, r.count))
        .collect()
}

fn text(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        }),
        ..Default::default()
    }
}

/// A delta sum `name` of one point with `attributes`.
fn delta(name: &str, attributes: Vec<KeyValue>) -> Metric {
    let point = NumberDataPoint {
        attributes,
        ..number(NOW - SECOND, NOW, 1.0)
    };
    sum(name, DELTA, true, point)
}

/// `metrics` under a resource of `attributes`.
fn resourced(attributes: Vec<KeyValue>, metrics: Vec<Metric>) -> ExportMetricsServiceRequest {
    let mut r = request(metrics);
    r.resource_metrics[0].resource = Some(Resource {
        attributes,
        ..Default::default()
    });
    r
}

fn cumulative(value: f64, at: i64) -> Request<Body> {
    let start = NOW - 60 * SECOND;
    let body = request(vec![sum(
        "served",
        CUMULATIVE,
        true,
        number(start, at, value),
    )]);
    metrics_post(JSON, encoded(JSON, &body))
}

/// Past the metric quota or spike rate a request is refused before its
/// body is read: `429` in its own encoding with `Retry-After`, counted
/// as one request refused for its reason, marked refused in its minute,
/// and the next point of each stream is a baseline.
#[tokio::test]
async fn past_the_metric_quota_or_spike_rate_otlp_is_refused_unread() {
    for reason in ["davy_quota", "davy_spike"] {
        let m = metered();
        assert_eq!(m.s.send(cumulative(10.0, NOW)).await.status, 200);
        over(&m.s, reason).await;
        m.clock.store(NOW + 60 * SECOND, Ordering::Relaxed);
        let r = m.s.send(cumulative(25.0, NOW + 60 * SECOND)).await;
        assert_eq!((r.status, r.content_type()), (429, JSON), "{reason}");
        let retry: u64 = r.headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((1..=300).contains(&retry), "{retry}");
        assert_eq!(requests(&m.s), [(reason, 1)]);
        assert_eq!(m.metrics.refusals().drain(i64::MAX).len(), 1);

        set(&m.s, Settings::default()).await;
        m.clock.store(NOW + 120 * SECOND, Ordering::Relaxed);
        assert_eq!(
            m.s.send(cumulative(40.0, NOW + 120 * SECOND)).await.status,
            200
        );
        assert_eq!(
            m.metrics.kept(),
            [],
            "{reason}: a baseline after the refusal"
        );
    }
}

/// Past the metric quota or spike rate an envelope's `trace_metric`
/// items are skipped unparsed: `429`, its rate limits naming
/// `trace_metric`, and each point counted refused under it.
#[tokio::test]
async fn past_the_metric_quota_or_spike_rate_sentry_is_refused() {
    for reason in ["davy_quota", "davy_spike"] {
        let m = super::super::metered();
        over(&m.s, reason).await;
        let body = envelope(&[item(
            2,
            CONTENT_TYPE,
            &[sentry_metric("jobs"), sentry_metric("mails")],
        )]);
        let r = m.s.send(post(ENVELOPE, &[], body)).await;
        assert_eq!(r.status, 429, "{reason}");
        let retry = r.headers["retry-after"].to_str().unwrap().to_owned();
        let limits = r.headers["x-sentry-rate-limits"].to_str().unwrap();
        let own = limits.rsplit(", ").next().unwrap();
        assert_eq!(own, format!("{retry}:trace_metric:project:{reason}"));
        assert_eq!(m.metrics.taken(), 0);
        assert_eq!(refused(&m.s), [(reason, "trace_metric", 2)]);
        assert_eq!(m.metrics.refusals().drain(i64::MAX).len(), 1);
    }
}

/// Below the metric floor the metrics of an envelope taken otherwise are
/// refused, and its rate limits tell the SDK to hold `trace_metric` back
/// for the floor's minute.
#[tokio::test]
async fn below_the_metric_floor_sentry_is_told_to_wait_for_trace_metric() {
    let m = super::super::metered();
    assert_eq!(m.metrics.floor().read(0, 1 << 40), Some(true));
    let body = envelope(&[item(1, CONTENT_TYPE, &[sentry_metric("jobs")])]);
    let r = m.s.send(post(ENVELOPE, &[], body)).await;
    assert_eq!(r.status, 200);
    let limits = r.headers["x-sentry-rate-limits"].to_str().unwrap();
    assert!(
        limits.ends_with(", 60:trace_metric:project:davy_low_disk"),
        "{limits}"
    );
    assert_eq!(refused(&m.s), [("davy_low_disk", "trace_metric", 1)]);
}

/// An email in an attribute is masked before the series key is made, so
/// two addresses are one series, from either source.
#[tokio::test]
async fn an_email_attribute_folds_into_one_series_under_the_default_policy() {
    let m = metered();
    let body = request(vec![
        delta("mails", vec![text("to", "jane@example.com")]),
        delta("mails", vec![text("to", "joe@example.org")]),
    ]);
    let r =
        m.s.send(metrics_post(PROTOBUF, encoded(PROTOBUF, &body)))
            .await;
    assert_eq!(r.status, 200);
    let sentry = super::super::metered();
    let with_to = |to: &str| {
        sentry_metric("mails").replace(
            "\"value\":1}",
            &format!(
                "\"value\":1,\"attributes\":{{\"to\":{{\"value\":\"{to}\",\"type\":\"string\"}}}}}}"
            ),
        )
    };
    let items = [with_to("jane@example.com"), with_to("joe@example.org")];
    let r = sentry
        .s
        .send(post(
            ENVELOPE,
            &[],
            envelope(&[item(2, CONTENT_TYPE, &items)]),
        ))
        .await;
    assert_eq!(r.status, 200);
    for points in [m.metrics.kept(), sentry.metrics.kept()] {
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].series, points[1].series);
        let to = AttrValue::Str("<email>".into());
        assert_eq!(points[0].series.attrs().as_slice(), [("to".to_owned(), to)]);
    }
}

/// A release of a commit hash, an environment of digits and a build
/// number as `service.version` are kept as sent, not masked, and two
/// releases stay two series.
#[tokio::test]
async fn identity_attributes_are_kept_as_sent() {
    let m = metered();
    let hashes = [
        "9fceb02d0ae598e95dc970b74767f19372d61af8",
        "1a410efbd13591db07496601ebc7a059dd55cfe9",
    ];
    for release in hashes {
        let resource = vec![text("deployment.environment.name", "2027")];
        let point = vec![
            text("sentry.release", release),
            text("service.version", "20451"),
        ];
        let body = resourced(resource, vec![delta("jobs", point)]);
        let r =
            m.s.send(metrics_post(PROTOBUF, encoded(PROTOBUF, &body)))
                .await;
        assert_eq!(r.status, 200);
    }
    let points = m.metrics.kept();
    let attrs: Vec<_> = (points.iter())
        .map(|p| p.series.attrs().as_slice().to_vec())
        .collect();
    let s = |v: &str| AttrValue::Str(v.into());
    let of = |release: &str| {
        vec![
            ("environment".to_owned(), s("2027")),
            ("release".to_owned(), s(release)),
            ("service.version".to_owned(), s("20451")),
        ]
    };
    assert_eq!(attrs, [of(hashes[0]), of(hashes[1])]);
    assert_ne!(points[0].series, points[1].series);
}

/// Live and shadow metric rules of project `a`, in force for `metrics`,
/// and their ids.
fn ruled(live: &[&str], shadow: &[&str]) -> (Live, Vec<i64>) {
    let mut c = rusqlite::Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "a").unwrap();
    let rules = (live.iter().map(|n| (n, true)))
        .chain(shadow.iter().map(|n| (n, false)))
        .map(|(name, live)| {
            let spec = Spec::metric(name, None, None).unwrap();
            let added = drops::add(&c, 1, &spec, live, By::Person, time::now_ms());
            added.unwrap().unwrap().id
        })
        .collect();
    let set = Live::default();
    drops::reload(&c, &set).unwrap();
    (set, rules)
}

/// OTLP metrics with the drop rules of `live`.
fn judged(live: Live) -> Metered {
    let clock = Arc::new(AtomicI64::new(NOW));
    let read = Arc::clone(&clock);
    let metrics = Metrics::with(
        [[1; 32], [2; 32], [3; 32]],
        Arc::new(move || read.load(Ordering::Relaxed)),
    )
    .with_drops(live);
    let (queue, inbox) = TraceQueue::bounded(QUEUE_SPANS, QUEUE_BYTES, Floor::default());
    let s = Server {
        _spans: Some(inbox),
        ..server_with(Traces::new(queue), Some(metrics.clone()))
    };
    Metered { s, metrics, clock }
}

/// A shadow rule counts the point it names and keeps it.
#[tokio::test]
async fn a_shadow_metric_rule_counts_and_keeps() {
    let (live, rules) = ruled(&[], &["jobs"]);
    let m = judged(live);
    let body = encoded(
        PROTOBUF,
        &request(vec![delta("jobs", vec![]), delta("mails", vec![])]),
    );
    let len = u64::try_from(body.len()).unwrap();
    let r = m.s.send(metrics_post(PROTOBUF, body)).await;
    assert_eq!(r.status, 200);
    assert_eq!(m.metrics.kept().len(), 2);
    let key = Key {
        day: today(),
        rule: rules[0],
        live: false,
        project: 1,
    };
    let book = m.metrics.book();
    assert_eq!(
        book.take_drops(),
        [(key, Count::new(1, usize::try_from(len / 2).unwrap()))]
    );
    let days: Vec<_> = (book.take_days().into_iter())
        .map(|(day, p, d)| (day, p, d.points, d.filtered))
        .collect();
    assert_eq!(days, [(today(), 1, 2, 0)]);
}

/// A live rule drops the point it names after the quota has counted it:
/// the point is received, against the quota, and filtered, and takes no
/// room under the series cap.
#[tokio::test]
async fn a_live_metric_rule_drops_after_the_quota_from_both_sources() {
    let (live, rules) = ruled(&["jobs"], &["jobs*", "mails"]);
    let m = judged(live.clone());
    let body = encoded(
        PROTOBUF,
        &request(vec![delta("jobs", vec![]), delta("mails", vec![])]),
    );
    let sentry = spanned(Some(metrics_at(AT).with_drops(live))).0;
    let two = Settings {
        metrics: SpanQuota::Count(2),
        ..Settings::default()
    };
    set(&m.s, two).await;
    set(&sentry.s, two).await;
    assert_eq!(m.s.send(metrics_post(PROTOBUF, body)).await.status, 200);
    let items = [sentry_metric("jobs"), sentry_metric("mails")];
    let r = sentry
        .s
        .send(post(
            ENVELOPE,
            &[],
            envelope(&[item(2, CONTENT_TYPE, &items)]),
        ))
        .await;
    assert_eq!(r.status, 200);
    for (s, metrics, day) in [
        (&m.s, &m.metrics, today()),
        (&sentry.s, &sentry.metrics, time::day_of(AT)),
    ] {
        let records: Vec<_> = (received(s).iter()).map(|(p, c)| (*p, c.records)).collect();
        assert_eq!(records, [(1, 2)], "received, the dropped point too");
        assert_eq!(refused(s), []);
        let limits = s.usage.gate().limits(1, time::now_ns());
        assert!(limits.blocks(Signal::Metrics), "both points used the quota");
        let kept: Vec<_> = (metrics.kept().iter())
            .map(|p| p.series.name().to_owned())
            .collect();
        assert_eq!(kept, ["mails"]);
        let drops: Vec<_> = (metrics.book().take_drops().into_iter())
            .map(|(k, c)| (k.rule, k.live, c.records))
            .collect();
        assert_eq!(drops, [(rules[0], true, 1), (rules[2], false, 1)]);
        let days = metrics.book().take_days();
        let Day {
            series,
            points,
            filtered,
            ..
        } = days[0].2;
        assert_eq!((days.len(), days[0].0), (1, day));
        assert_eq!((series, points, filtered), (1, 2, 1), "no cap room");
    }
}
