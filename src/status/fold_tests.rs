use super::*;
use crate::status::DAY_MS;

/// Day 20,000, 2024-10-04, a day long after the monitor was made.
const D: Day = Day(20_000);
const S: i64 = 20_000 * DAY_MS;
const E: i64 = S + DAY_MS;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

/// A closed day of an HTTP monitor checked at half past each minute,
/// with no incident and no maintenance.
fn http() -> Input {
    Input {
        day: D,
        now: E + HOUR,
        created_at: S - 40 * DAY_MS,
        http: true,
        before: Before::Check(S - MIN / 2),
        checks: minutes(0, 24 * 60),
        next: Some(E + MIN / 2),
        every: vec![(0, MIN)],
        incidents: vec![],
        components: vec![],
    }
}

/// The checks at half past each minute from minute `from` to `to` of D.
fn minutes(from: i64, to: i64) -> Vec<i64> {
    (from..to).map(|m| S + m * MIN + MIN / 2).collect()
}

fn parts(i: &Input) -> (i64, i64) {
    let r = fold(i);
    (r.unseen_ms, r.down_ms)
}

fn component(component: i64, maint_ms: i64, maint_down_ms: i64) -> ComponentDay {
    ComponentDay {
        component,
        touched: maint_ms > 0,
        maint_ms,
        maint_down_ms,
    }
}

#[test]
fn a_day_checked_each_minute_is_all_up() {
    assert_eq!(fold(&http()), Rolled::default());
}

#[test]
fn an_incident_across_midnight_splits_between_its_days() {
    let mut i = http();
    i.incidents = vec![(S - HOUR, Some(S + 2 * HOUR))];
    assert_eq!(parts(&i), (0, 2 * HOUR));
    i.incidents = vec![(E - HOUR, Some(E + 2 * HOUR))];
    assert_eq!(parts(&i), (0, HOUR));
}

#[test]
fn an_open_incident_is_down_to_the_end_of_a_closed_day_and_to_now_today() {
    let mut i = http();
    i.incidents = vec![(S + 20 * HOUR, None)];
    assert_eq!(parts(&i), (0, 4 * HOUR));
    i.now = S + 21 * HOUR;
    i.checks = minutes(0, 21 * 60);
    i.next = None;
    assert_eq!(parts(&i), (0, HOUR));
}

#[test]
fn maintenance_over_down_time_counts_the_down_time_inside_it() {
    let mut i = http();
    i.incidents = vec![(S + 2 * HOUR, Some(S + 4 * HOUR))];
    i.components = vec![(7, vec![(S + HOUR, S + 3 * HOUR)]), (8, vec![])];
    let r = fold(&i);
    assert_eq!((r.unseen_ms, r.down_ms), (0, 2 * HOUR));
    assert_eq!(
        r.components,
        [component(7, 2 * HOUR, HOUR), component(8, 0, 0)]
    );
}

#[test]
fn an_http_gap_while_davy_was_stopped_is_unseen_past_its_first_interval() {
    let mut i = http();
    i.checks = [minutes(0, 10 * 60), minutes(12 * 60, 24 * 60)].concat();
    // From 10:00:30, a minute after the last check, to 12:00:30.
    assert_eq!(parts(&i), (2 * HOUR, 0));
    // Three intervals is a slow check, not a stop.
    i.checks = [minutes(0, 600), minutes(602, 24 * 60)].concat();
    assert_eq!(parts(&i), (0, 0));
    i.checks = [minutes(0, 600), minutes(603, 24 * 60)].concat();
    assert_eq!(parts(&i), (3 * MIN, 0));
}

#[test]
fn an_open_incident_across_a_stop_is_unseen_for_the_stop() {
    let mut i = http();
    i.checks = [minutes(0, 10 * 60), minutes(12 * 60, 24 * 60)].concat();
    i.incidents = vec![(S + 8 * HOUR, None)];
    assert_eq!(parts(&i), (2 * HOUR, 14 * HOUR));
}

#[test]
fn a_heartbeats_open_incident_stays_down_across_a_stop() {
    let mut i = http();
    i.http = false;
    i.checks = vec![S + HOUR];
    i.next = None;
    i.incidents = vec![(S + 2 * HOUR, None)];
    assert_eq!(parts(&i), (0, 22 * HOUR));
}

#[test]
fn a_monitor_made_at_noon_is_unseen_until_its_first_check() {
    let mut i = http();
    i.created_at = S + 12 * HOUR;
    i.before = Before::Never;
    i.checks = minutes(12 * 60, 24 * 60);
    assert_eq!(parts(&i), (12 * HOUR + MIN / 2, 0));
    // A day before the monitor was made is all unseen.
    i.checks = vec![];
    i.next = None;
    i.created_at = E + HOUR;
    assert_eq!(parts(&i), (DAY_MS, 0));
}

#[test]
fn a_heartbeat_never_pinged_is_unseen_all_day() {
    let mut i = http();
    i.http = false;
    i.created_at = S + 6 * HOUR;
    i.before = Before::Never;
    i.checks = vec![];
    i.next = None;
    i.incidents = vec![(S + 8 * HOUR, None)];
    assert_eq!(parts(&i), (DAY_MS, 0));
}

#[test]
fn a_gap_across_midnight_is_unseen_on_both_days() {
    // Stopped at 22:00 the day before, started at 01:00.
    let mut i = http();
    i.before = Before::Check(S - 2 * HOUR - MIN);
    i.checks = minutes(60, 24 * 60);
    assert_eq!(parts(&i), (HOUR + MIN / 2, 0));
    let mut before = http();
    before.day = Day(D.0 - 1);
    before.checks = (0..22 * 60).map(|m| S - DAY_MS + m * MIN).collect();
    before.before = Before::Check(S - DAY_MS - MIN);
    before.next = Some(S + HOUR + MIN / 2);
    assert_eq!(parts(&before), (2 * HOUR, 0));
}

#[test]
fn the_oldest_kept_day_judges_the_stretch_before_its_first_check_alone() {
    let mut i = http();
    i.before = Before::Gone;
    i.checks = minutes(3 * 60, 24 * 60);
    assert_eq!(parts(&i), (3 * HOUR + MIN / 2, 0));
    i.checks = minutes(2, 24 * 60);
    assert_eq!(parts(&i), (0, 0));
    i.checks = vec![];
    i.next = None;
    assert_eq!(parts(&i), (DAY_MS, 0));
}

#[test]
fn a_change_of_every_in_a_backfill_judges_each_gap_by_its_own_interval() {
    let mut i = http();
    let tens = (0..72).map(|k| S + 12 * HOUR + k * 10 * MIN + MIN / 2);
    i.checks = minutes(0, 12 * 60).into_iter().chain(tens).collect();
    i.every = vec![(0, MIN), (S + 12 * HOUR, 10 * MIN)];
    assert_eq!(parts(&i), (0, 0));
    // Judged by one minute, each ten minute gap is unseen past a minute,
    // the last one up to midnight.
    i.every = vec![(0, MIN)];
    assert_eq!(parts(&i), (72 * 9 * MIN - MIN / 2, 0));
    // A time before the first row takes the first row's interval.
    i.every = vec![(S + 12 * HOUR, 10 * MIN)];
    assert_eq!(parts(&i), (0, 0));
}

#[test]
fn a_raised_interval_leaves_no_unseen_gap() {
    let mut i = http();
    // Each minute until noon, then each hour from the last check, the
    // first one due an hour after the raise.
    let last = S + 12 * HOUR - MIN / 2;
    let hours = (1..12).map(|h| last + h * HOUR);
    i.checks = minutes(0, 12 * 60).into_iter().chain(hours).collect();
    i.next = Some(last + 12 * HOUR);
    i.every = vec![(0, MIN), (S + 12 * HOUR, HOUR)];
    assert_eq!(parts(&i), (0, 0));
    // A stop after the raise is judged by the hour: from 15:59:30 to
    // 23:59:30, unseen past its first hour.
    i.checks.retain(|t| *t < S + 16 * HOUR);
    assert_eq!(parts(&i), (7 * HOUR, 0));
}

#[test]
fn a_clock_that_stepped_back_makes_no_negative_span() {
    let mut i = http();
    i.incidents = vec![(S + 5 * HOUR, Some(S + 4 * HOUR))];
    i.checks.reverse();
    assert_eq!(parts(&i), (0, 0));
    // A fold at a time before the day counts nothing.
    i.now = S - HOUR;
    i.incidents = vec![(S + HOUR, None)];
    assert_eq!(fold(&i), Rolled::default());
}

#[test]
fn a_clock_that_ran_ahead_counts_nothing_past_now() {
    let mut i = http();
    i.now = S + 10 * HOUR;
    i.checks = minutes(0, 10 * 60);
    i.checks.push(S + 15 * HOUR);
    i.next = None;
    i.incidents = vec![(S + 12 * HOUR, None)];
    i.components = vec![(7, vec![(S + 11 * HOUR, S + 13 * HOUR)])];
    let r = fold(&i);
    assert_eq!((r.unseen_ms, r.down_ms), (0, 0));
    assert_eq!(
        r.components,
        [ComponentDay {
            component: 7,
            touched: true,
            maint_ms: 0,
            maint_down_ms: 0
        }]
    );
}

#[test]
fn one_monitor_on_two_pages_has_maintenance_only_on_one_component() {
    let mut i = http();
    i.incidents = vec![(S, Some(S + 3 * HOUR))];
    i.components = vec![(1, vec![(S + HOUR, S + 2 * HOUR)]), (2, vec![])];
    let r = fold(&i);
    assert_eq!(r.down_ms, 3 * HOUR);
    assert_eq!(r.components, [component(1, HOUR, HOUR), component(2, 0, 0)]);
}

#[test]
fn maintenance_while_unseen_is_unseen() {
    let mut i = http();
    i.checks = [minutes(0, 10 * 60), minutes(12 * 60, 24 * 60)].concat();
    i.components = vec![(1, vec![(S + 11 * HOUR, S + 13 * HOUR)])];
    let r = fold(&i);
    assert_eq!(r.unseen_ms, 2 * HOUR);
    assert_eq!(r.components, [component(1, HOUR - MIN / 2, 0)]);
}
