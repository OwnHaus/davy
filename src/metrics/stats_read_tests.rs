//! `metric_stats` over literal rows: `last` across series, deploys and
//! staleness markers, `shared`, hour reads and their markers, segments
//! of one day, merged bounds and the budget.

use super::fixture::*;
use super::*;
use crate::metrics::{
    Kind,
    read::{Budget, MINUTE},
};

const AT: i64 = NOW + 2 * MINUTE;
const M: i64 = MINUTE;

fn host(h: &str) -> Vec<Option<String>> {
    vec![Some(h.to_owned())]
}

#[test]
fn last_sums_its_series_with_one_a_step_late() {
    let dir = root("stats-last-late");
    let mut seg = segment(&dir, NOW, 1);
    let a = key("conns", Kind::Gauge, "", &[("host", "a")]);
    let b = key("conns", Kind::Gauge, "", &[("host", "b")]);
    for n in 1..=5 {
        minute(&mut seg, &a, NOW - n * M, &gauge(&[10.0], NOW - n * M + 50));
    }
    // b's newest minute is not in yet: its reading before holds.
    for n in 2..=5 {
        minute(&mut seg, &b, NOW - n * M, &gauge(&[20.0], NOW - n * M + 50));
    }
    done(seg);
    let s = stats(
        &dir,
        &query("conns", Agg::Last, NOW - 5 * M, NOW, Step::Every(M)),
        AT,
    );
    let want: Vec<_> = (1..=5).rev().map(|n| (NOW - n * M, 30.0)).collect();
    assert_eq!(series0(&s), want);
    assert_eq!(total(&s), Some(30.0));
}

#[test]
fn last_on_a_6_hour_step_across_a_deploy_counts_only_the_new_release() {
    let dir = root("stats-last-deploy");
    let mut seg = segment(&dir, NOW, 1);
    let old = key("conns", Kind::Gauge, "", &[("release", "1.0")]);
    let new = key("conns", Kind::Gauge, "", &[("release", "1.1")]);
    for h in 0..12 {
        let at = DAY0 + h * HOUR;
        if h < 9 {
            hour(&mut seg, &old, at, &gauge(&[5.0], at + HOUR - 10));
        } else {
            hour(&mut seg, &new, at, &gauge(&[7.0], at + HOUR - 10));
        }
        seg.add_hour_built(at).unwrap();
    }
    done(seg);
    let q = query("conns", Agg::Last, DAY0, NOW, Step::Every(6 * HOUR));
    let s = stats(&dir, &q, AT);
    assert_eq!(s.step, Some(6 * HOUR));
    assert_eq!(series0(&s), [(DAY0, 5.0), (DAY0 + 6 * HOUR, 7.0)]);
    assert_eq!(total(&s), Some(7.0), "1.0 stopped 3 hours before the end");
}

#[test]
fn a_staleness_marker_ends_a_carry() {
    let dir = root("stats-stale");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("queue", Kind::Gauge, "", &[]);
    minute(&mut seg, &k, NOW - 5 * M, &gauge(&[9.0], NOW - 290));
    minute(&mut seg, &k, NOW - 4 * M, &stale(NOW - 200));
    done(seg);
    let s = stats(
        &dir,
        &query("queue", Agg::Last, NOW - 5 * M, NOW, Step::Every(M)),
        AT,
    );
    assert_eq!(
        series0(&s),
        [(NOW - 5 * M, 9.0)],
        "not carried to 4 more steps"
    );
    assert_eq!(total(&s), None);
}

#[test]
fn shared_needs_more_than_one_writer_in_most_minutes() {
    let dir = root("stats-shared");
    let mut seg = segment(&dir, NOW, 1);
    let many = key("q3", Kind::Gauge, "", &[]);
    let restart = key("q2", Kind::Gauge, "", &[]);
    for n in 1..=5 {
        let mut row = gauge(&[1.0], NOW - n * M + 30);
        row.writers = if n == 3 { 1 } else { 3 };
        minute(&mut seg, &many, NOW - n * M, &row);
        row.writers = if n == 3 { 2 } else { 1 };
        minute(&mut seg, &restart, NOW - n * M, &row);
    }
    done(seg);
    let s = stats(
        &dir,
        &query("q3", Agg::Avg, NOW - 5 * M, NOW, Step::Whole),
        AT,
    );
    assert_eq!((s.shared, s.writers), (true, 3));
    let s = stats(
        &dir,
        &query("q2", Agg::Avg, NOW - 5 * M, NOW, Step::Whole),
        AT,
    );
    assert_eq!((s.shared, s.writers), (false, 2));
}

#[test]
fn an_hour_read_takes_a_segments_unmarked_hour_from_its_minute_rows() {
    let dir = root("stats-unmarked");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("req", Kind::Counter, "1", &[]);
    let (h8, h9) = (DAY0 + 8 * HOUR, DAY0 + 9 * HOUR);
    hour(&mut seg, &k, h8, &counter(100.0));
    seg.add_hour_built(h8).unwrap();
    minute(&mut seg, &k, h8 + M, &counter(100.0));
    // Hour 9 has no marker: its hour row may be half built.
    hour(&mut seg, &k, h9, &counter(999.0));
    minute(&mut seg, &k, h9, &counter(3.0));
    minute(&mut seg, &k, h9 + 5 * M, &counter(4.0));
    done(seg);
    let s = stats(
        &dir,
        &query("req", Agg::Sum, h8, h9 + HOUR, Step::Every(HOUR)),
        AT,
    );
    assert_eq!(series0(&s), [(h8, 100.0), (h9, 7.0)]);
    assert_eq!(total(&s), Some(107.0));
    assert_eq!(s.rows, 3, "hour 8 and the 2 minute rows of hour 9 folded");
}

#[test]
fn an_hour_read_of_marked_hours_touches_no_minute_row() {
    let dir = root("stats-marked");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("req", Kind::Counter, "1", &[]);
    let (h8, h9) = (DAY0 + 8 * HOUR, DAY0 + 9 * HOUR);
    for (h, sum) in [(h8, 60.0), (h9, 90.0)] {
        for n in 0..3 {
            minute(&mut seg, &k, h + n * M, &counter(sum / 3.0));
        }
        hour(&mut seg, &k, h, &counter(sum));
        seg.add_hour_built(h).unwrap();
    }
    done(seg);
    let s = stats(
        &dir,
        &query("req", Agg::Sum, h8, h9 + HOUR, Step::Every(HOUR)),
        AT,
    );
    assert_eq!(series0(&s), [(h8, 60.0), (h9, 90.0)]);
    assert_eq!(s.rows, 2, "the hour rows only");
}

#[test]
fn rows_of_two_segments_of_a_day_with_the_same_ids_are_read_apart() {
    let dir = root("stats-two-segments");
    let a = key("req", Kind::Counter, "1", &[("host", "a")]);
    let b = key("req", Kind::Counter, "1", &[("host", "b")]);
    let mut first = segment(&dir, NOW, 1);
    minute(&mut first, &a, NOW - 3 * M, &counter(1.0));
    assert_eq!(id(&mut first, &a), 1);
    done(first);
    let mut second = segment(&dir, NOW, 2);
    minute(&mut second, &b, NOW - 2 * M, &counter(10.0));
    minute(&mut second, &a, NOW - 2 * M, &counter(100.0));
    assert_eq!((id(&mut second, &b), id(&mut second, &a)), (1, 2));
    done(second);
    let mut q = query("req", Agg::Sum, NOW - 5 * M, NOW, Step::Whole);
    q.by = vec!["host".to_owned()];
    let s = stats(&dir, &q, AT);
    let totals: Vec<_> = (s.groups.iter())
        .map(|g| (g.key.clone(), g.total.map(|t| t.value)))
        .collect();
    assert_eq!(totals, [(host("a"), Some(101.0)), (host("b"), Some(10.0))]);
    assert_eq!(s.series, 2);
}

#[test]
fn a_percentile_merges_series_of_different_bounds() {
    let dir = root("stats-bounds");
    let mut seg = segment(&dir, NOW, 1);
    let a = key("lat", Kind::Histogram, "ms", &[("host", "a")]);
    let b = key("lat", Kind::Histogram, "ms", &[("host", "b")]);
    hist_minute(
        &mut seg,
        &a,
        NOW - 2 * M,
        &[5.0, 15.0, 25.0],
        &[10.0, 20.0, 30.0],
    );
    hist_minute(
        &mut seg,
        &b,
        NOW - 2 * M,
        &[12.0, 22.0, 40.0],
        &[15.0, 25.0, 50.0],
    );
    done(seg);
    let mut got = Vec::new();
    for agg in [Agg::P50, Agg::P90] {
        let s = stats(&dir, &query("lat", agg, NOW - 5 * M, NOW, Step::Whole), AT);
        assert_eq!(
            (s.from_buckets, s.no_buckets, s.series),
            (Some("explicit"), 0, 2)
        );
        let t = s.groups[0].total.expect("a total");
        got.push((agg.as_str(), (t.value * 1e6).round() / 1e6, t.bound));
    }
    assert_eq!(got, MERGED);
}

/// Of 5, 15 and 25 in buckets to 10, 20 and 30, and 12, 22 and 40 in
/// buckets to 15, 25 and 50: each spread over its bucket, cut at the
/// rows' `min` and `max`: 3 of the 6 values lie below 17.5 (5 to 10,
/// 12 to 15, three quarters of 10 to 20, a quarter of 15 to 25), and 5.4
/// below 31.
const MERGED: [(&str, f64, Bound); 2] = [("p50", 17.5, Bound::Exact), ("p90", 31.0, Bound::Exact)];

#[test]
fn a_zero_budget_answers_nothing_read_with_unscanned_to() {
    let dir = root("stats-budget");
    let mut seg = segment(&dir, NOW, 1);
    minute(
        &mut seg,
        &key("req", Kind::Counter, "1", &[]),
        NOW - M,
        &counter(5.0),
    );
    done(seg);
    let q = query("req", Agg::Sum, NOW - 5 * M, NOW, Step::Every(M));
    let s = metric_stats(&dir, &q, AT, &Budget::checks(0)).unwrap();
    assert!(s.partial);
    assert_eq!(s.unscanned_to, Some(NOW), "nothing before the end was read");
    assert_eq!((s.groups.len(), s.rows), (0, 0));
}
