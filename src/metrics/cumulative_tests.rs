use super::*;
use crate::metrics::{Bounds, HashKey, Kind, SeriesKey, otlp_attributes};
use std::convert::Infallible;

const SECOND: i64 = 1_000_000_000;
const DAY: i64 = 24 * HOUR_NS;
/// 2027-01-15 08:00:00 UTC, a whole minute.
const NOW: i64 = 1_800_000_000 * SECOND;
const P: i64 = 1;

fn series(kind: Kind) -> SeriesKey {
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    SeriesKey::new("requests", kind, "", attrs).expect("series")
}

fn sum(id: u128, start: i64, at: i64, v: f64) -> Draft {
    Draft {
        point: Point {
            project_id: P,
            series: series(Kind::Counter),
            at,
            value: Value::Count(v),
            exemplar: None,
            stream: None,
            span: None,
        },
        cumulative: Some(Cumulative { id, start }),
    }
}

fn hist(id: u128, start: i64, at: i64, bounds: &[f64], counts: &[u64]) -> Draft {
    let bounds = Bounds::new(bounds, &HashKey::new([3; 32])).expect("bounds");
    let count = counts.iter().sum();
    let value = Value::buckets(bounds, counts.to_vec(), count, None, None, None).expect("value");
    Draft {
        point: Point {
            project_id: P,
            series: series(Kind::Histogram),
            at,
            value,
            exemplar: None,
            stream: None,
            span: None,
        },
        cumulative: Some(Cumulative { id, start }),
    }
}

fn take(s: &mut Streams, drafts: Vec<Draft>, now: i64) -> (Vec<Point>, Taken) {
    take_in(s, P, drafts, now)
}

fn take_in(s: &mut Streams, project: i64, drafts: Vec<Draft>, now: i64) -> (Vec<Point>, Taken) {
    let mut out = Vec::new();
    let taken = s
        .take(project, drafts, now, |batch| {
            out = batch.points;
            Ok::<_, Infallible>(())
        })
        .unwrap_or_else(|e| match e {});
    (out, taken)
}

/// The values of points that are counts.
fn counts(points: &[Point]) -> Vec<f64> {
    points
        .iter()
        .map(|p| match p.value {
            Value::Count(v) => v,
            _ => f64::NAN,
        })
        .collect()
}

fn buckets(p: &Point) -> Vec<u64> {
    match &p.value {
        Value::Buckets(b) => b.counts().to_vec(),
        _ => Vec::new(),
    }
}

/// A state whose project took its first metric request two hours before
/// [`NOW`], so its horizon is an hour before it.
fn aged() -> Streams {
    let mut s = Streams::default();
    take(&mut s, vec![], NOW - 2 * HOUR_NS);
    assert_eq!(s.horizon(P), Some(NOW - HOUR_NS));
    s
}

fn minute(m: i64) -> i64 {
    NOW + m * MINUTE
}

#[test]
fn a_sum_resets_by_a_lower_value() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    let (points, _) = take(&mut s, vec![sum(1, start, NOW, 10.0)], NOW);
    assert_eq!(
        counts(&points),
        [10.0],
        "a stream seen from its start counts whole"
    );
    assert_eq!(
        points[0].span, None,
        "30 seconds after its start is not spread"
    );
    let (points, _) = take(&mut s, vec![sum(1, start, minute(1), 25.0)], minute(1));
    assert_eq!(counts(&points), [15.0]);
    let (points, _) = take(&mut s, vec![sum(1, start, minute(2), 4.0)], minute(2));
    assert_eq!(counts(&points), [4.0], "a lower value counts from zero");
    let (points, _) = take(&mut s, vec![sum(1, start, minute(3), 6.0)], minute(3));
    assert_eq!(counts(&points), [2.0]);
}

#[test]
fn a_histogram_resets_by_a_lower_bucket() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    let b = [1.0, 10.0];
    let (points, _) = take(&mut s, vec![hist(1, start, NOW, &b, &[1, 2, 0])], NOW);
    assert_eq!(buckets(&points[0]), [1, 2, 0]);
    let (points, _) = take(
        &mut s,
        vec![hist(1, start, minute(1), &b, &[2, 3, 1])],
        minute(1),
    );
    assert_eq!(buckets(&points[0]), [1, 1, 1]);
    // A higher count, but its middle bucket fell from 3 to 1.
    let (points, _) = take(
        &mut s,
        vec![hist(1, start, minute(2), &b, &[3, 1, 3])],
        minute(2),
    );
    assert_eq!(
        buckets(&points[0]),
        [3, 1, 3],
        "a lower bucket counts from zero"
    );
    let Value::Buckets(v) = &points[0].value else {
        panic!("buckets");
    };
    assert_eq!(v.count(), 7);
    // New bounds cannot be told apart from the old: a baseline.
    let (points, taken) = take(
        &mut s,
        vec![hist(1, start, minute(3), &[5.0], &[4, 4])],
        minute(3),
    );
    assert_eq!(points, []);
    assert_eq!(taken.baselines, 1);
    let (points, _) = take(
        &mut s,
        vec![hist(1, start, minute(4), &[5.0], &[5, 4])],
        minute(4),
    );
    assert_eq!(buckets(&points[0]), [1, 0]);
}

#[test]
fn a_restart_with_a_new_start_counts_whole() {
    let mut s = aged();
    let first = NOW - 30 * SECOND;
    take(&mut s, vec![sum(1, first, NOW, 10.0)], NOW);
    take(&mut s, vec![sum(1, first, minute(1), 40.0)], minute(1));
    let restart = minute(2);
    let at = restart + 30 * SECOND;
    let (points, taken) = take(&mut s, vec![sum(2, restart, at, 3.0)], at);
    assert_eq!(counts(&points), [3.0]);
    assert_eq!(taken.baselines, 0);
}

#[test]
fn two_writers_with_distinct_starts_add_up() {
    let mut s = aged();
    let (a, b) = (NOW - 40 * SECOND, NOW - 20 * SECOND);
    let mut total = 0.0;
    for (m, va, vb) in [(0, 5.0, 1.0), (1, 9.0, 4.0), (2, 12.0, 10.0)] {
        let at = minute(m);
        let (points, _) = take(&mut s, vec![sum(1, a, at, va), sum(2, b, at, vb)], at);
        total += counts(&points).iter().sum::<f64>();
    }
    assert_eq!(
        total, 22.0,
        "each writer's total, never one read as the other's reset"
    );
}

#[test]
fn a_point_out_of_order_is_skipped() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    take(&mut s, vec![sum(1, start, minute(2), 10.0)], minute(2));
    let (points, taken) = take(
        &mut s,
        vec![
            sum(1, start, minute(1), 8.0),
            sum(1, start, minute(2), 10.0),
        ],
        minute(2),
    );
    assert_eq!(points, []);
    assert_eq!(taken.skipped, 2, "an earlier point and a retried one");
    let (points, _) = take(&mut s, vec![sum(1, start, minute(3), 11.0)], minute(3));
    assert_eq!(counts(&points), [1.0]);
}

#[test]
fn a_start_of_0_or_at_the_points_time_counts_nothing() {
    let mut s = aged();
    let (points, taken) = take(
        &mut s,
        vec![sum(1, 0, NOW, 10.0), sum(2, NOW, NOW, 20.0)],
        NOW,
    );
    assert_eq!(points, []);
    assert_eq!(taken.baselines, 2);
    let (points, _) = take(
        &mut s,
        vec![sum(1, 0, minute(1), 11.0), sum(2, NOW, minute(1), 23.0)],
        minute(1),
    );
    assert_eq!(counts(&points), [1.0, 3.0]);
}

#[test]
fn a_stream_evicted_and_seen_three_days_later_counts_nothing() {
    // Two entries a project.
    let mut s = Streams::new(4 * ENTRY);
    take(&mut s, vec![], NOW - 2 * HOUR_NS);
    let start = NOW - 30 * SECOND;
    let (points, _) = take(&mut s, vec![sum(1, start, NOW, 100.0)], NOW);
    assert_eq!(counts(&points), [100.0]);
    let later = minute(1);
    take(
        &mut s,
        vec![
            sum(2, later - SECOND, later, 1.0),
            sum(3, later - SECOND, later, 1.0),
        ],
        later,
    );
    assert_eq!(s.len(P), 2, "the first stream was evicted");
    assert!(s.horizon(P) >= Some(start));
    let at = NOW + 3 * DAY;
    let (points, taken) = take(&mut s, vec![sum(1, start, at, 1_000.0)], at);
    assert_eq!(points, [], "its total since start never counts again");
    assert_eq!(taken.baselines, 1);
    let (points, _) = take(
        &mut s,
        vec![sum(1, start, at + MINUTE, 1_005.0)],
        at + MINUTE,
    );
    assert_eq!(counts(&points), [5.0]);
}

#[test]
fn a_flood_in_one_project_evicts_none_of_anothers_streams() {
    let mut s = Streams::new(8 * ENTRY);
    take_in(&mut s, 2, vec![], NOW - 2 * HOUR_NS);
    let start = NOW - 30 * SECOND;
    take_in(
        &mut s,
        2,
        vec![sum(1, start, NOW, 1.0), sum(2, start, NOW, 1.0)],
        NOW,
    );
    let flood = (10..1_010).map(|id| sum(id, start, NOW, 1.0)).collect();
    take_in(&mut s, P, flood, NOW);
    assert_eq!(s.len(2), 2);
    assert_eq!(s.len(P), 4, "the flood keeps half the budget");
    assert!(s.bytes() <= 8 * ENTRY);
    let (points, _) = take_in(&mut s, 2, vec![sum(1, start, minute(1), 3.0)], minute(1));
    assert_eq!(counts(&points), [2.0], "the other project still counts");
}

#[test]
fn idle_projects_give_their_expired_room_to_a_live_one() {
    let mut s = Streams::new(12 * ENTRY);
    let start = NOW - 30 * SECOND;
    for idle in [2, 3] {
        let drafts = (0..4).map(|id| sum(id, start, NOW, 1.0)).collect();
        take_in(&mut s, idle, drafts, NOW);
    }
    assert_eq!(s.bytes(), 8 * ENTRY);
    // Both go quiet; their entries expire an hour after their first point.
    let later = NOW + 2 * HOUR_NS;
    let live = |at: i64, v: f64| {
        (0..6)
            .map(|id| sum(id, later - 30 * SECOND, at, v))
            .collect()
    };
    let (points, taken) = take(&mut s, live(later, 1.0), later);
    assert_eq!((points.len(), taken.baselines), (0, 6));
    assert_eq!(s.len(P), 6, "the expired entries went, not the live ones");
    assert!(s.bytes() <= 12 * ENTRY);
    let next = later + MINUTE;
    let (points, taken) = take(&mut s, live(next, 4.0), next);
    assert_eq!(counts(&points), [3.0; 6], "{taken:?}");
    assert_eq!(taken.baselines, 0);
}

#[test]
fn a_busy_refusal_leaves_the_state_and_its_retry_counts_once() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    take(&mut s, vec![sum(1, start, NOW, 10.0)], NOW);
    let batch = vec![sum(1, start, minute(1), 25.0)];
    let busy = s.take(P, batch.clone(), minute(1), |_| Err("busy"));
    assert_eq!(busy, Err("busy"));
    let (points, taken) = take(&mut s, batch.clone(), minute(1) + SECOND);
    assert_eq!(
        counts(&points),
        [15.0],
        "the retry counts what the refusal did not"
    );
    assert_eq!(taken, Taken::default());
    let (points, taken) = take(&mut s, batch, minute(1) + 2 * SECOND);
    assert_eq!(points, [], "a second retry is skipped");
    assert_eq!(taken.skipped, 1);
}

#[test]
fn a_quota_refusal_makes_every_stream_written_before_it_a_baseline() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    take(
        &mut s,
        vec![sum(1, start, NOW, 10.0), sum(2, start, NOW, 1.0)],
        NOW,
    );
    // The request of minute 1 is refused for the quota and drained.
    s.refused(P, minute(1) + SECOND);
    // Its retry, a 429 retried, loses the interval up to it.
    let (points, taken) = take(
        &mut s,
        vec![sum(1, start, minute(1), 30.0)],
        minute(1) + 5 * SECOND,
    );
    assert_eq!(points, []);
    assert_eq!(taken.baselines, 1);
    let (points, _) = take(
        &mut s,
        vec![
            sum(1, start, minute(2), 31.0),
            sum(2, start, minute(2), 50.0),
        ],
        minute(2),
    );
    assert_eq!(
        counts(&points),
        [1.0],
        "stream 2 was last written before the refusal"
    );
    let (points, _) = take(&mut s, vec![sum(2, start, minute(3), 52.0)], minute(3));
    assert_eq!(counts(&points), [2.0]);
}

#[test]
fn a_process_started_after_a_refusal_counts_whole() {
    let mut s = aged();
    s.refused(P, NOW);
    let before = NOW - SECOND;
    let after = NOW + SECOND;
    let at = minute(1);
    let (points, taken) = take(
        &mut s,
        vec![sum(1, before, at, 5.0), sum(2, after, at, 7.0)],
        at,
    );
    assert_eq!(counts(&points), [7.0]);
    assert_eq!(
        taken.baselines, 1,
        "a start before the refusal may hold refused points"
    );
}

#[test]
fn a_cron_job_over_three_hours_counts_every_run_once() {
    let mut s = aged();
    let mut runs = 0;
    let mut total = 0.0;
    for run in 0..18 {
        let start = minute(10 * run);
        let at = start + 5 * MINUTE;
        let id = u128::from(run.unsigned_abs());
        let (points, taken) = take(&mut s, vec![sum(id, start, at, 7.0)], at);
        assert_eq!(taken.baselines, 0, "run {run}");
        assert_eq!(
            points[0].span,
            Some(((start + MINUTE) / SECOND, at / SECOND)),
            "spread over its run"
        );
        runs += points.len();
        total += counts(&points)[0];
    }
    assert_eq!(runs, 18);
    assert_eq!(total, 126.0);
    assert!(s.len(P) <= 7, "runs seen over an hour ago expired");
}

#[test]
fn a_sender_clock_50_minutes_ahead_never_counts_twice() {
    let ahead = 50 * MINUTE;
    // A boot without state: a process that started ten minutes before it.
    let mut s = Streams::default();
    let start = NOW - 10 * MINUTE + ahead;
    let (points, taken) = take(&mut s, vec![sum(1, start, NOW + ahead, 500.0)], NOW);
    assert_eq!(points, [], "its total since start is not new to Davy");
    assert_eq!(taken.baselines, 1);

    // An eviction: a process seen from its start, then forgotten.
    let mut s = Streams::new(4 * ENTRY);
    take(&mut s, vec![], NOW - 2 * HOUR_NS);
    let start = NOW - 30 * SECOND + ahead;
    let (points, _) = take(&mut s, vec![sum(1, start, NOW + ahead, 10.0)], NOW);
    assert_eq!(counts(&points), [10.0]);
    let flood = (2..5)
        .map(|id| sum(id, start, minute(1) + ahead, 1.0))
        .collect();
    take(&mut s, flood, minute(1));
    assert_eq!(s.horizon(P), Some(start));
    let (points, taken) = take(
        &mut s,
        vec![sum(1, start, minute(2) + ahead, 12.0)],
        minute(2),
    );
    assert_eq!(points, [], "never 12 again");
    assert_eq!(taken.baselines, 1);
}

#[test]
fn a_stream_every_20_minutes_counts_from_its_second_point() {
    let mut s = aged();
    // Started long before the project's first request.
    let start = NOW - DAY;
    let mut seen = Vec::new();
    for (i, v) in [(0, 100.0), (1, 110.0), (2, 125.0), (3, 130.0)] {
        let at = minute(20 * i);
        let (points, _) = take(&mut s, vec![sum(1, start, at, v)], at);
        seen.extend(points);
    }
    assert_eq!(counts(&seen), [10.0, 15.0, 5.0]);
    assert!(
        seen.iter().all(|p| p.span.is_none()),
        "a regular interval is not spread"
    );
}

#[test]
fn a_stream_every_2_hours_is_counted_in_baselines() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    let mut baselines = 0;
    let mut seen = 0;
    for (i, v) in [(0, 10.0), (1, 20.0), (2, 30.0), (3, 40.0)] {
        let at = NOW + 2 * HOUR_NS * i;
        let (points, taken) = take(&mut s, vec![sum(1, start, at, v)], at);
        seen += points.len();
        baselines += taken.baselines;
    }
    assert_eq!(seen, 1, "only its first point, seen from its start");
    assert_eq!(baselines, 3);
}

#[test]
fn a_delta_over_15_minutes_is_one_point_with_a_15_minute_span() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    for (m, v) in [(0, 1.0), (1, 2.0), (2, 3.0)] {
        take(&mut s, vec![sum(1, start, minute(m), v)], minute(m));
    }
    let at = minute(17);
    let (points, _) = take(&mut s, vec![sum(1, start, at, 33.0)], at);
    assert_eq!(counts(&points), [30.0]);
    let (first, last) = points[0].span.expect("spread");
    assert_eq!((first, last), (minute(3) / SECOND, at / SECOND));
    assert_eq!((last - first) / 60 + 1, 15);
}

#[test]
fn a_gap_is_spread_over_at_most_60_minutes() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    take(&mut s, vec![sum(1, start, NOW, 1.0)], NOW);
    take(&mut s, vec![sum(1, start, minute(30), 2.0)], minute(30));
    // 80 minutes, within the hour and a half three intervals keep it.
    let at = minute(110);
    let (points, _) = take(&mut s, vec![sum(1, start, at, 3.0)], at);
    assert_eq!(counts(&points), [1.0]);
    assert_eq!(points[0].span, Some((at / SECOND - 59 * 60, at / SECOND)));
}

#[test]
fn a_batch_of_8192_points_after_a_14_minute_stop_takes_8192_rows() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    let batch = |at: i64, v: f64| (0..8_192).map(|id| sum(id, start, at, v)).collect();
    take(&mut s, batch(NOW, 1.0), NOW);
    take(&mut s, batch(minute(1), 2.0), minute(1));
    let at = minute(15);
    let (points, _) = take(&mut s, batch(at, 16.0), at);
    assert_eq!(points.len(), 8_192);
    assert!(
        points
            .iter()
            .all(|p| p.span == Some((minute(2) / SECOND, at / SECOND)))
    );
    assert_eq!(s.len(P), 8_192);
}

#[test]
fn a_stream_every_5_minutes_is_not_spread() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    let mut seen = Vec::new();
    for (i, v) in [(0, 0.0), (1, 10.0), (2, 20.0), (3, 30.0), (4, 40.0)] {
        let at = minute(5 * i);
        let (points, _) = take(&mut s, vec![sum(1, start, at, v)], at);
        seen.extend(points);
    }
    assert_eq!(counts(&seen), [0.0, 10.0, 10.0, 10.0, 10.0]);
    assert!(seen.iter().all(|p| p.span.is_none()));
}

#[test]
fn a_new_projects_first_point_from_an_old_process_is_a_baseline() {
    let mut s = Streams::default();
    let start = NOW - 14 * DAY;
    let (points, taken) = take(&mut s, vec![sum(1, start, NOW, 1e6)], NOW);
    assert_eq!(points, []);
    assert_eq!(taken.baselines, 1);
    let (points, _) = take(&mut s, vec![sum(1, start, minute(1), 1e6 + 4.0)], minute(1));
    assert_eq!(counts(&points), [4.0]);
}

#[test]
fn a_sender_newly_pointed_at_an_old_project_counts_its_total_once() {
    let mut s = Streams::default();
    take(&mut s, vec![], NOW - 21 * DAY);
    let start = NOW - 14 * DAY;
    let (points, _) = take(&mut s, vec![sum(1, start, NOW, 1e6)], NOW);
    assert_eq!(
        counts(&points),
        [1e6],
        "the residual: its total since start, once"
    );
    assert_eq!(points[0].span, Some((NOW / SECOND - 59 * 60, NOW / SECOND)));
    let (points, _) = take(&mut s, vec![sum(1, start, minute(1), 1e6 + 4.0)], minute(1));
    assert_eq!(counts(&points), [4.0]);
}

#[test]
fn a_start_after_the_points_time_is_refused_and_raises_no_horizon() {
    let mut s = Streams::new(2 * ENTRY);
    take(&mut s, vec![], NOW - 2 * HOUR_NS);
    let (points, taken) = take(&mut s, vec![sum(1, minute(30), NOW, 1.0)], NOW);
    assert_eq!(points, []);
    assert_eq!(taken.invalid, 1);
    assert_eq!(
        taken.reason.as_deref(),
        Some("start time after the point's time")
    );
    assert_eq!(s.len(P), 0, "it never reaches the state");
    assert_eq!(s.horizon(P), Some(NOW - HOUR_NS));
    let start = NOW - 30 * SECOND;
    take(
        &mut s,
        (2..10).map(|id| sum(id, start, NOW, 1.0)).collect(),
        NOW,
    );
    assert_eq!(s.horizon(P), Some(start), "the largest start that was held");
}

#[test]
fn a_cumulative_value_that_is_not_a_total_is_refused() {
    let mut s = aged();
    let mut draft = sum(1, NOW - SECOND, NOW, 1.0);
    draft.point.value = Value::Gauge(1.0);
    let (points, taken) = take(&mut s, vec![draft], NOW);
    assert_eq!(points, []);
    assert_eq!(taken.invalid, 1);
}

#[test]
fn an_infinite_increment_is_refused() {
    let mut s = aged();
    let start = NOW - SECOND;
    take(&mut s, vec![sum(1, start, NOW, -f64::MAX)], NOW);
    let (points, taken) = take(&mut s, vec![sum(1, start, minute(1), f64::MAX)], minute(1));
    assert_eq!(points, []);
    assert_eq!(taken.invalid, 1);
    assert!(taken.reason.expect("reason").contains("not finite"));
}

#[test]
fn deltas_pass_through_and_state_stays_in_budget() {
    let mut s = Streams::new(10 * ENTRY);
    let mut draft = sum(1, 0, NOW, 3.0);
    draft.cumulative = None;
    let (points, taken) = take(&mut s, vec![draft], NOW);
    assert_eq!(counts(&points), [3.0]);
    assert_eq!(taken, Taken::default());
    assert_eq!(s.bytes(), 0);
    let start = NOW - 30 * SECOND;
    let b: Vec<f64> = (0..128).map(f64::from).collect();
    let mut counts = vec![0; 129];
    counts[0] = 1;
    let many = (0..100)
        .map(|id| hist(id, start, NOW, &b, &counts))
        .collect();
    take(&mut s, many, NOW);
    assert!(
        s.bytes() <= 5 * ENTRY,
        "a project keeps half: {}",
        s.bytes()
    );
    assert!(s.len(P) >= 1);
}

#[path = "cumulative_bound_tests.rs"]
mod bound;
