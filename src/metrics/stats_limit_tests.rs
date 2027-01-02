//! `metric_stats` at its limits: the call checks, extreme and inverted
//! ranges, projects apart, overflow, open percentiles, `other` of
//! percentiles and `last`, and a budget cut midway.

use super::fixture::*;
use super::*;
use crate::metrics::{
    Bounds, HashKey, Kind,
    read::{DAY, MINUTE, reach_start},
    store::Doc,
};

const AT: i64 = NOW + 2 * MINUTE;
const M: i64 = MINUTE;

fn one_counter(name: &str) -> std::path::PathBuf {
    let dir = root(name);
    let mut seg = segment(&dir, NOW, 1);
    minute(
        &mut seg,
        &key("req", Kind::Counter, "1", &[]),
        NOW - M,
        &counter(5.0),
    );
    done(seg);
    dir
}

#[test]
fn a_call_past_its_limits_is_refused_before_a_read() {
    let dir = one_counter("stats-check");
    let base = || query("req", Agg::Sum, NOW - 5 * M, NOW, Step::Every(M));
    let mut wide = base();
    wide.filters = (0..=MAX_WHERE)
        .map(|n| equal(&n.to_string(), "v"))
        .collect();
    let mut long = base();
    let values = (0..=MAX_WHERE_VALUES).map(|n| n.to_string()).collect();
    long.filters = vec![Filter {
        key: "host".into(),
        cond: Cond::NoneOf(values),
    }];
    let mut by = base();
    by.by = ["a", "b", "c", "d"].map(String::from).to_vec();
    let limit = |n| StatsQuery {
        limit: Some(n),
        ..base()
    };
    let step = |s| StatsQuery {
        step: Step::Every(s),
        ..base()
    };
    let cases = [
        (wide, "a where of 11 keys: at most 10".to_owned()),
        (
            long,
            "a where of \"host\" with 101 values: at most 100".to_owned(),
        ),
        (by, "a by of 4 keys: at most 3".to_owned()),
        (limit(0), "a limit of 0: from 1 to 50".to_owned()),
        (limit(51), "a limit of 51: from 1 to 50".to_owned()),
    ];
    for (q, want) in cases {
        assert_eq!(refused(&dir, &q, AT), want);
    }
    for s in [0, -60, 120, i64::MIN] {
        assert_eq!(
            refused(&dir, &step(s), AT),
            format!("a step of {s} seconds: use 1m, 5m, 15m, 1h, 6h, 1d or none")
        );
    }
}

#[test]
fn an_inverted_range_is_refused_and_an_extreme_one_is_clamped() {
    let dir = one_counter("stats-extreme");
    let q = query("req", Agg::Sum, NOW, NOW - M, Step::Whole);
    assert_eq!(
        refused(&dir, &q, AT),
        format!("since {NOW} is after until {}", NOW - M)
    );
    for step in [Step::Whole, Step::Pick, Step::Every(DAY)] {
        let q = query("req", Agg::Sum, i64::MIN, i64::MAX, step);
        let s = stats(&dir, &q, AT);
        assert!(s.from >= reach_start(AT, 400) && s.to <= AT, "{step:?}");
        let whole = (step == Step::Whole).then_some(5.0);
        assert_eq!(total(&s), whole, "a day step ends at midnight: {step:?}");
    }
    let past = query("req", Agg::Sum, i64::MAX - 1, i64::MAX, Step::Whole);
    let s = stats(&dir, &past, AT);
    assert!(s.groups.is_empty() && s.from <= s.to);
    let before = query("req", Agg::Last, i64::MIN, i64::MIN + 1, Step::Whole);
    let s = stats(&dir, &before, AT);
    assert!(s.groups.is_empty() && s.from <= s.to);
}

#[test]
fn a_minute_step_before_minute_detail_is_refused() {
    let dir = one_counter("stats-minute-detail");
    let q = query("req", Agg::Sum, NOW - 40 * DAY, NOW, Step::Every(M));
    assert_eq!(
        refused(&dir, &q, AT),
        "minute detail starts on 2026-10-22: use a step of 1h or more"
    );
}

#[test]
fn last_over_more_cells_than_it_may_walk_is_refused() {
    let dir = root("stats-cells");
    let mut seg = segment(&dir, NOW, 1);
    for n in 0..700 {
        id(
            &mut seg,
            &key("up", Kind::Gauge, "", &[("host", &n.to_string())]),
        );
    }
    done(seg);
    let q = query("up", Agg::Last, NOW - 30 * DAY, NOW, Step::Every(HOUR));
    assert_eq!(
        refused(&dir, &q, AT),
        "720 steps × 700 series = 504000 cells, past 500000: a coarser step, a shorter range or a where"
    );
}

#[test]
fn a_project_reads_only_its_own_series_of_a_shared_segment() {
    let dir = root("stats-projects");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("req", Kind::Counter, "1", &[("route", "/a")]);
    minute(&mut seg, &k, NOW - M, &counter(5.0));
    let other = seg
        .series_id(k.id(2, &HashKey::new(KEY)), 2, &k, false)
        .unwrap();
    seg.add_row(Doc::Minute, NOW - M, other, 0, &counter(700.0))
        .unwrap();
    done(seg);
    let mut q = query("req", Agg::Sum, NOW - 5 * M, NOW, Step::Whole);
    assert_eq!(total(&stats(&dir, &q, AT)), Some(5.0));
    q.project = 2;
    assert_eq!(total(&stats(&dir, &q, AT)), Some(700.0));
    q.project = 3;
    assert_eq!(stats(&dir, &q, AT).groups.len(), 0);
}

#[test]
fn overflow_counts_the_overflow_rows_in_the_range() {
    let dir = root("stats-overflow");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("req", Kind::Counter, "1", &[("route", "/a")]);
    let over = k.overflow();
    minute(&mut seg, &k, NOW - M, &counter(5.0));
    minute(&mut seg, &over, NOW - 2 * M, &counter(1.0));
    minute(&mut seg, &over, NOW - M, &counter(1.0));
    minute(&mut seg, &over, NOW - 20 * M, &counter(1.0));
    done(seg);
    let q = query("req", Agg::Sum, NOW - 5 * M, NOW, Step::Whole);
    let s = stats(&dir, &q, AT);
    assert_eq!((s.overflow, total(&s)), (2, Some(7.0)));
    let mut only = q.clone();
    only.filters = vec![equal("route", "/a")];
    assert_eq!(
        stats(&dir, &only, AT).overflow,
        2,
        "told even when left out"
    );
}

#[test]
fn last_tells_an_overflow_series_that_only_carries_in() {
    let dir = root("stats-overflow-last");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("up", Kind::Gauge, "", &[("host", "a")]);
    minute(&mut seg, &k, NOW - M, &gauge(&[2.0], NOW - 30));
    minute(
        &mut seg,
        &k.overflow(),
        NOW - 6 * M,
        &gauge(&[1.0], NOW - 340),
    );
    done(seg);
    let q = query("up", Agg::Last, NOW - 5 * M, NOW, Step::Every(M));
    let s = stats(&dir, &q, AT);
    assert_eq!(s.overflow, 1);
    assert_eq!(series0(&s)[0], (NOW - 5 * M, 1.0), "carried in");
}

/// `latency` of explicit bounds 10 and 20: one row with no min, one
/// with no max, one of both, one of bounds that do not read.
fn open_ends(name: &str) -> std::path::PathBuf {
    let dir = root(name);
    let mut seg = segment(&dir, NOW, 1);
    let k = key("latency", Kind::Histogram, "ms", &[]);
    let bounds = [10.0, 20.0];
    let b = seg
        .bounds_id(&Bounds::new(&bounds, &HashKey::new(KEY)).unwrap())
        .unwrap();
    let id = id(&mut seg, &k);
    let mut low = explicit_hist(&[5.0, 5.0, 5.0], &bounds);
    low.min = None;
    let mut high = explicit_hist(&[50.0], &bounds);
    high.max = None;
    let mut both = explicit_hist(&[1.0, 60.0], &bounds);
    (both.min, both.max) = (None, None);
    for (at, row) in [(4, &low), (3, &high), (5, &both)] {
        seg.add_row(Doc::Minute, NOW - at * M, id, b, row).unwrap();
    }
    seg.add_row(Doc::Minute, NOW - 2 * M, id, 99, &log_hist(&[7.0]))
        .unwrap();
    done(seg);
    dir
}

#[test]
fn a_percentile_tells_its_open_ends_and_rows_without_buckets() {
    let dir = open_ends("stats-open-ends");
    let q = |agg| query("latency", agg, NOW - 5 * M, NOW, Step::Whole);
    let s = stats(&dir, &q(Agg::P99), AT);
    assert_eq!(s.no_buckets, 1, "bounds 99 are not in the segment");
    assert_eq!(s.from_buckets, Some("explicit"));
    let mut seen = Vec::new();
    for agg in [Agg::P50, Agg::P75, Agg::P99] {
        let s = stats(&dir, &q(agg), AT);
        seen.push((agg, s.groups[0].total.map(|t| t.bound)));
        assert_eq!(
            (s.at_least.clone(), s.at_most.clone(), s.unbounded.clone()),
            match s.groups[0].total.map(|t| t.bound) {
                Some(Bound::AtLeast) => (vec![agg], vec![], vec![]),
                Some(Bound::AtMost) => (vec![], vec![agg], vec![]),
                Some(Bound::Unbounded) => (vec![], vec![], vec![agg]),
                _ => (vec![], vec![], vec![]),
            }
        );
    }
    let bound = |b| Some(b);
    assert_eq!(
        seen,
        [
            (Agg::P50, bound(Bound::AtMost)),
            (Agg::P75, bound(Bound::AtLeast)),
            (Agg::P99, bound(Bound::AtLeast))
        ]
    );
}

#[test]
fn a_percentile_between_open_ends_of_both_sides_is_unbounded() {
    let dir = root("stats-unbounded");
    let mut seg = segment(&dir, NOW, 1);
    let rows: [(&str, &[f64], f64, u32); 3] = [
        ("a", &[100.0], 50.0, 1),
        ("b", &[0.0], 50.0, 1),
        ("c", &[0.0, 100.0], 50.0, 2),
    ];
    for (host, bounds, v, n) in rows {
        let k = key("latency", Kind::Histogram, "ms", &[("host", host)]);
        let b = seg
            .bounds_id(&Bounds::new(bounds, &HashKey::new(KEY)).unwrap())
            .unwrap();
        let id = id(&mut seg, &k);
        let mut row = explicit_hist(&vec![v; n as usize], bounds);
        (row.min, row.max) = (None, None);
        seg.add_row(Doc::Minute, NOW - M, id, b, &row).unwrap();
    }
    done(seg);
    let q = query("latency", Agg::P50, NOW - 5 * M, NOW, Step::Whole);
    let s = stats(&dir, &q, AT);
    assert_eq!(s.groups[0].total.map(|t| t.bound), Some(Bound::Unbounded));
    assert_eq!(
        (s.at_least, s.at_most, s.unbounded),
        (vec![], vec![], vec![Agg::P50])
    );
}

#[test]
fn other_adds_the_rest_of_a_percentile_and_of_last() {
    let dir = root("stats-other-kinds");
    let mut seg = segment(&dir, NOW, 1);
    for (n, v) in [("a", 10.0), ("b", 20.0), ("c", 30.0)] {
        let h = key("latency", Kind::Histogram, "ms", &[("host", n)]);
        minute(&mut seg, &h, NOW - M, &log_hist(&[v]));
        let g = key("up", Kind::Gauge, "", &[("host", n)]);
        minute(&mut seg, &g, NOW - M, &gauge(&[v], NOW - 30));
    }
    done(seg);
    let ask = |name: &str, agg| {
        let mut q = query(name, agg, NOW - 5 * M, NOW, Step::Whole);
        q.by = vec!["host".to_owned()];
        q.limit = Some(1);
        stats(&dir, &q, AT)
    };
    let p = ask("latency", Agg::Max);
    assert_eq!(total(&p), Some(30.0));
    let p = ask("latency", Agg::P99);
    let other = p.other.expect("other");
    let got = other.total.expect("a total").value;
    assert!(
        (got - 20.0).abs() <= 0.5,
        "p99 of 10 and 20 is about 20: {got}"
    );
    let l = ask("up", Agg::Last);
    assert_eq!(total(&l), Some(30.0));
    assert_eq!(l.other.and_then(|o| o.total).map(|t| t.value), Some(30.0));
}

#[test]
fn a_histogram_row_without_a_sum_has_no_sum_in_a_minute_or_an_hour_read() {
    let dir = root("stats-unsummed");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("latency", Kind::Histogram, "ms", &[]);
    let h = NOW - 3 * HOUR;
    let mut bare = log_hist(&[4.0]);
    bare.sum = None;
    for (doc, at) in [(Doc::Minute, h), (Doc::Hour, h)] {
        let id = id(&mut seg, &k);
        seg.add_row(doc, at, id, 0, &log_hist(&[2.0])).unwrap();
        seg.add_row(doc, at + M, id, 0, &bare).unwrap();
    }
    seg.add_hour_built(h).unwrap();
    done(seg);
    for step in [Step::Every(M), Step::Every(HOUR)] {
        for (agg, want) in [(Agg::Sum, None), (Agg::Avg, None), (Agg::Count, Some(2.0))] {
            let q = query("latency", agg, h, h + HOUR, step);
            assert_eq!(total(&stats(&dir, &q, AT)), want, "{step:?} {agg:?}");
        }
    }
}

#[test]
fn a_budget_cut_midway_answers_the_newest_days_whole() {
    let dir = root("stats-cut");
    let k = key("req", Kind::Counter, "1", &[]);
    for d in 0..4 {
        let at = NOW - d * DAY;
        let mut seg = segment(&dir, at, 1);
        for n in 0..3 {
            minute(&mut seg, &k, at - (n + 1) * HOUR, &counter(1.0));
        }
        seg.add_hour_built(at - HOUR).unwrap();
        done(seg);
    }
    let q = query("req", Agg::Sum, NOW - 4 * DAY, NOW, Step::Every(HOUR));
    let whole = stats(&dir, &q, AT);
    assert!(!whole.partial);
    let mut midway = 0;
    for n in 0..200 {
        let s = metric_stats(&dir, &q, AT, &Budget::checks(n)).unwrap();
        let Some(cut) = s.unscanned_to else {
            assert!(!s.partial && s == whole, "{n} checks read it all");
            break;
        };
        assert!(s.partial && (s.from..=s.to).contains(&cut), "{n}: {cut}");
        let newer = |s: &Stats| -> Vec<(i64, f64)> {
            series0(s).into_iter().filter(|v| v.0 >= cut).collect()
        };
        assert_eq!(newer(&s), newer(&whole), "{n} checks, cut at {cut}");
        assert!(series0(&s).iter().all(|v| v.0 >= cut), "nothing older");
        midway += usize::from(cut > s.from && cut < s.to);
    }
    assert!(
        midway > 0,
        "some budget cuts between the first and the last day"
    );
}
