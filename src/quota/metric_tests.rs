//! The metric quota and spike rate: points, not bytes, under the
//! server's default quota unless a project sets its own, alerting as the
//! other quotas do.

use super::*;
use crate::{
    alert::{Kind, Notice, Quota},
    store,
    usage::Count,
};
use std::collections::HashMap;

/// 2026-11-26 12:00 UTC.
const NOON: i64 = 1_795_694_400_000_000_000;

fn metrics(quota: SpanQuota) -> Settings {
    Settings {
        metrics: quota,
        ..Settings::default()
    }
}

#[test]
fn the_default_metric_quota_holds_for_a_project_without_its_own() {
    let g = Gate::default();
    g.used(1, Signal::Metrics, Count::new(19_999_999, 1), NOON);
    assert_eq!(g.limits(1, NOON).quota, [false, false, false, false]);
    g.used(1, Signal::Metrics, Count::new(1, 1), NOON);
    let l = g.limits(1, NOON);
    assert_eq!(l.quota, [false, false, false, true]);
    assert_eq!(l.reason(Signal::Metrics), "davy_quota");
    assert!(!l.blocks(Signal::Spans) && !l.blocks(Signal::Logs));
}

#[test]
fn metric_points_count_points_not_bytes_and_alert() {
    let g = Gate::default();
    g.load(HashMap::from([(1, metrics(SpanQuota::Count(10)))]), NOON);
    g.used(1, Signal::Metrics, Count::new(8, 1_000_000_000), NOON);
    g.used(1, Signal::Metrics, Count::new(1, 1), NOON);
    assert!(!g.limits(1, NOON).blocks(Signal::Metrics));
    g.used(1, Signal::Metrics, Count::new(1, 1), NOON);
    assert!(g.limits(1, NOON).blocks(Signal::Metrics));
    let alerts: Vec<_> = (g.take().alerts.into_iter())
        .map(|a| (a.project, a.signal, a.crossed.name(), a.used, a.quota))
        .collect();
    assert_eq!(alerts, [(1, Signal::Metrics, "reached", 10, 10)]);
}

#[test]
fn the_server_default_and_a_projects_own_metric_quota_decide_in_that_order() {
    let g = Gate::default();
    g.set_metric_default(Some(10));
    let own = HashMap::from([
        (2, metrics(SpanQuota::Off)),
        (3, metrics(SpanQuota::Count(20))),
    ]);
    g.load(own, NOON);
    for project in [1, 2, 3] {
        g.used(project, Signal::Metrics, Count::new(10, 1), NOON);
    }
    let refusing = |p| g.limits(p, NOON).blocks(Signal::Metrics);
    assert_eq!(
        (refusing(1), refusing(2), refusing(3)),
        (true, false, false)
    );
    g.set_metric_default(None);
    assert_eq!(
        (refusing(1), refusing(2), refusing(3)),
        (false, false, false)
    );
}

#[test]
fn the_default_metric_spike_rate_takes_a_burst_of_100000() {
    let g = Gate::default();
    g.used(1, Signal::Metrics, Count::new(99_999, 1), NOON);
    assert_eq!(g.limits(1, NOON).spike, [None, None, None, None]);
    g.used(1, Signal::Metrics, Count::new(1, 1), NOON);
    let l = g.limits(1, NOON);
    assert_eq!(l.spike, [None, None, None, Some(1)]);
    assert_eq!(l.reason(Signal::Metrics), "davy_spike");
    let off = Settings {
        spike_metrics: Spike::Off,
        ..Settings::default()
    };
    g.load(HashMap::from([(2, off)]), NOON);
    g.used(2, Signal::Metrics, Count::new(1_000_000, 1), NOON);
    assert_eq!(g.limits(2, NOON).spike, [None, None, None, None]);
}

#[test]
fn metric_settings_are_stored_and_read_back() {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "a").unwrap();
    store::create_project(&c, "b").unwrap();
    let s = Settings {
        metrics: SpanQuota::Count(1_000),
        spike_metrics: Spike::Rate(50),
        ..Settings::default()
    };
    settings::store(&c, 1, &s).unwrap();
    settings::store(&c, 2, &metrics(SpanQuota::Off)).unwrap();
    let columns: Vec<(Option<i64>, Option<i64>)> = c
        .prepare("SELECT quota_metrics, spike_metrics FROM projects ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(columns, [(Some(1_000), Some(50)), (Some(0), None)]);
    assert_eq!(
        settings::all(&c).unwrap(),
        HashMap::from([(1, s), (2, metrics(SpanQuota::Off))])
    );
}

#[test]
fn a_metric_quota_notice_counts_points() {
    let quota = Quota {
        signal: "metrics",
        used: 4000,
        quota: 5000,
        percent: 80,
        warn_percent: 80,
        resets_at: "2026-11-27T00:00:00Z".to_owned(),
    };
    let text = |n: &Notice| {
        let v: serde_json::Value =
            serde_json::from_str(&n.render(Kind::Slack, 1, Some("shop"), 0).unwrap()).unwrap();
        v["text"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        text(&Notice::QuotaWarn(quota.clone())),
        "[shop] Metrics at 80% of the daily quota: 4000 of 5000 points"
    );
    let reached = Quota {
        used: 5000,
        percent: 100,
        ..quota
    };
    assert_eq!(
        text(&Notice::QuotaReached(reached)),
        "[shop] Metrics reached the daily quota of 5000 points, refused until midnight UTC"
    );
}
