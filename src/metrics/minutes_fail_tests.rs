//! A writer that fails, a clock that steps back, a batch at the edge of
//! the window and a batch past the memory bound.

use super::*;

/// A counter of `project`.
fn of(project: i64, at: i64, v: f64) -> Point {
    let mut p = count("sent", at, v);
    p.project_id = project;
    p
}

/// Project and sum of each of `rows`, in that order.
fn by_project(rows: &[Stored]) -> Vec<(i64, Option<f64>)> {
    let mut out: Vec<_> = rows.iter().map(|s| (s.project, s.row.sum)).collect();
    out.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    out
}

#[test]
fn a_failed_commit_never_writes_a_row_under_another_projects_series() {
    let dir = root("minutes-failed-commit");
    let mut state = start(&dir, NOW);
    add(
        &mut state,
        vec![of(2, NOW + 10, 100.0), of(2, NOW + 70, 100.0)],
        NOW + 80,
    );
    state.days.segment(day(NOW)).expect("open");
    state.days.get_mut(day(NOW)).expect("open").fail.commit = true;
    let failed = state.tick(&Refusals::default(), (NOW + 120) * NS);
    assert!(failed.is_err(), "the commit of minute NOW fails");

    add(&mut state, vec![of(3, NOW + 70, 1_000.0)], NOW + 130);
    tick(&mut state, NOW + 180);
    let got = rows(&state, Doc::Minute, NOW, NOW + 120);
    assert_eq!(
        by_project(&got),
        [(2, Some(100.0)), (3, Some(1_000.0))],
        "minute NOW went with the failed commit, each project keeps its own"
    );
    assert_ne!(got[0].series, got[1].series);
}

#[test]
fn a_failed_write_keeps_every_minute_for_the_next_tick() {
    let dir = root("minutes-failed-add");
    let mut state = start(&dir, NOW);
    add(
        &mut state,
        vec![
            of(1, NOW + 10, 1.0),
            of(2, NOW + 20, 2.0),
            of(3, NOW + 70, 3.0),
        ],
        NOW + 80,
    );
    state.days.segment(day(NOW)).expect("open");
    state.days.get_mut(day(NOW)).expect("open").fail.adds = true;
    let refusals = Refusals::default();
    refusals.count(5, (NOW + 10) * NS);
    assert!(state.tick(&refusals, (NOW + 180) * NS).is_err());
    let marks = |state: &mut State| {
        let segment = state.days.segment(day(NOW)).expect("open");
        store::marks(segment).expect("marks")
    };
    assert_eq!(marks(&mut state), [], "no mark for a minute without rows");
    assert_eq!(refusals.keys(), 0, "kept as lost for the next tick");

    state.tick(&refusals, (NOW + 190) * NS).expect("tick");
    let got = rows(&state, Doc::Minute, NOW, NOW + 120);
    assert_eq!(
        by_project(&got),
        [(1, Some(1.0)), (2, Some(2.0)), (3, Some(3.0))]
    );
    assert_eq!((state.bytes(), state.held.len()), (0, 0), "all given back");
    // NOW + 60 ran into the 100 s between the batch and the tick: a gap.
    let marked = [(0, NOW, None), (5, NOW, Some(1))];
    assert_eq!(marks(&mut state), marked, "marked once the rows are in");
}

/// The hour rows of `NOW`'s hour, folded, and the fold of its minute rows.
fn hour_and_minutes(state: &State) -> (Folded, Folded) {
    let hour = rows(state, Doc::Hour, NOW, NOW + 1);
    let minutes = rows(state, Doc::Minute, NOW, NOW + HOUR);
    (folded(&hour), folded(&minutes))
}

#[test]
fn a_kill_after_an_hour_was_built_early_still_folds_its_late_rows() {
    let dir = root("minutes-built-hot");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    tick(&mut state, NOW + 120);
    state.end(day(NOW), (NOW + 130) * NS).expect("end");
    let ended = store::segments(&dir, day(NOW)).expect("segments");
    assert_eq!(ended, [(1, true)]);
    // Killed before `1.ended` reached the disk.
    std::fs::remove_file(store::ended_file(&dir, day(NOW), 1)).expect("remove");
    drop(state);

    let mut state = start(&dir, NOW + 200);
    assert!(state.segment(day(NOW)).expect("open").marked.contains(&NOW));
    add(&mut state, vec![count("sent", NOW + 190, 2.0)], NOW + 200);
    tick(&mut state, NOW + 300);
    let (hour, minutes) = hour_and_minutes(&state);
    assert_eq!(
        minutes.values().map(|r| r.sum).collect::<Vec<_>>(),
        [Some(3.0)]
    );
    assert_eq!(hour, minutes);
}

#[test]
fn a_clock_that_steps_back_past_a_built_hour_still_folds_its_late_rows() {
    let dir = root("minutes-built-back");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    tick(&mut state, NOW + HOUR + hours::BUILD_AFTER);
    assert!(state.segment(day(NOW)).expect("open").marked.contains(&NOW));

    add(&mut state, vec![count("sent", NOW + 190, 2.0)], NOW + 200);
    tick(&mut state, NOW + 300);
    let (hour, minutes) = hour_and_minutes(&state);
    assert_eq!(
        minutes.values().map(|r| r.sum).collect::<Vec<_>>(),
        [Some(3.0)]
    );
    assert_eq!(hour, minutes);
}

#[test]
fn a_batch_over_the_four_days_of_the_window_never_closes_one() {
    // 23:30 UTC: the window reaches back into the day before yesterday
    // and a point an hour ahead into tomorrow.
    let now = NOW + 15 * HOUR + 30 * 60;
    let ats = [
        now - 47 * HOUR - 50 * 60,
        now - 24 * HOUR,
        now,
        now + 40 * 60,
    ];
    let days: Vec<Date> = ats.iter().map(|at| day(*at)).collect();
    assert_eq!(days.iter().collect::<BTreeSet<_>>().len(), 4);
    let dir = root("minutes-four-days");
    let limits = Limits {
        accumulators: 1,
        maps: MAPS,
    };
    let mut state = start_with(&dir, limits, now);
    let points = (0..200).map(|i| count("sent", ats[i % 4], 1.0)).collect();
    add(&mut state, points, now);
    assert_eq!((state.days.opens, state.days.closes), (4, 0));
    for d in days {
        assert!(state.days.is_open(d));
    }
}

#[test]
fn a_batch_past_the_memory_bound_holds_at_most_one_point_more() {
    let names: Vec<String> = (0..500).map(|i| format!("s{i:04}")).collect();
    let batch = |from: usize, to: usize| -> Vec<Point> {
        names[from..to]
            .iter()
            .map(|n| count(n, NOW + 10, 1.0))
            .collect()
    };
    let mut one = start(&root("minutes-one-point"), NOW);
    add(&mut one, batch(0, 1), NOW + 20);
    let weight = one.bytes();

    let limits = Limits {
        accumulators: 20 * weight,
        maps: MAPS,
    };
    let mut state = start_with(&root("minutes-bound-batch"), limits, NOW);
    add(&mut state, batch(0, 500), NOW + 20);
    assert!(state.peak <= limits.accumulators + weight, "{}", state.peak);
    assert!(state.bytes() <= limits.accumulators);
    tick(&mut state, NOW + 120);
    let got = rows(&state, Doc::Minute, NOW, NOW + 60);
    assert_eq!(got.len(), 500, "every point written once");
    assert_eq!((state.bytes(), state.held.len()), (0, 0));
}

#[test]
fn late_points_at_the_memory_bound_commit_once_a_batch() {
    let now = NOW + 30 * HOUR;
    let limits = Limits {
        accumulators: 1,
        maps: MAPS,
    };
    let mut state = start_with(&root("minutes-late-bound"), limits, now);
    let points = (0..50).map(|i| count(&format!("s{i}"), NOW + 10, 1.0));
    add(&mut state, points.collect(), now);
    let segment = state.segment(day(NOW)).expect("open");
    assert_eq!(segment.commits, 1, "one commit, not one a point");
    let (hour, minutes) = hour_and_minutes(&state);
    assert_eq!((minutes.len(), hour), (50, minutes));
}

#[test]
fn an_hour_built_while_rows_are_staged_folds_them() {
    let mut state = start(&root("minutes-staged-build"), NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    state.write(&[NOW], NOW + 30).expect("write");
    let segment = state.days.get_mut(day(NOW)).expect("open");
    assert!(segment.staged(NOW));
    hours::build(segment, NOW).expect("build");
    state.days.commit().1.expect("commit");
    let (hour, minutes) = hour_and_minutes(&state);
    assert_eq!((minutes.len(), hour), (1, minutes));
}

#[test]
fn a_day_that_fails_to_open_at_midnight_leaves_the_hour_before_whole() {
    // 23:58 UTC: tomorrow fails to open from here on.
    let t = NOW + 15 * HOUR + 58 * 60;
    let (today, tomorrow) = (day(t), day(t + 120));
    let mut state = start(&root("minutes-midnight"), t);
    state.days.unopenable = Some(tomorrow);
    add(&mut state, vec![count("sent", t + 70, 1.0)], t + 80);
    add(&mut state, vec![count("sent", t + 130, 2.0)], t + 140);
    let failed = state.tick(&Refusals::default(), (t + 240) * NS);
    assert!(failed.is_err(), "tomorrow failed");
    for at in [t + 300, t + 420] {
        assert!(state.tick(&Refusals::default(), at * NS).is_err());
    }
    let segment = state.segment(today).expect("open");
    let last = hour_of(t);
    assert!(segment.marked.contains(&last));
    let hour = store::rows(segment, Doc::Hour, last, last + 1).expect("rows");
    let minutes = store::rows(segment, Doc::Minute, last, last + HOUR).expect("rows");
    assert_eq!((minutes.len(), folded(&hour)), (1, folded(&minutes)));

    state.days.unopenable = None;
    tick(&mut state, t + 430);
    let got = store::rows(
        state.segment(tomorrow).expect("open"),
        Doc::Minute,
        0,
        i64::MAX,
    );
    assert_eq!(sums(&got.expect("rows")), [(t + 120, 1, Some(2.0))]);
}

/// Two days of points, `NOW`'s and the day before's, the day before's
/// failing to open.
fn two_days(dir: &Path) -> State {
    let mut state = start(dir, NOW);
    let yesterday = NOW - 24 * HOUR;
    state.days.unopenable = Some(day(yesterday));
    let points = vec![
        count("sent", yesterday + 10, 1.0),
        count("sent", NOW + 10, 2.0),
    ];
    add(&mut state, points, NOW + 20);
    state
}

#[test]
fn a_day_that_fails_stops_no_other_days_rows_marks_or_commit() {
    let mut state = two_days(&root("minutes-one-day-fails"));
    assert!(state.tick(&Refusals::default(), (NOW + 60) * NS).is_err());
    assert!(state.tick(&Refusals::default(), (NOW + 120) * NS).is_err());
    let got = rows(&state, Doc::Minute, NOW, NOW + 60);
    assert_eq!(sums(&got), [(NOW, 1, Some(2.0))]);
    let marks = store::marks(state.segment(day(NOW)).expect("open")).expect("marks");
    assert_eq!(marks, [(0, NOW, None)]);
    assert!(state.minutes.contains_key(&(NOW - 24 * HOUR)), "kept");
}

#[test]
fn a_stop_commits_the_days_that_did_not_fail() {
    let dir = root("minutes-stop-one-fails");
    let state = two_days(&dir);
    assert!(state.stop(&Refusals::default(), (NOW + 30) * NS).is_err());
    let state = start(&dir, NOW + 40);
    let got = rows(&state, Doc::Minute, NOW, NOW + 60);
    assert_eq!(sums(&got), [(NOW, 1, Some(2.0))]);
}

#[test]
fn a_minute_that_cannot_be_written_at_the_bound_is_dropped_as_refused() {
    let limits = Limits {
        accumulators: 1,
        maps: MAPS,
    };
    let mut state = start_with(&root("minutes-lost"), limits, NOW);
    state.days.unopenable = Some(day(NOW));
    let batch = Batch {
        points: vec![
            of(1, NOW + 10, 1.0),
            of(2, NOW + 10, 1.0),
            of(3, NOW + 10, 1.0),
        ],
        noisy: Vec::new(),
    };
    assert!(state.add(&batch, (NOW + 20) * NS).is_err());
    assert!(state.minutes.is_empty(), "no point is held past the bound");
    assert_eq!((state.bytes(), state.held.len()), (0, 0), "all given back");
    state.days.unopenable = None;
    let refusals = Refusals::default();
    state.tick(&refusals, (NOW + 60) * NS).expect("tick");
    state.tick(&refusals, (NOW + 120) * NS).expect("tick");
    let marks = store::marks(state.segment(day(NOW)).expect("open")).expect("marks");
    let refused = [(1, NOW, Some(1)), (2, NOW, Some(1)), (3, NOW, Some(1))];
    assert_eq!(marks, [&[(0, NOW, None)][..], &refused].concat());
}

#[test]
fn batches_that_find_no_minute_to_write_never_grow_the_accumulators() {
    let limits = Limits {
        accumulators: 1,
        maps: MAPS,
    };
    let mut state = start_with(&root("minutes-lost-small"), limits, NOW);
    state.days.unopenable = Some(day(NOW));
    let one = |project: i64| Batch {
        points: vec![of(project, NOW + 10, 1.0)],
        noisy: Vec::new(),
    };
    for project in 1..6 {
        // The day is tried once a tick, then its minutes are dropped.
        let added = state.add(&one(project), (NOW + 20) * NS);
        assert_eq!(added.is_err(), project == 1, "tried once");
        assert!(state.bytes() <= 1, "no point is held past the bound");
    }
    assert!(state.minutes.is_empty());
    state.days.unopenable = None;
    let refusals = Refusals::default();
    state.tick(&refusals, (NOW + 60) * NS).expect("tick");
    state.tick(&refusals, (NOW + 120) * NS).expect("tick");
    let marks = store::marks(state.segment(day(NOW)).expect("open")).expect("marks");
    let refused = (1..6).map(|p| (p, NOW, Some(1)));
    let expected: Vec<_> = std::iter::once((0, NOW, None)).chain(refused).collect();
    assert_eq!(marks, expected, "each dropped minute is a refusal");
}

#[test]
fn a_row_that_cannot_be_encoded_is_dropped_not_retried() {
    let mut state = start(&root("minutes-bad-row"), NOW);
    let took = point("took", Kind::Histogram, NOW + 10, Value::Measure(3.0));
    add(
        &mut state,
        vec![took, count("sent", NOW + 10, 1.0)],
        NOW + 20,
    );
    for row in state.minutes.get_mut(&NOW).expect("open").rows.values_mut() {
        row.buckets = row.buckets.iter().map(|(i, _)| (*i, 0)).collect();
    }
    tick(&mut state, NOW + 120);
    assert_eq!(state.dropped, 1);
    let got = rows(&state, Doc::Minute, NOW, NOW + 60);
    assert_eq!(sums(&got), [(NOW, 2, Some(1.0))]);
    assert_eq!((state.bytes(), state.held.len()), (0, 0), "all given back");
}

#[test]
fn a_failed_segment_ends_at_once() {
    let mut state = start(&root("minutes-end-failed"), NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    tick(&mut state, NOW + 120);
    state.days.get_mut(day(NOW)).expect("open").failed = true;
    state.days.end(day(NOW)).expect("end");
}

#[test]
fn ending_a_day_closed_for_room_ends_its_hot_segment() {
    let dir = root("minutes-end-closed");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    tick(&mut state, NOW + 120);
    state.days.close(day(NOW)).expect("close");
    state.end(day(NOW), (NOW + 130) * NS).expect("end");
    let ended = store::segments(&dir, day(NOW)).expect("segments");
    assert_eq!(ended, [(1, true)]);
}

#[test]
fn the_minutes_of_a_day_that_keeps_failing_leave_with_the_window() {
    let mut state = two_days(&root("minutes-failing-expire"));
    let yesterday = NOW - 24 * HOUR;
    assert!(state.tick(&Refusals::default(), (NOW + 120) * NS).is_err());
    assert!(state.minutes.contains_key(&yesterday), "kept in the window");
    let past = yesterday + MINUTE + BEHIND;
    assert!(state.tick(&Refusals::default(), past * NS).is_err());
    assert!(state.minutes.is_empty(), "gone with the window");
    assert_eq!((state.bytes(), state.held.len()), (0, 0), "all given back");
}

#[test]
fn a_day_that_keeps_failing_at_the_memory_bound_starves_no_other_day() {
    let limits = Limits {
        accumulators: 1,
        maps: MAPS,
    };
    let mut state = start_with(&root("minutes-failing-bound"), limits, NOW);
    let yesterday = NOW - 24 * HOUR;
    state.days.unopenable = Some(day(yesterday));
    let batch = |points| Batch {
        points,
        noisy: Vec::new(),
    };
    let old = batch(vec![of(7, yesterday + 10, 1.0)]);
    assert!(state.add(&old, (NOW + 20) * NS).is_err());
    for project in 1..4 {
        let new = batch(vec![of(project, NOW + 10, 1.0)]);
        state
            .add(&new, (NOW + 30) * NS)
            .expect("today takes its points");
    }
    let refusals = Refusals::default();
    assert!(state.tick(&refusals, (NOW + 120) * NS).is_err());
    let got = rows(&state, Doc::Minute, NOW, NOW + 60);
    let each = [(1, Some(1.0)), (2, Some(1.0)), (3, Some(1.0))];
    assert_eq!(by_project(&got), each);

    state.days.unopenable = None;
    state.tick(&refusals, (NOW + 130) * NS).expect("tick");
    let segment = state.segment(day(yesterday)).expect("open");
    let marks = store::marks(segment).expect("marks");
    assert_eq!(
        marks,
        [(7, yesterday, Some(1))],
        "its dropped minute refused"
    );
}

#[test]
fn a_day_whose_close_fails_as_it_makes_room_joins_the_failed() {
    let mut state = start(&root("minutes-room-fails"), NOW);
    let at: Vec<i64> = (0..5).map(|i| NOW + (i - 2) * 24 * HOUR).collect();
    for a in &at[..4] {
        state.days.segment(day(*a)).expect("open");
    }
    let old = state.days.get_mut(day(at[0])).expect("open");
    old.add_mark(0, at[0], None).expect("mark");
    old.fail.commit = true;
    let (mut failed, mut first) = (BTreeSet::new(), None);
    let made = state.mark((0, at[4]), None, NOW, &mut failed, &mut first);
    made.expect("the new day is marked");
    assert!(first.is_some(), "the close failed");
    assert!(failed.contains(&day(at[0])), "skipped by the steps after");
    assert!(state.days.days().len() <= days::MAX_OPEN_DAYS);
}

#[test]
fn a_roll_closes_a_failed_day_and_fails_a_day_it_cannot_end() {
    let dir = root("minutes-roll-failed");
    let limits = Limits {
        accumulators: ACCUMULATORS,
        maps: 1,
    };
    let mut state = start_with(&dir, limits, NOW);
    let yesterday = NOW - 24 * HOUR;
    let points = vec![
        count("sent", yesterday + 10, 1.0),
        count("sent", NOW + 10, 2.0),
    ];
    add(&mut state, points, NOW + 20);
    state.write(&[yesterday], NOW + 30).expect("write");

    let (mut failed, mut first) = (BTreeSet::from([day(yesterday)]), None);
    state.write_each(&[NOW], NOW + 30, &mut failed, &mut first);
    let segments = store::segments(&dir, day(yesterday)).expect("segments");
    assert_eq!(segments, [(1, false)], "a failed day is closed, not ended");

    state.days.get_mut(day(NOW)).expect("open").fail.commit = true;
    add(
        &mut state,
        vec![count("sent", yesterday + 70, 3.0)],
        NOW + 40,
    );
    let mut failed = BTreeSet::new();
    state.write_each(&[yesterday + 60], NOW + 40, &mut failed, &mut first);
    assert!(
        failed.contains(&day(NOW)),
        "a day that fails to end is failed"
    );
}
