//! The minute marks: the server's, written once when a minute it took
//! points for from start to end closes, and a project's refused requests.

use super::*;

/// The committed marks of `NOW`'s day: project, minute and refused.
fn marks_of(state: &State) -> Vec<(i64, i64, Option<u64>)> {
    state
        .segment(day(NOW))
        .map_or_else(Vec::new, |s| store::marks(s).expect("marks"))
}

fn server(minutes: &[i64]) -> Vec<(i64, i64, Option<u64>)> {
    minutes.iter().map(|m| (0, *m, None)).collect()
}

/// Ticks every 10 seconds after `from` through `to`, as the writer does
/// while it runs, with `refusals`.
fn run_with(state: &mut State, refusals: &Refusals, from: i64, to: i64) {
    let mut at = from;
    while at < to {
        at = (at + 10).min(to);
        state.tick(refusals, at * NS).expect("tick");
    }
}

fn run(state: &mut State, from: i64, to: i64) {
    run_with(state, &Refusals::default(), from, to);
}

#[test]
fn the_server_marks_each_minute_once_at_its_close_empty_or_not() {
    let dir = root("marks-close");
    let mut state = start(&dir, NOW);
    run(&mut state, NOW, NOW + 119);
    assert_eq!(marks_of(&state), []);
    tick(&mut state, NOW + 120);
    assert_eq!(marks_of(&state), server(&[NOW]), "an empty minute too");
    add(&mut state, vec![count("sent", NOW + 70, 1.0)], NOW + 130);
    run(&mut state, NOW + 120, NOW + 150);
    assert_eq!(marks_of(&state), server(&[NOW]));
    run(&mut state, NOW + 150, NOW + 190);
    assert_eq!(marks_of(&state), server(&[NOW, NOW + 60]));
}

#[test]
fn a_start_within_a_minute_leaves_it_unmarked() {
    let dir = root("marks-start");
    let mut state = start(&dir, NOW + 30);
    run(&mut state, NOW + 30, NOW + 180);
    assert_eq!(marks_of(&state), server(&[NOW + 60]));
}

#[test]
fn the_minutes_of_a_kill_stay_unmarked() {
    let dir = root("marks-kill");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    run(&mut state, NOW + 20, NOW + 90);
    drop(state);

    let mut state = start(&dir, NOW + 300);
    run(&mut state, NOW + 300, NOW + 420);
    assert_eq!(marks_of(&state), server(&[NOW + 300]));
}

#[test]
fn a_clean_stop_leaves_its_minute_unmarked() {
    let dir = root("marks-stop");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    state
        .stop(&Refusals::default(), (NOW + 100) * NS)
        .expect("stop");

    let state = start(&dir, NOW + 110);
    assert_eq!(marks_of(&state), []);
    let got = rows(&state, Doc::Minute, NOW, NOW + 60);
    assert_eq!(sums(&got), [(NOW, 1, Some(1.0))], "its rows are written");
}

#[test]
fn a_minute_reopened_by_a_late_or_spread_point_is_not_marked_again() {
    let dir = root("marks-reopen");
    let mut state = start(&dir, NOW);
    run(&mut state, NOW, NOW + 180);
    assert_eq!(marks_of(&state), server(&[NOW, NOW + 60]));
    let mut spread = count("sent", NOW + 60, 2.0);
    spread.span = Some((NOW, NOW + 60));
    add(
        &mut state,
        vec![count("sent", NOW + 10, 1.0), spread],
        NOW + 200,
    );
    tick(&mut state, NOW + 200);
    assert_eq!(rows(&state, Doc::Minute, NOW, NOW + 120).len(), 2);
    assert_eq!(marks_of(&state), server(&[NOW, NOW + 60]));
}

#[test]
fn the_minutes_at_the_disk_floor_stay_unmarked() {
    let dir = root("marks-floor");
    let mut state = start(&dir, NOW);
    state.taking(false, (NOW + 30) * NS);
    state.taking(false, (NOW + 40) * NS);
    state.taking(true, (NOW + 90) * NS);
    run(&mut state, NOW + 90, NOW + 240);
    assert_eq!(marks_of(&state), server(&[NOW + 120]));
}

#[test]
fn refused_requests_are_marked_by_project() {
    let dir = root("marks-refused");
    let mut state = start(&dir, NOW);
    let refusals = Refusals::default();
    refusals.count(5, (NOW + 10) * NS);
    refusals.count(5, (NOW + 50) * NS);
    refusals.count(6, (NOW + 70) * NS);
    run_with(&mut state, &refusals, NOW, NOW + 120);
    assert_eq!(marks_of(&state), [(0, NOW, None), (5, NOW, Some(2))]);
    state.stop(&refusals, (NOW + 130) * NS).expect("stop");

    let state = start(&dir, NOW + 140);
    let expected = [(0, NOW, None), (5, NOW, Some(2)), (6, NOW + 60, Some(1))];
    assert_eq!(marks_of(&state), expected, "a stop writes what is left");
}

#[test]
fn a_sleep_between_two_ticks_leaves_its_minutes_unmarked() {
    let dir = root("marks-sleep");
    let mut state = start(&dir, NOW);
    run(&mut state, NOW, NOW + 130);
    assert_eq!(marks_of(&state), server(&[NOW]));
    // Asleep for eight hours: the next tick comes at once after.
    let woke = NOW + 130 + 8 * HOUR;
    run(&mut state, woke - 10, woke + 180);
    // It ran through NOW + 60 before it slept, and the first whole
    // minute after it woke is the next one.
    let after = server(&[NOW, NOW + 60, woke - woke % 60 + 60]);
    assert_eq!(marks_of(&state), after, "none of the minutes asleep");
}

#[test]
fn a_gap_is_more_than_90_seconds_without_a_run() {
    let dir = root("marks-gap");
    let mut state = start(&dir, NOW);
    tick(&mut state, NOW + 90);
    tick(&mut state, NOW + 120);
    assert_eq!(marks_of(&state), server(&[NOW]), "90 seconds is no gap");
    tick(&mut state, NOW + 211);
    run(&mut state, NOW + 211, NOW + 400);
    let marked = server(&[NOW, NOW + 60, NOW + 240]);
    assert_eq!(marks_of(&state), marked, "91 seconds is");
}

#[test]
fn a_clock_that_steps_back_marks_no_minute_twice() {
    let dir = root("marks-back");
    let mut state = start(&dir, NOW);
    let refusals = Refusals::default();
    run_with(&mut state, &refusals, NOW, NOW + 300);
    let before = marks_of(&state);
    assert_eq!(before, server(&[NOW, NOW + 60, NOW + 120, NOW + 180]));
    // Ten minutes back, a refusal counted then, and on again.
    refusals.count(5, (NOW - 300) * NS);
    run_with(&mut state, &refusals, NOW - 300, NOW + 420);
    let marks = marks_of(&state);
    let mut minutes: Vec<_> = marks.iter().map(|(p, m, _)| (*p, *m)).collect();
    minutes.sort_unstable();
    minutes.dedup();
    assert_eq!(minutes.len(), marks.len(), "no mark twice: {marks:?}");
    let refused: Vec<_> = marks.iter().filter(|(p, ..)| *p == 5).collect();
    // Counted into the first minute not drained yet.
    assert_eq!(refused, [&(5, NOW + 240, Some(1))]);
}

#[test]
fn no_minute_is_marked_before_the_server_serves() {
    let dir = root("marks-serving");
    let mut state = start(&dir, NOW);
    state.not_serving();
    run(&mut state, NOW, NOW + 200);
    assert_eq!(marks_of(&state), []);
    state.serving((NOW + 200) * NS);
    run(&mut state, NOW + 200, NOW + 400);
    assert_eq!(marks_of(&state), server(&[NOW + 240]));
}

#[test]
fn refusals_hold_a_bounded_number_of_minutes_and_projects() {
    let refusals = Refusals::default();
    let keys = crate::metrics::minutes::marks::REFUSED_KEYS;
    let n = i64::try_from(keys).expect("keys") + 10;
    for project in 0..n {
        refusals.count(project, NOW * NS);
    }
    refusals.count(0, NOW * NS);
    assert_eq!(refusals.keys(), keys);
    let drained = refusals.drain(NOW + 60);
    assert_eq!(
        drained.first(),
        Some(&((NOW, 0), 2)),
        "a key held still counts"
    );
}

#[test]
fn a_bind_within_a_second_leaves_that_minute_unmarked() {
    let dir = root("marks-bind");
    let mut state = start(&dir, NOW - 30);
    state.not_serving();
    state.serving(NOW * NS + 700_000_000);
    run(&mut state, NOW - 30, NOW + 190);
    assert_eq!(marks_of(&state), server(&[NOW + 60]));
}

#[test]
fn a_long_tick_is_no_gap_of_the_writers() {
    let dir = root("marks-long-tick");
    let mut state = start(&dir, NOW);
    let reads = std::cell::Cell::new(0);
    // The tick at NOW + 10 takes 95 seconds: its clock reads NOW + 105
    // as it ends.
    let clock = || {
        reads.set(reads.get() + 1);
        (if reads.get() == 1 {
            NOW + 10
        } else {
            NOW + 105
        }) * NS
    };
    state.tick_on(&Refusals::default(), &clock).expect("tick");
    assert_eq!(reads.get(), 2);
    run(&mut state, NOW + 105, NOW + 190);
    assert_eq!(marks_of(&state), server(&[NOW, NOW + 60]));
}

#[test]
fn a_restart_on_a_clock_that_stepped_back_marks_no_minute_twice() {
    let dir = root("marks-back-restart");
    let mut state = start(&dir, NOW);
    run(&mut state, NOW, NOW + 300);
    assert_eq!(
        marks_of(&state),
        server(&[NOW, NOW + 60, NOW + 120, NOW + 180])
    );
    drop(state);

    // Started again five minutes back, then on.
    let mut state = start(&dir, NOW);
    run(&mut state, NOW, NOW + 420);
    let marked = server(&[NOW, NOW + 60, NOW + 120, NOW + 180, NOW + 240, NOW + 300]);
    assert_eq!(marks_of(&state), marked);
}

#[test]
fn a_refusal_whose_commit_failed_is_marked_at_the_next_tick() {
    let dir = root("marks-refused-again");
    let mut state = start(&dir, NOW);
    let refusals = Refusals::default();
    refusals.count(5, (NOW + 10) * NS);
    run_with(&mut state, &refusals, NOW, NOW + 110);
    state.days.segment(day(NOW)).expect("open");
    state.days.get_mut(day(NOW)).expect("open").fail.commit = true;
    assert!(state.tick(&refusals, (NOW + 120) * NS).is_err());
    assert_eq!(refusals.keys(), 0, "lost with the segment, not yet back");

    run_with(&mut state, &refusals, NOW + 120, NOW + 130);
    let both = [(0, NOW, None), (5, NOW, Some(1))];
    assert_eq!(marks_of(&state), both, "the server's is written again");
}

#[test]
fn a_server_mark_lost_with_its_segment_is_written_again_in_the_window() {
    let dir = root("marks-server-again");
    let mut state = start(&dir, NOW);
    run(&mut state, NOW, NOW + 110);
    state.days.segment(day(NOW)).expect("open");
    state.days.get_mut(day(NOW)).expect("open").fail.commit = true;
    assert!(state.tick(&Refusals::default(), (NOW + 120) * NS).is_err());
    run(&mut state, NOW + 120, NOW + 190);
    assert_eq!(marks_of(&state), server(&[NOW, NOW + 60]));

    // Lost again, and the day fails until the minute leaves the window.
    state.days.get_mut(day(NOW)).expect("open").fail.commit = true;
    assert!(state.tick(&Refusals::default(), (NOW + 250) * NS).is_err());
    state.days.unopenable = Some(day(NOW));
    let past = NOW + 2 * 60 + MINUTE + BEHIND;
    assert!(state.tick(&Refusals::default(), past * NS).is_err());
    state.days.unopenable = None;
    tick(&mut state, past + 10);
    let segment = state.segment(day(NOW)).expect("open");
    let marks = store::marks(segment).expect("marks");
    assert!(
        !marks.contains(&(0, NOW + 120, None)),
        "past the window it is not written: {marks:?}"
    );
}

#[test]
fn refusals_past_their_bound_leave_their_minutes_unmarked() {
    let dir = root("marks-refused-bound");
    let mut state = start(&dir, NOW);
    let refusals = Refusals::default();
    let keys = i64::try_from(crate::metrics::minutes::marks::REFUSED_KEYS).expect("keys");
    // Held for a minute far ahead, so none is written in the test.
    for project in 1..=keys {
        refusals.count(project, (NOW + HOUR) * NS);
    }
    refusals.count(1, (NOW + 70) * NS);
    refusals.put_back(vec![((NOW + 180, 2), 1)]);
    run_with(&mut state, &refusals, NOW, NOW + 310);
    assert_eq!(
        marks_of(&state),
        server(&[NOW, NOW + 120]),
        "a minute whose refusal was not held reads as a gap, never as zeros"
    );
}

#[test]
fn a_restart_stepped_back_across_midnight_marks_no_minute_twice() {
    let dir = root("marks-back-midnight");
    let midnight = NOW + 16 * HOUR;
    let mut state = start(&dir, midnight - 120);
    run(&mut state, midnight - 120, midnight + 300);
    let tomorrow = |state: &State| {
        let segment = state.segment(day(midnight)).expect("open");
        store::marks(segment).expect("marks")
    };
    let marked = server(&[midnight, midnight + 60, midnight + 120, midnight + 180]);
    assert_eq!(tomorrow(&state), marked);
    drop(state);

    // Started again at 23:30, the day before, then on.
    let mut state = start(&dir, midnight - 30 * 60);
    assert!(state.segment(day(midnight)).is_some(), "tomorrow is opened");
    run(&mut state, midnight - 30 * 60, midnight + 300);
    assert_eq!(tomorrow(&state), marked);
}

#[test]
fn a_gap_that_ends_within_a_second_leaves_that_minute_unmarked() {
    let dir = root("marks-gap-second");
    let mut state = start(&dir, NOW);
    state.taking(false, (NOW + 30) * NS);
    state.taking(true, (NOW + 60) * NS + 700_000_000);
    run(&mut state, NOW + 61, NOW + 240);
    assert_eq!(marks_of(&state), server(&[NOW + 120]));

    let dir = root("marks-sleep-second");
    let mut state = start(&dir, NOW);
    tick(&mut state, NOW + 10);
    state
        .tick(&Refusals::default(), (NOW + 180) * NS + 500_000_000)
        .expect("tick");
    run(&mut state, NOW + 181, NOW + 360);
    assert_eq!(marks_of(&state), server(&[NOW + 240]));
}

#[test]
fn a_day_that_keeps_failing_across_midnight_stops_no_marks_of_the_next() {
    // 23:57 UTC: today fails from 23:59 on, tomorrow stays whole.
    let t = NOW + 15 * HOUR + 57 * 60;
    let (today, tomorrow) = (day(t), day(t + 180));
    let dir = root("marks-failing-day");
    let mut state = start(&dir, t - 60);
    tick(&mut state, t);
    state.days.close(today).expect("close");
    state.days.unopenable = Some(today);
    let mut at = t;
    while at < t + 480 {
        at += 60;
        assert!(state.tick(&Refusals::default(), at * NS).is_err(), "{at}");
    }
    let midnight = t + 180;
    let marks = |state: &State, d: Date| {
        state
            .segment(d)
            .map_or_else(Vec::new, |s| store::marks(s).expect("marks"))
    };
    let next: Vec<i64> = (0..4).map(|i| midnight + i * 60).collect();
    assert_eq!(marks(&state, tomorrow), server(&next), "tomorrow is marked");

    state.days.unopenable = None;
    tick(&mut state, t + 540);
    let caught = [t - 60, t, t + 60, t + 120];
    assert_eq!(marks(&state, today), server(&caught), "today catches up");
    assert_eq!(
        marks(&state, tomorrow),
        server(&[&next[..], &[midnight + 240]].concat())
    );
}
