//! `metric_stats` cut by the budget: the steps a cut day left half read
//! are left out, `last` the ones that lack its readings too, and what a
//! percentile could not read is still counted.

use super::fixture::*;
use super::*;
use crate::metrics::{
    Kind,
    read::{Budget, DAY, MINUTE},
    row::Row,
};
use std::path::Path;

const M: i64 = MINUTE;

/// Each answer of `q` at `now` a budget of 0 to 400 checks cuts.
fn cuts(dir: &Path, q: &StatsQuery, now: i64) -> Vec<Stats> {
    (0..400)
        .map(|n| metric_stats(dir, q, now, &Budget::checks(n)).expect("stats"))
        .filter(|s| s.unscanned_to.is_some())
        .collect()
}

/// Hour rows of a counter of 1 each hour from `from` to `to`, each
/// day's in its own segment, all hours built.
fn hours(dir: &Path, from: i64, to: i64) {
    let k = key("req", Kind::Counter, "1", &[]);
    let mut at = from;
    while at < to {
        let mut seg = segment(dir, at, 1);
        let end = (day_start_of(at) + DAY).min(to);
        while at < end {
            hour(&mut seg, &k, at, &counter(1.0));
            seg.add_hour_built(at).unwrap();
            at += HOUR;
        }
        done(seg);
    }
}

fn day_start_of(at: i64) -> i64 {
    at.div_euclid(DAY) * DAY
}

/// Asserts each cut answer of `q` keeps only whole steps: those from
/// where it says it is whole, one of `want`, each of `per` hours; and
/// that one answer is whole from `want[0]`.
fn whole_steps_only(dir: &Path, q: &StatsQuery, now: i64, per: f64, want: &[i64]) {
    let cut = cuts(dir, q, now);
    let mut seen = Vec::new();
    for s in &cut {
        let from = s.unscanned_to.expect("cut");
        if s.step.is_none() {
            // Cut before a series was found: nothing at all.
            assert_eq!(s.groups.len(), 0);
            continue;
        }
        assert!(want.contains(&from), "{from} is not a step after a day");
        let got = series0(s);
        assert!(
            got.iter()
                .all(|(at, v)| *at >= from && (*v - per).abs() < 1e-9),
            "{got:?}"
        );
        let sum: f64 = got.iter().map(|(_, v)| v).sum();
        assert_eq!(total(s).unwrap_or(0.0), sum, "the total of the steps kept");
        assert_eq!(f64::from(u32::try_from(s.rows).unwrap()), sum, "rows kept");
        seen.push(from);
    }
    assert!(seen.contains(&want[0]), "no cut answered from {}", want[0]);
}

#[test]
fn a_cut_leaves_out_the_6_hour_step_across_midnight() {
    let dir = root("stats-cut-6h");
    let t = DAY0 + 2 * DAY;
    hours(&dir, t - 2 * DAY, t + 12 * HOUR);
    let q = query(
        "req",
        Agg::Sum,
        t - 21 * HOUR,
        t + 12 * HOUR,
        Step::Every(6 * HOUR),
    );
    let now = t + 12 * HOUR + 2 * M;
    let full = stats(&dir, &q, now);
    assert_eq!(series0(&full).len(), 5, "from t - 21h to t + 9h");
    // Cut in day t - 1: the step from t - 3h is half read.
    whole_steps_only(&dir, &q, now, 6.0, &[t + 3 * HOUR, t + 9 * HOUR]);
}

#[test]
fn a_cut_leaves_out_the_day_step_across_midnight() {
    let dir = root("stats-cut-1d");
    let t = DAY0 + 2 * DAY;
    hours(&dir, t - 2 * DAY, t + 12 * HOUR);
    let since = t - 2 * DAY + 3 * HOUR;
    let q = query("req", Agg::Sum, since, t + 12 * HOUR, Step::Every(DAY));
    let now = t + 12 * HOUR + 2 * M;
    assert_eq!(series0(&stats(&dir, &q, now)).len(), 2);
    // Cut in day t - 2: from t - 21h whole; in day t - 1: nothing.
    whole_steps_only(&dir, &q, now, 24.0, &[t - 21 * HOUR, t + 3 * HOUR]);
}

#[test]
fn a_cut_last_leaves_out_the_steps_that_lack_its_readings() {
    let dir = root("stats-cut-last");
    let k = key("conns", Kind::Gauge, "", &[]);
    for d in [DAY0 - DAY, DAY0] {
        let mut seg = segment(&dir, d, 1);
        for n in 0..24 * 60 {
            let at = d + n * M;
            if (DAY0 - 20 * M..DAY0 + 20 * M).contains(&at) && n % 4 == 0 {
                minute(&mut seg, &k, at, &gauge(&[1.0], at + 30));
            }
        }
        done(seg);
    }
    let q = query(
        "conns",
        Agg::Last,
        DAY0 - 10 * M,
        DAY0 + 10 * M,
        Step::Every(M),
    );
    let now = NOW + 2 * M;
    assert_eq!(
        series0(&stats(&dir, &q, now)).len(),
        20,
        "each minute carried"
    );
    let cut = cuts(&dir, &q, now);
    let from = DAY0 + FRESH;
    assert!(cut.iter().any(|s| s.unscanned_to == Some(from)));
    for s in cut.iter().filter(|s| s.unscanned_to == Some(from)) {
        assert!(series0(s).iter().all(|(at, _)| *at >= from));
        assert!(!series0(s).is_empty(), "the steps from {from} carry");
    }
}

#[test]
fn a_percentile_reads_one_bucket_of_no_bounds() {
    let dir = root("stats-no-bounds");
    let mut seg = segment(&dir, NOW, 1);
    let k = key("lat", Kind::Histogram, "ms", &[]);
    hist_minute(&mut seg, &k, NOW - 2 * M, &[5.0, 15.0], &[]);
    done(seg);
    let s = stats(
        &dir,
        &query("lat", Agg::P50, NOW - 5 * M, NOW, Step::Whole),
        NOW + 2 * M,
    );
    assert_eq!(
        (s.from_buckets, s.no_buckets, s.skipped),
        (Some("explicit"), 0, 0)
    );
    let t = s.groups[0].total.expect("a total");
    assert!((5.0..=15.0).contains(&t.value), "{}", t.value);
}

#[test]
fn a_percentile_of_rows_without_buckets_says_so() {
    let dir = root("stats-no-buckets");
    let mut seg = segment(&dir, NOW, 1);
    let mut row = Row::empty(Kind::Histogram);
    (row.count, row.sum, row.min, row.max) = (2, Some(20.0), Some(5.0), Some(15.0));
    for host in ["a", "b"] {
        let k = key("lat", Kind::Histogram, "ms", &[("host", host)]);
        minute(&mut seg, &k, NOW - 2 * M, &row);
    }
    done(seg);
    let mut q = query("lat", Agg::P95, NOW - 5 * M, NOW, Step::Whole);
    q.by = vec!["host".to_owned()];
    let s = stats(&dir, &q, NOW + 2 * M);
    assert_eq!(s.no_buckets, 2, "both rows, though no group has a value");
}

/// Minute rows of 1 each minute and the hour rows they fold into, of a
/// counter `req` and a histogram `lat`, from `from` to `to`, whole
/// hours, each day's in its own segment, all hours built.
fn minutes_and_hours(dir: &Path, from: i64, to: i64) {
    let c = key("req", Kind::Counter, "1", &[]);
    let h = key("lat", Kind::Histogram, "ms", &[]);
    let mut at = from;
    while at < to {
        let mut seg = segment(dir, at, 1);
        let end = (day_start_of(at) + DAY).min(to);
        while at < end {
            for n in 0..60 {
                minute(&mut seg, &c, at + n * M, &counter(1.0));
                minute(&mut seg, &h, at + n * M, &log_hist(&[5.0]));
            }
            hour(&mut seg, &c, at, &counter(60.0));
            hour(&mut seg, &h, at, &log_hist(&[5.0; 60]));
            seg.add_hour_built(at).unwrap();
            at += HOUR;
        }
        done(seg);
    }
}

/// Asserts each cut `none` rate of `name` over `[since, until)` at `now`
/// is 1 a minute and the rate of the same query from where it says it is
/// whole, and that one cut is whole from `whole_from`.
fn cut_rate_is_whole(dir: &Path, name: &str, (since, until): (i64, i64), now: i64, from: i64) {
    let q = query(name, Agg::Rate, since, until, Step::Whole);
    let mut seen = false;
    for s in cuts(dir, &q, now) {
        let kept = s.unscanned_to.expect("cut");
        if kept >= s.to || s.series == 0 {
            assert_eq!(total(&s), None, "nothing whole, no rate");
            continue;
        }
        let whole = stats(dir, &query(name, Agg::Rate, kept, until, Step::Whole), now);
        let (got, want) = (total(&s).expect("a rate"), total(&whole).expect("a rate"));
        assert!(
            (got - want).abs() < 1e-12,
            "{name} from {kept}: {got}, whole {want}"
        );
        assert!(
            (got - 1.0 / 60.0).abs() < 1e-12,
            "{name} from {kept}: {got}"
        );
        seen |= kept == from;
    }
    assert!(seen, "{name}: no cut answered from {from}");
}

#[test]
fn a_cut_whole_rate_divides_by_the_seconds_it_kept() {
    let dir = root("stats-cut-rate-none");
    let t = DAY0 + 2 * DAY;
    minutes_and_hours(&dir, t - 2 * DAY, t + 12 * HOUR);
    let now = t + 12 * HOUR + 2 * M;
    for name in ["req", "lat"] {
        // Hour rows: cut in the first day, whole from the second.
        let hours = (t - 40 * HOUR, t + 12 * HOUR);
        cut_rate_is_whole(&dir, name, hours, now, t - DAY);
        // Minute rows, and a range that ends 10 minutes past midnight.
        cut_rate_is_whole(&dir, name, (t - 6 * HOUR, t + 6 * HOUR), now, t);
        cut_rate_is_whole(&dir, name, (t - 6 * HOUR, t + 10 * M), now, t);
    }
}

/// Minute rows of gauge `conns` of hosts `a` (1) and `b` (2) from
/// `t - 10m` to `t + 30m`, and of `c` (4) only until `t - 1m`, each
/// read 30 s into its minute.
fn carried_in(dir: &Path, t: i64) {
    let hosts = [
        ("a", 1.0, t + 30 * M),
        ("b", 2.0, t + 30 * M),
        ("c", 4.0, t),
    ];
    for d in [t - DAY, t] {
        let mut seg = segment(dir, d, 1);
        for (host, v, end) in hosts {
            let k = key("conns", Kind::Gauge, "", &[("host", host)]);
            for at in (t - 10 * M..end)
                .step_by(60)
                .filter(|at| day_start_of(*at) == d)
            {
                minute(&mut seg, &k, at, &gauge(&[v], at + 30));
            }
        }
        done(seg);
    }
}

#[test]
fn a_cut_whole_last_of_minute_rows_keeps_nothing_the_cut_day_carries_into() {
    let dir = root("stats-cut-last-none");
    let t = DAY0;
    carried_in(&dir, t);
    let now = NOW + 2 * M;
    // At t + 2m host c's reading of t - 30 s still counts.
    let q = query("conns", Agg::Last, t - 10 * M, t + 2 * M, Step::Whole);
    assert_eq!(total(&stats(&dir, &q, now)), Some(7.0));
    let cut = cuts(&dir, &q, now);
    assert!(cut.iter().any(|s| s.series > 0), "a cut after the series");
    for s in &cut {
        assert_eq!(s.unscanned_to, Some(s.to), "the cut day carries into to");
        assert_eq!((s.groups.len(), s.rows), (0, 0), "nothing kept");
    }
    // At t + 20m it no longer does: whole from t + FRESH.
    let q = query("conns", Agg::Last, t - 10 * M, t + 20 * M, Step::Whole);
    assert_eq!(total(&stats(&dir, &q, now)), Some(3.0));
    let cut = cuts(&dir, &q, now);
    assert!(cut.iter().any(|s| s.unscanned_to == Some(t + FRESH)));
    for s in cut.iter().filter(|s| s.unscanned_to == Some(t + FRESH)) {
        assert_eq!(total(s), Some(3.0));
    }
}

/// Minute rows of gauge `conns` from `t - 10m` to `t + 20m`, of 3
/// writers from `t` to `t + 5m` and of 1 else.
fn writers_at_midnight(dir: &Path, t: i64) {
    let k = key("conns", Kind::Gauge, "", &[]);
    for d in [t - DAY, t] {
        let mut seg = segment(dir, d, 1);
        for at in (t - 10 * M..t + 20 * M).step_by(60) {
            if day_start_of(at) == d {
                let mut row = gauge(&[1.0], at + 30);
                row.writers = if (t..t + 5 * M).contains(&at) { 3 } else { 1 };
                minute(&mut seg, &k, at, &row);
            }
        }
        done(seg);
    }
}

#[test]
fn a_cut_counts_writers_only_of_the_steps_it_kept() {
    let dir = root("stats-cut-writers");
    let t = DAY0;
    writers_at_midnight(&dir, t);
    let now = NOW + 2 * M;
    // One 15m step from t - 10m: a cut in the day before keeps nothing.
    let q = query(
        "conns",
        Agg::Avg,
        t - 10 * M,
        t + 5 * M,
        Step::Every(15 * M),
    );
    let full = stats(&dir, &q, now);
    assert_eq!((full.shared, full.writers), (false, 3));
    let cut = cuts(&dir, &q, now);
    assert!(cut.iter().any(|s| s.series > 0), "a cut after the series");
    for s in &cut {
        assert_eq!(s.unscanned_to, Some(s.to));
        assert_eq!((s.shared, s.writers, s.rows), (false, 0, 0), "nothing kept");
    }
    // Two steps: the second, from t + 5m, is kept with 1 writer.
    let q = query(
        "conns",
        Agg::Avg,
        t - 10 * M,
        t + 20 * M,
        Step::Every(15 * M),
    );
    let cut = cuts(&dir, &q, now);
    assert!(cut.iter().any(|s| s.unscanned_to == Some(t + 5 * M)));
    for s in cut.iter().filter(|s| s.unscanned_to == Some(t + 5 * M)) {
        assert_eq!((s.shared, s.writers, s.rows), (false, 1, 15));
    }
}

#[test]
fn a_cut_keeps_the_exemplar_of_a_step_it_kept() {
    let dir = root("stats-cut-exemplar");
    let t = DAY0 + DAY;
    let k = key("lat", Kind::Histogram, "ms", &[]);
    let hours = [(t - 2 * HOUR, 1.0), (t, 900.0), (t + 4 * HOUR, 5.0)];
    for d in [t - DAY, t] {
        let mut seg = segment(&dir, d, 1);
        for (at, v) in hours.into_iter().filter(|(at, _)| day_start_of(*at) == d) {
            let row = with_exemplar(log_hist(&[v]), 1, v, at + 10 * M);
            hour(&mut seg, &k, at, &row);
            seg.add_hour_built(at).unwrap();
        }
        done(seg);
    }
    let q = query(
        "lat",
        Agg::Count,
        t - 3 * HOUR,
        t + 9 * HOUR,
        Step::Every(6 * HOUR),
    );
    let now = t + 12 * HOUR + 2 * M;
    let exemplar = |s: &Stats| s.groups.first()?.exemplar.map(|e| e.value());
    assert_eq!(exemplar(&stats(&dir, &q, now)), Some(900.0));
    // A cut in the day before leaves out the step from 21:00 and its 900.
    let cut = cuts(&dir, &q, now);
    let kept: Vec<_> = cut
        .iter()
        .filter(|s| s.unscanned_to == Some(t + 3 * HOUR))
        .collect();
    assert!(!kept.is_empty(), "no cut answered from 03:00");
    for s in kept {
        assert_eq!(exemplar(s), Some(5.0));
    }
}

/// Hour rows of gauge `conns` of `hosts` hosts from `t`, a midnight, to
/// `end`, and of host 0 at `t - 2h`, each day's in its own segment.
fn hour_gauges(dir: &Path, t: i64, end: i64, hosts: usize) {
    for d in (t - DAY..end).step_by(86_400) {
        let mut seg = segment(dir, d, 1);
        for at in (t - 2 * HOUR..end).step_by(3_600) {
            if day_start_of(at) != d {
                continue;
            }
            let n = if at < t { 1 } else { hosts };
            for h in 0..n {
                let k = key("conns", Kind::Gauge, "", &[("host", &format!("h{h:02}"))]);
                hour(&mut seg, &k, at, &gauge(&[1.0], at + 30 * M));
            }
            seg.add_hour_built(at).unwrap();
        }
        done(seg);
    }
}

/// Asserts no cut of `q` at `now` is partial for the day before `from`,
/// which its rows do not reach.
fn no_cut_before_from(dir: &Path, q: &StatsQuery, now: i64) {
    let full = stats(dir, q, now);
    assert_eq!((full.step, full.partial), (Some(HOUR), false));
    for s in cuts(dir, q, now).iter().filter(|s| s.series > 0) {
        assert_ne!(s.unscanned_to, Some(s.from), "a cut of a day not read");
    }
}

#[test]
fn a_picked_step_of_hour_rows_is_not_cut_by_the_day_before() {
    let dir = root("stats-cut-pick-hours");
    let t = DAY0 - DAY;
    let end = t + 31 * HOUR;
    let now = end + 2 * M;
    hour_gauges(&dir, t, end, 1);
    // 31 hours: past 120 steps of 15m, so the pick reads hour rows.
    let q = query("conns", Agg::Last, t, end, Step::Pick);
    assert!(hours_only(&q, (t, end), now));
    let short = query("conns", Agg::Last, t, t + 12 * HOUR, Step::Pick);
    assert!(!hours_only(&short, (t, t + 12 * HOUR), now));
    let early = query("conns", Agg::Last, t - 40 * DAY, t - 39 * DAY, Step::Pick);
    assert!(hours_only(&early, (t - 40 * DAY, t - 39 * DAY), now));
    no_cut_before_from(&dir, &q, now);
}

/// Hour rows of gauge `conns`: of host 0 at `t - 2h`, of 51 hosts at
/// `t + 9h` and of 200 more at `t + 11h`, so the series pass reads more
/// than the rows pass of a range to `t + 10h`.
fn many_hosts(dir: &Path, t: i64) {
    let rows = [
        (t - 2 * HOUR, 0..1),
        (t + 9 * HOUR, 0..51),
        (t + 11 * HOUR, 51..251),
    ];
    for d in [t - DAY, t] {
        let mut seg = segment(dir, d, 1);
        for (at, hosts) in rows.iter().filter(|(at, _)| day_start_of(*at) == d) {
            for h in hosts.clone() {
                let k = key("conns", Kind::Gauge, "", &[("host", &format!("h{h:03}"))]);
                hour(&mut seg, &k, *at, &gauge(&[1.0], at + 30 * M));
            }
            seg.add_hour_built(*at).unwrap();
        }
        done(seg);
    }
}

#[test]
fn a_catalog_cut_before_the_rows_of_a_picked_hour_step_leaves_nothing_out() {
    let dir = root("stats-cut-pick-groups");
    let t = DAY0 + DAY;
    let now = t + 12 * HOUR + 2 * M;
    many_hosts(&dir, t);
    // 10 hours could take 5m steps, but not for 51 groups shown.
    let mut q = query("conns", Agg::Last, t, t + 10 * HOUR, Step::Pick);
    (q.by, q.limit) = (vec!["host".to_owned()], Some(50));
    assert!(!hours_only(&q, (t, t + 10 * HOUR), now));
    no_cut_before_from(&dir, &q, now);
}
