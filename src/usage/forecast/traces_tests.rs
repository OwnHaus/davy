//! The trace part of the forecast.

use super::*;
use crate::usage::forecast::{Fill, WhatIf, forecast, tests::filling};

const GB: u64 = 1_000_000_000;
const MB: u64 = 1_000_000;

fn day(s: &str) -> Date {
    s.parse().unwrap()
}

/// 2026-11-24, the day of `filling`.
fn today() -> Date {
    day("2026-11-24")
}

/// `spans` counted on each of the days that end yesterday, 2026-11-23.
fn counted(spans: &[u64]) -> Vec<TraceDay> {
    let n = i64::try_from(spans.len()).unwrap();
    (0..n)
        .zip(spans)
        .map(|(i, s)| TraceDay {
            day: today().checked_sub((n - i).days()).unwrap(),
            spans: *s,
            cut: false,
        })
        .collect()
}

/// Each of `days` on disk, `bytes` each.
fn sizes(days: &[TraceDay], bytes: u64) -> Vec<(Date, u64)> {
    days.iter().map(|d| (d.day, bytes)).collect()
}

fn input(days: Vec<TraceDay>, closed: Vec<(Date, u64)>) -> TraceInput {
    TraceInput {
        days,
        closed,
        now: 0,
        longest_days: 30,
    }
}

/// Midnight UTC of `today`, ns.
fn midnight() -> i64 {
    1_795_478_400 * 1_000_000_000
}

#[test]
fn spans_on_seven_closed_days_measure_their_bytes_per_span_and_the_mean_count() {
    let days = counted(&[
        1_000_000, 1_200_000, 800_000, 1_000_000, 1_000_000, 900_000, 1_100_000,
    ]);
    // 150 bytes a span on each day.
    let closed: Vec<_> = days.iter().map(|d| (d.day, d.spans * 150)).collect();
    let t = traces(&input(days, closed), None, today(), midnight()).unwrap();
    assert_eq!(
        t,
        Traces {
            spans_per_day: 1_000_000,
            bytes_per_span: 150,
            own_days: 7,
            basis: ErrorBasis::Measured,
            growth: 150 * MB,
            longest_days: 30,
            // 30 closed days and today.
            steady_state: 4_650 * MB,
        }
    );
}

#[test]
fn a_cold_day_a_late_span_made_hot_again_measures_nothing() {
    let days = counted(&[1_000_000; 7]);
    // With one hot day, 2026-11-23 is hot and 2026-11-19, already cold,
    // got 1 MB of late spans again.
    let closed = vec![(day("2026-11-19"), MB), (day("2026-11-23"), 150 * MB)];
    let t = traces(&input(days, closed), Some(1), today(), midnight()).unwrap();
    // 150 bytes a span on the one day that measures, 190 on the 6 others.
    assert_eq!(t.bytes_per_span, 184);
    assert_eq!(t.own_days, 1);
    assert_eq!(t.basis, ErrorBasis::Blended);
}

#[test]
fn a_day_retention_cut_or_too_small_measures_nothing_and_the_rest_blend_with_the_prior() {
    let mut days = counted(&[1_000_000, 1_000_000, 1_000_000, 50_000]);
    days[1].cut = true;
    let mut closed = sizes(&days, 100 * MB);
    closed[3].1 = 50 * MB;
    let t = traces(&input(days, closed), None, today(), midnight()).unwrap();
    // 100 bytes a span on the 2 days that measure, 190 on the 5 others.
    assert_eq!(
        (t.own_days, t.basis, t.bytes_per_span),
        (2, ErrorBasis::Blended, 164)
    );
    // 3,050,000 spans over the 4 days since the first.
    assert_eq!(t.spans_per_day, 762_500);
}

#[test]
fn spans_of_today_alone_are_scaled_to_a_day_at_the_bytes_of_the_benchmark() {
    let days = vec![TraceDay {
        day: today(),
        spans: 600,
        cut: false,
    }];
    let six = midnight() + 6 * 3_600 * 1_000_000_000;
    let t = traces(&input(days.clone(), Vec::new()), None, today(), six).unwrap();
    assert_eq!(
        (t.spans_per_day, t.bytes_per_span, t.basis, t.growth),
        (2_400, PRIOR_HOT, ErrorBasis::Footprint, 456_000)
    );
    // Within the first hour, as if an hour had passed.
    let t = traces(&input(days, Vec::new()), None, today(), midnight() + 1).unwrap();
    assert_eq!(t.spans_per_day, 14_400);
}

#[test]
fn a_late_span_of_days_ago_does_not_pull_down_the_first_week() {
    let span = |day, spans| TraceDay {
        day,
        spans,
        cut: false,
    };
    let noon = midnight() + 12 * 3_600 * 1_000_000_000;
    // Counting began today; one span ended 6 days ago.
    let late = vec![span(day("2026-11-18"), 1), span(today(), 2_000_000)];
    let t = traces(&input(late, Vec::new()), None, today(), noon).unwrap();
    assert_eq!(t.spans_per_day, 4_000_000);
    // Spans a client clock dates tomorrow count as today's.
    let ahead = vec![span(day("2026-11-25"), 1_000)];
    let t = traces(&input(ahead, Vec::new()), None, today(), noon).unwrap();
    assert_eq!(t.spans_per_day, 2_000);
    // A whole week counted is its mean, whatever today holds.
    let mut week = counted(&[1_000_000; 7]);
    week.push(span(today(), 2_000_000));
    let t = traces(&input(week, Vec::new()), None, today(), noon).unwrap();
    assert_eq!(t.spans_per_day, 1_000_000);
}

#[test]
fn no_span_counted_or_on_the_disk_is_no_trace_part() {
    assert_eq!(
        traces(&input(Vec::new(), Vec::new()), None, today(), midnight()),
        None
    );
    // Trace days a server once stored are still on the disk.
    let old = TraceInput {
        now: 10 * MB,
        ..input(Vec::new(), Vec::new())
    };
    let t = traces(&old, None, today(), midnight()).unwrap();
    assert_eq!((t.spans_per_day, t.growth, t.steady_state), (0, 0, 0));
}

#[test]
fn days_past_the_hot_days_take_the_cold_bytes_per_span() {
    let days = counted(&[1_000_000; 7]);
    let closed: Vec<_> = days.iter().map(|d| (d.day, d.spans * 150)).collect();
    let t = traces(&input(days.clone(), closed), Some(3), today(), midnight()).unwrap();
    // Only the 3 hot closed days measure: 150 bytes a span blended with 4
    // days of the prior, 172. Today and 3 closed days at 172, 27 at 36.
    assert_eq!((t.growth, t.steady_state), (172 * MB, 688 * MB + 972 * MB));
    // Hot days past the retention keep every day hot.
    let closed: Vec<_> = days.iter().map(|d| (d.day, d.spans * 150)).collect();
    let t = traces(&input(days.clone(), closed), Some(45), today(), midnight()).unwrap();
    assert_eq!(t.steady_state, 4_650 * MB);
    // A cold day never takes more than a hot one.
    let closed: Vec<_> = days.iter().map(|d| (d.day, d.spans * 20)).collect();
    let t = traces(&input(days, closed), Some(7), today(), midnight()).unwrap();
    // Today and 7 closed days at 20 bytes a span, 23 at 20.
    assert_eq!((t.bytes_per_span, t.steady_state), (20, 620 * MB));
}

#[test]
fn spans_fill_the_disk_beside_logs_until_the_longest_trace_retention() {
    // 10,000,000 spans a day at 150 bytes: 1.5 GB a day, 10.5 GB on disk.
    let days = counted(&[10_000_000; 7]);
    let closed = sizes(&days, 1_500 * MB);
    let mut input = filling();
    input.davy += 10_500 * MB;
    input.fixed += 10_500 * MB;
    input.traces = Some(TraceInput {
        now: 10_500 * MB,
        ..self::input(days, closed)
    });
    let f = forecast(&input, &WhatIf::default()).unwrap();
    assert_eq!(
        f.traces.map(|t| (t.growth, t.steady_state)),
        Some((1_500 * MB, 46_500 * GB / 1_000))
    );
    // 150 GB to the limit at 8 GB of logs and 1.5 GB of spans a day.
    assert_eq!(
        (f.days_left, f.full_on),
        (Some(16), Some(day("2026-12-10")))
    );
    // 248 GB of logs, 10 GB of SQLite and uploads and 46.5 GB of spans.
    assert_eq!(f.steady_state, 304_500 * MB);
    assert_eq!(
        f.estimate.map(|e| (e.steady_state, e.fill)),
        Some((304_500 * MB, Fill::new(today(), Some(16))))
    );
    // With 3 hot days only they measure, 172 bytes a span with the prior,
    // and 27 of the 30 closed days take 36: 6.88 GB hot and 9.72 GB cold.
    input.hot_days = Some(3);
    let f = forecast(&input, &WhatIf::default()).unwrap();
    assert_eq!(
        f.traces.map(|t| (t.growth, t.steady_state)),
        Some((1_720 * MB, 16_600 * MB))
    );
}
