//! `metric_names` over literal series documents: the list, `match`,
//! one name's keys, `until`, the reach of the retention, `shared` and the
//! budget.

use super::*;
use crate::metrics::{
    HashKey,
    read::{Budget, MINUTE},
    stats::fixture::*,
};
use std::path::PathBuf;

const M: i64 = MINUTE;

fn q() -> NamesQuery {
    NamesQuery {
        project: PROJECT,
        reach_days: 400,
        ..NamesQuery::default()
    }
}

fn names(dir: &Path, q: &NamesQuery, now: i64) -> Names {
    metric_names(dir, q, now, &Budget::checks(usize::MAX)).unwrap()
}

fn listed(n: &Names) -> Vec<(&str, Kind, &str, u64)> {
    (n.metrics.iter())
        .map(|m| (m.name.as_str(), m.kind, m.unit.as_str(), m.series))
        .collect()
}

/// Today: `req` by three routes, one also yesterday, a noisy `bytes`
/// and an overflow series of `req`; yesterday: `latency`.
fn store(name: &str) -> PathBuf {
    let dir = root(name);
    let mut seg = segment(&dir, NOW, 1);
    let route = |r| key("req", Kind::Counter, "1", &[("route", r), ("region", "eu")]);
    for r in ["/a", "/b", "/c"] {
        id(&mut seg, &route(r));
    }
    id(&mut seg, &route("/a").overflow());
    let bytes = key("http.bytes", Kind::Counter, "By", &[]);
    let hash = bytes.id(PROJECT, &HashKey::new(KEY));
    seg.series_id(hash, PROJECT, &bytes, true).unwrap();
    done(seg);
    let mut seg = segment(&dir, NOW - DAY, 1);
    id(&mut seg, &route("/a"));
    id(&mut seg, &key("latency", Kind::Histogram, "ms", &[]));
    done(seg);
    dir
}

#[test]
fn names_list_their_metrics_the_most_series_first() {
    let dir = store("names-list");
    let mut q = q();
    q.since = Some(NOW - 2 * DAY);
    let n = names(&dir, &q, NOW);
    assert_eq!(
        listed(&n),
        [
            ("req", Kind::Counter, "1", 4),
            ("http.bytes", Kind::Counter, "By", 1),
            ("latency", Kind::Histogram, "ms", 1),
        ]
    );
    let req = &n.metrics[0];
    assert_eq!(
        (req.last_seen, req.overflow, req.noisy),
        (day(NOW), true, false)
    );
    assert!(req.keys.is_empty(), "keys only for one name");
    assert!(n.metrics[1].noisy);
    assert_eq!(n.metrics[2].last_seen, day(NOW - DAY));
    assert_eq!((n.more, n.partial, n.unscanned_to), (0, false, None));
}

#[test]
fn names_default_to_a_day_and_match_a_substring() {
    let dir = store("names-match");
    let n = names(&dir, &q(), NOW);
    assert_eq!((n.from, n.to), (NOW - DAY, NOW));
    let found: Vec<_> = listed(&n).into_iter().map(|m| m.0).collect();
    assert_eq!(found, ["req", "http.bytes", "latency"], "yesterday noon on");
    let mut q = q();
    q.matching = Some("e".to_owned());
    q.until = Some(day_start(day(NOW)));
    let n = names(&dir, &q, NOW);
    let found: Vec<_> = listed(&n).into_iter().map(|m| m.0).collect();
    assert_eq!(found, ["latency", "req"], "until today leaves today out");
}

#[test]
fn one_name_lists_its_keys_with_their_values_by_series() {
    let dir = store("names-one");
    let mut q = q();
    q.name = Some("req".to_owned());
    let n = names(&dir, &q, NOW);
    assert_eq!(n.metrics.len(), 1);
    let keys: Vec<_> = (n.metrics[0].keys.iter())
        .map(|k| (k.key.as_str(), k.values, k.top.clone()))
        .collect();
    let top = |v: &[(&str, u64)]| -> Vec<(String, u64)> {
        v.iter().map(|(s, n)| ((*s).to_owned(), *n)).collect()
    };
    assert_eq!(
        keys,
        [
            ("otel.metric.overflow", 1, top(&[("true", 1)])),
            ("region", 1, top(&[("eu", 3)])),
            ("route", 3, top(&[("/a", 1), ("/b", 1), ("/c", 1)])),
        ],
        "/a yesterday and today is one series"
    );
}

#[test]
fn names_reach_back_400_days_and_no_further() {
    let dir = root("names-reach");
    for (back, name) in [(399, "kept"), (400, "gone")] {
        let mut seg = segment(&dir, NOW - back * DAY, 1);
        id(&mut seg, &key(name, Kind::Gauge, "", &[]));
        done(seg);
    }
    let mut q = q();
    q.since = Some(0);
    let n = names(&dir, &q, NOW);
    assert_eq!(n.from, DAY0 - 399 * DAY);
    let found: Vec<_> = listed(&n).into_iter().map(|m| m.0).collect();
    assert_eq!(found, ["kept"]);
    // A project that keeps 30 days reaches back 30 days, today's included.
    let mut seg = segment(&dir, NOW - 29 * DAY, 1);
    id(&mut seg, &key("month", Kind::Gauge, "", &[]));
    done(seg);
    q.reach_days = 30;
    let n = names(&dir, &q, NOW);
    assert_eq!(n.from, DAY0 - 29 * DAY);
    let found: Vec<_> = listed(&n).into_iter().map(|m| m.0).collect();
    assert_eq!(found, ["month"]);
}

#[test]
fn a_gauge_written_by_three_streams_is_shared() {
    let dir = root("names-shared");
    let mut seg = segment(&dir, NOW, 1);
    let many = key("q3", Kind::Gauge, "", &[]);
    let one = key("q1", Kind::Gauge, "", &[]);
    for n in 1..=5 {
        let mut row = gauge(&[1.0], NOW - n * M + 30);
        minute(&mut seg, &one, NOW - n * M, &row);
        row.writers = 3;
        minute(&mut seg, &many, NOW - n * M, &row);
    }
    done(seg);
    let n = names(&dir, &q(), NOW);
    let shared: Vec<_> = n
        .metrics
        .iter()
        .map(|m| (m.name.as_str(), m.shared))
        .collect();
    assert_eq!(shared, [("q1", Some(false)), ("q3", Some(true))]);
}

#[test]
fn a_zero_budget_answers_nothing_read_with_unscanned_to() {
    let dir = store("names-budget");
    let n = metric_names(&dir, &q(), NOW, &Budget::checks(0)).unwrap();
    assert!(n.partial);
    assert_eq!(n.metrics, []);
    assert_eq!(n.unscanned_to, Some(NOW));
}

#[test]
fn an_inverted_range_is_refused_and_an_extreme_one_is_clamped() {
    let dir = store("names-extreme");
    let mut q = q();
    (q.since, q.until) = (Some(NOW), Some(NOW - 1));
    let err = metric_names(&dir, &q, NOW, &Budget::checks(usize::MAX)).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("since {NOW} is after until {}", NOW - 1)
    );
    (q.since, q.until) = (Some(i64::MIN), Some(i64::MAX));
    let n = names(&dir, &q, NOW);
    assert_eq!((n.from, n.to), (DAY0 - 399 * DAY, NOW));
    assert_ne!(n.metrics.len(), 0);
    (q.since, q.until) = (Some(i64::MIN), Some(i64::MIN + 1));
    assert_eq!(names(&dir, &q, NOW).metrics.len(), 0);
}
