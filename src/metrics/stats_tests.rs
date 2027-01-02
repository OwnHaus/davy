//! `metric_stats` over literal rows: each `agg` of each kind, gaps,
//! groups, `other`, exemplars, the picked step, closed steps and the
//! refusals.

use super::fixture::*;
use super::*;
use crate::metrics::{Kind, read::MINUTE};
use std::path::PathBuf;

/// Answered at a minute past [`NOW`], so the minute before it is closed.
const AT: i64 = NOW + 2 * MINUTE;
const M: i64 = MINUTE;

/// `req`, a counter by route: /a in three of five minutes, /b in one.
fn counters(name: &str) -> PathBuf {
    let dir = root(name);
    let mut seg = segment(&dir, NOW, 1);
    let a = key("req", Kind::Counter, "1", &[("route", "/a")]);
    let b = key("req", Kind::Counter, "1", &[("route", "/b")]);
    minute(
        &mut seg,
        &a,
        NOW - 5 * M,
        &with_exemplar(counter(60.0), 1, 1.0, NOW - 290),
    );
    minute(&mut seg, &a, NOW - 4 * M, &counter(120.0));
    minute(
        &mut seg,
        &a,
        NOW - 2 * M,
        &with_exemplar(counter(180.0), 2, 1.0, NOW - 100),
    );
    minute(&mut seg, &b, NOW - 5 * M, &counter(30.0));
    done(seg);
    dir
}

fn by_route(agg: Agg, step: Step) -> StatsQuery {
    let mut q = query("req", agg, NOW - 5 * M, NOW, step);
    q.by = vec!["route".to_owned()];
    q
}

fn route(r: &str) -> Vec<Option<String>> {
    vec![Some(r.to_owned())]
}

#[test]
fn a_counter_sums_and_rates_its_steps_and_leaves_gaps_as_gaps() {
    let dir = counters("stats-counter");
    let s = stats(&dir, &by_route(Agg::Sum, Step::Every(M)), AT);
    assert_eq!((s.from, s.to, s.step), (NOW - 5 * M, NOW, Some(M)));
    assert_eq!(
        values(&s),
        [
            (
                route("/a"),
                vec![
                    (NOW - 5 * M, 60.0),
                    (NOW - 4 * M, 120.0),
                    (NOW - 2 * M, 180.0)
                ]
            ),
            (route("/b"), vec![(NOW - 5 * M, 30.0)]),
        ]
    );
    assert_eq!(total(&s), Some(360.0));
    assert_eq!(
        (s.kind, s.unit.as_str(), s.series, s.rows),
        (Some(Kind::Counter), "1", 2, 4)
    );
    assert!(!s.partial && s.unscanned_to.is_none());

    let s = stats(&dir, &by_route(Agg::Rate, Step::Every(M)), AT);
    assert_eq!(
        values(&s),
        [
            (
                route("/a"),
                vec![(NOW - 5 * M, 1.0), (NOW - 4 * M, 2.0), (NOW - 2 * M, 3.0)]
            ),
            (route("/b"), vec![(NOW - 5 * M, 0.5)]),
        ]
    );
    assert_eq!(total(&s), Some(1.2), "360 over 300 seconds");
}

#[test]
fn a_whole_range_is_one_number_a_group() {
    let dir = counters("stats-whole");
    let s = stats(&dir, &by_route(Agg::Sum, Step::Whole), AT);
    assert_eq!(s.step, None);
    assert!(s.groups.iter().all(|g| g.values.is_empty()));
    let totals: Vec<_> = s.groups.iter().map(|g| g.total.map(|t| t.value)).collect();
    assert_eq!(totals, [Some(360.0), Some(30.0)]);
}

#[test]
fn groups_past_the_limit_add_into_other() {
    let dir = counters("stats-other");
    let mut q = by_route(Agg::Sum, Step::Every(M));
    q.limit = Some(1);
    let s = stats(&dir, &q, AT);
    assert_eq!(s.groups.len(), 1);
    assert_eq!(s.groups[0].key, route("/a"));
    let other = s.other.expect("other");
    assert_eq!(other.key, Vec::<Option<String>>::new());
    assert_eq!(other.total.map(|t| t.value), Some(30.0));
    let steps: Vec<_> = other.values.iter().map(|r| (r.at, r.value)).collect();
    assert_eq!(steps, [(NOW - 5 * M, 30.0)]);
}

#[test]
fn a_where_picks_series_and_the_latest_exemplar_is_the_groups() {
    let dir = counters("stats-where");
    let mut q = query("req", Agg::Sum, NOW - 5 * M, NOW, Step::Every(M));
    q.filters = vec![equal("route", "/a")];
    let s = stats(&dir, &q, AT);
    assert_eq!(s.series, 1);
    assert_eq!(total(&s), Some(360.0));
    assert_eq!(s.groups[0].key, Vec::<Option<String>>::new());
    let e = s.groups[0].exemplar.expect("an exemplar");
    assert_eq!(e.trace_id(), [2; 16], "the later one");

    q.filters = vec![Filter {
        key: "route".to_owned(),
        cond: Cond::NoneOf(vec!["/a".to_owned()]),
    }];
    assert_eq!(total(&stats(&dir, &q, AT)), Some(30.0));
    q.filters = vec![Filter {
        key: "region".to_owned(),
        cond: Cond::Present,
    }];
    let s = stats(&dir, &q, AT);
    assert_eq!((s.series, s.groups.len()), (0, 0));
}

/// `queue`, a gauge: two readings, one, a gap, two, nothing.
fn gauges(name: &str) -> PathBuf {
    let dir = root(name);
    let mut seg = segment(&dir, NOW, 1);
    let k = key("queue", Kind::Gauge, "", &[]);
    minute(&mut seg, &k, NOW - 5 * M, &gauge(&[1.0, 3.0], NOW - 290));
    minute(&mut seg, &k, NOW - 4 * M, &gauge(&[5.0], NOW - 230));
    minute(&mut seg, &k, NOW - 2 * M, &gauge(&[2.0, 4.0], NOW - 70));
    done(seg);
    dir
}

#[test]
fn a_gauge_answers_avg_min_max_and_last_carried_across_a_gap() {
    let dir = gauges("stats-gauge");
    let q = |agg| query("queue", agg, NOW - 5 * M, NOW, Step::Every(M));
    let steps = [NOW - 5 * M, NOW - 4 * M, NOW - 2 * M];
    let cases = [
        (Agg::Avg, [2.0, 5.0, 3.0], 3.0),
        (Agg::Min, [1.0, 5.0, 2.0], 1.0),
        (Agg::Max, [3.0, 5.0, 4.0], 5.0),
    ];
    for (agg, want, want_total) in cases {
        let s = stats(&dir, &q(agg), AT);
        let want: Vec<_> = steps.into_iter().zip(want).collect();
        assert_eq!(series0(&s), want, "{}", agg.as_str());
        assert_eq!(total(&s), Some(want_total), "{}", agg.as_str());
    }
    let s = stats(&dir, &q(Agg::Last), AT);
    assert_eq!(
        series0(&s),
        [
            (NOW - 5 * M, 3.0),
            (NOW - 4 * M, 5.0),
            (NOW - 3 * M, 5.0),
            (NOW - 2 * M, 4.0),
            (NOW - M, 4.0),
        ],
        "the gap holds the reading before it, fresh within 5 minutes"
    );
    assert_eq!(total(&s), Some(4.0));
}

/// `latency` in ms, a histogram in the log buckets: four values, a gap,
/// one.
fn histograms(name: &str) -> PathBuf {
    let dir = root(name);
    let mut seg = segment(&dir, NOW, 1);
    let k = key("latency", Kind::Histogram, "ms", &[]);
    let first = with_exemplar(log_hist(&[10.0, 20.0, 30.0, 40.0]), 3, 40.0, NOW - 280);
    minute(&mut seg, &k, NOW - 5 * M, &first);
    let second = with_exemplar(log_hist(&[100.0]), 4, 100.0, NOW - 170);
    minute(&mut seg, &k, NOW - 3 * M, &second);
    done(seg);
    dir
}

#[test]
fn a_histogram_answers_each_of_its_aggs() {
    let dir = histograms("stats-histogram");
    let ask = |agg| query("latency", agg, NOW - 5 * M, NOW, Step::Every(M));
    let (first, second) = (NOW - 5 * M, NOW - 3 * M);
    let cases = [
        (Agg::Count, [4.0, 1.0], 5.0),
        (Agg::Rate, [4.0 / 60.0, 1.0 / 60.0], 5.0 / 300.0),
        (Agg::Sum, [100.0, 100.0], 200.0),
        (Agg::Avg, [25.0, 100.0], 40.0),
        (Agg::Min, [10.0, 100.0], 10.0),
        (Agg::Max, [40.0, 100.0], 100.0),
    ];
    for (agg, [one, two], want_total) in cases {
        let got = stats(&dir, &ask(agg), AT);
        assert_eq!(
            series0(&got),
            [(first, one), (second, two)],
            "{}",
            agg.as_str()
        );
        assert_eq!(total(&got), Some(want_total), "{}", agg.as_str());
        assert_eq!(got.from_buckets, None);
    }
    let answer = stats(&dir, &ask(Agg::Max), AT);
    let exemplar = answer.groups[0].exemplar.expect("an exemplar");
    assert_eq!(exemplar.trace_id(), [4; 16], "the largest value");
}

#[test]
fn a_histogram_answers_its_percentiles_from_the_log_buckets() {
    let dir = histograms("stats-percentiles");
    let q = |agg| query("latency", agg, NOW - 5 * M, NOW, Step::Whole);
    let mut got = Vec::new();
    for agg in [Agg::P50, Agg::P75, Agg::P90, Agg::P95, Agg::P99] {
        let s = stats(&dir, &q(agg), AT);
        assert_eq!(s.from_buckets, Some("log"));
        assert_eq!(s.no_buckets, 0);
        let t = s.groups[0].total.expect("a total");
        got.push((agg.as_str(), (t.value * 1e6).round() / 1e6, t.bound));
    }
    assert_eq!(got, PERCENTILES);
}

/// Of 10, 20, 30, 40 and 100: within a log bucket, about 2% wide, of
/// the value, and the largest at the row's `max`.
const PERCENTILES: [(&str, f64, Bound); 5] = [
    ("p50", 30.153_004, Bound::Exact),
    ("p75", 39.848_081, Bound::Exact),
    ("p90", 100.0, Bound::Exact),
    ("p95", 100.0, Bound::Exact),
    ("p99", 100.0, Bound::Exact),
];

#[test]
fn an_agg_that_does_not_fit_the_kind_is_refused_with_those_that_do() {
    let dir = counters("stats-refused-agg");
    let q = query("req", Agg::Avg, NOW - 5 * M, NOW, Step::Every(M));
    assert_eq!(
        refused(&dir, &q, AT),
        "avg does not fit a counter: use one of sum, rate"
    );
    let dir = gauges("stats-refused-agg-gauge");
    let q = query("queue", Agg::P99, NOW - 5 * M, NOW, Step::Every(M));
    assert_eq!(
        refused(&dir, &q, AT),
        "p99 does not fit a gauge: use one of avg, min, max, last"
    );
}

#[test]
fn a_name_of_two_metrics_is_refused_with_both_until_one_is_named() {
    let dir = root("stats-two-metrics");
    let mut seg = segment(&dir, NOW, 1);
    minute(
        &mut seg,
        &key("x", Kind::Counter, "1", &[]),
        NOW - M,
        &counter(1.0),
    );
    minute(
        &mut seg,
        &key("x", Kind::Gauge, "", &[]),
        NOW - M,
        &gauge(&[7.0], NOW - 50),
    );
    done(seg);
    let mut q = query("x", Agg::Max, NOW - 5 * M, NOW, Step::Every(M));
    assert_eq!(
        refused(&dir, &q, AT),
        r#""x" is 2 metrics: counter in "1", gauge in ""; give its kind and unit"#
    );
    q.kind = Some(Kind::Gauge);
    assert_eq!(total(&stats(&dir, &q, AT)), Some(7.0));
}

#[test]
fn a_name_without_series_answers_no_groups() {
    let dir = counters("stats-none");
    let s = stats(
        &dir,
        &query("nothing", Agg::Sum, NOW - 5 * M, NOW, Step::Pick),
        AT,
    );
    assert_eq!((s.groups.len(), s.series, s.rows, s.kind), (0, 0, 0, None));
}

#[test]
fn a_step_that_would_give_2001_values_is_refused_with_narrow_it() {
    let dir = root("stats-2001");
    let mut seg = segment(&dir, NOW, 1);
    for r in ["/a", "/b", "/c"] {
        let k = key("req", Kind::Counter, "1", &[("route", r)]);
        minute(&mut seg, &k, NOW - M, &counter(1.0));
    }
    done(seg);
    let mut q = by_route(Agg::Sum, Step::Every(M));
    q.since = Some(NOW - 667 * M);
    assert_eq!(
        refused(&dir, &q, AT),
        "2001 values, past 2000: narrow it: a coarser step, a shorter range, a lower limit or a where"
    );
    q.since = Some(NOW - 666 * M);
    assert_eq!(stats(&dir, &q, AT).groups.len(), 3, "2,000 values fit");
}

#[test]
fn more_than_10000_groups_are_refused() {
    let dir = root("stats-groups");
    let mut seg = segment(&dir, NOW, 1);
    for n in 0..=MAX_GROUPS {
        id(
            &mut seg,
            &key("wide", Kind::Counter, "1", &[("user", &n.to_string())]),
        );
    }
    done(seg);
    let mut q = query("wide", Agg::Sum, NOW - 5 * M, NOW, Step::Whole);
    q.by = vec!["user".to_owned()];
    assert_eq!(
        refused(&dir, &q, AT),
        "more than 10000 groups: filter with a where or group by fewer keys"
    );
}

#[test]
fn a_left_out_step_is_the_finest_that_fits() {
    let dir = counters("stats-pick");
    let s = stats(&dir, &by_route(Agg::Sum, Step::Pick), AT);
    assert_eq!(s.step, Some(M), "5 one-minute steps");
    let q = query("req", Agg::Sum, NOW - DAY / 2, NOW, Step::Pick);
    assert_eq!(
        stats(&dir, &q, AT).step,
        Some(15 * M),
        "48 steps, not 144 of 5m"
    );
    let q = query("req", Agg::Sum, NOW - 40 * DAY, NOW, Step::Pick);
    let s = stats(&dir, &q, AT);
    assert_eq!(s.step, Some(DAY), "160 steps of 6h are past 120");
}

#[test]
fn a_cut_newest_step_is_left_out_of_a_rate() {
    let dir = root("stats-cut");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("req", Kind::Counter, "1", &[]);
    for n in 1..=5 {
        minute(&mut seg, &k, NOW - n * M, &counter(60.0));
    }
    minute(&mut seg, &k, NOW, &counter(6.0));
    done(seg);
    // At NOW + 90 the minute at NOW is still open, so the read ends at NOW.
    let q = query("req", Agg::Rate, NOW - 5 * M, NOW + 30, Step::Whole);
    let s = stats(&dir, &q, NOW + 30 + M);
    assert_eq!((s.from, s.to), (NOW - 5 * M, NOW));
    assert_eq!(total(&s), Some(1.0), "not 306 over 330 seconds");
    let q = query("req", Agg::Rate, NOW - 5 * M, NOW + 30, Step::Every(M));
    let s = stats(&dir, &q, NOW + 30 + M);
    assert_eq!(series0(&s).len(), 5);
    assert_eq!(series0(&s).last(), Some(&(NOW - M, 1.0)));
}
