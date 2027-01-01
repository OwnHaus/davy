//! Rows written and lost before their commit, and a failing day at the
//! memory bound.

use super::*;

/// A counter of `project`.
fn of(project: i64, at: i64, v: f64) -> Point {
    let mut p = count("sent", at, v);
    p.project_id = project;
    p
}

fn batch(points: Vec<Point>) -> Batch {
    Batch {
        points,
        noisy: Vec::new(),
    }
}

/// The marks of `NOW`'s day after ticks at `NOW + 60` and `NOW + 120`.
fn marks_after_ticks(state: &mut State) -> Vec<(i64, i64, Option<u64>)> {
    let refusals = Refusals::default();
    state.tick(&refusals, (NOW + 60) * NS).expect("tick");
    state.tick(&refusals, (NOW + 120) * NS).expect("tick");
    store::marks(state.segment(day(NOW)).expect("open")).expect("marks")
}

#[test]
fn rows_written_early_and_lost_with_their_commit_are_refused() {
    let limits = Limits {
        accumulators: 1,
        maps: MAPS,
    };
    let mut state = start_with(&root("minutes-lost-early"), limits, NOW);
    state.days.segment(day(NOW)).expect("open");
    state.days.get_mut(day(NOW)).expect("open").fail.commit = true;
    let early = state.add(&batch(vec![of(2, NOW + 10, 1.0)]), (NOW + 20) * NS);
    assert!(early.is_err(), "the commit of the early write fails");
    assert!(state.minutes.is_empty(), "written early, so forgotten");

    let marks = marks_after_ticks(&mut state);
    assert_eq!(sums(&rows(&state, Doc::Minute, NOW, NOW + 60)), []);
    assert_eq!(
        marks,
        [(0, NOW, None), (2, NOW, Some(1))],
        "the lost rows read as a refusal, never as zeros"
    );
}

#[test]
fn rows_of_a_failed_segment_closed_before_its_commit_are_refused() {
    let mut state = start(&root("minutes-lost-close"), NOW);
    add(
        &mut state,
        vec![of(2, NOW + 10, 1.0), of(3, NOW + 20, 1.0)],
        NOW + 20,
    );
    state.write(&[NOW], NOW + 30).expect("write");
    assert!(state.minutes.is_empty(), "forgotten once written");
    state.days.get_mut(day(NOW)).expect("open").failed = true;
    state.days.close(day(NOW)).expect("a failed day closes");

    let marks = marks_after_ticks(&mut state);
    assert_eq!(sums(&rows(&state, Doc::Minute, NOW, NOW + 60)), []);
    let refused = [(0, NOW, None), (2, NOW, Some(1)), (3, NOW, Some(1))];
    assert_eq!(marks, refused);
}

#[test]
fn a_failing_day_at_the_memory_bound_loses_its_minute_before_a_healthy_one() {
    let mut state = start(&root("minutes-failing-first"), NOW);
    let yesterday = NOW - 24 * HOUR;
    state.days.unopenable = Some(day(yesterday));
    add(&mut state, vec![of(7, yesterday + 10, 1.0)], NOW + 20);
    state.limits.accumulators = state.bytes();

    let today = batch(vec![of(1, NOW + 10, 1.0)]);
    assert!(
        state.add(&today, (NOW + 30) * NS).is_err(),
        "yesterday fails"
    );
    assert!(
        state.minutes.contains_key(&NOW),
        "today's minute still adds up"
    );
    assert!(
        !state.minutes.contains_key(&yesterday),
        "the failing day's dropped"
    );

    // Until the next tick no batch tries the failing day again.
    state.days.unopenable = None;
    state.limits.accumulators = state.bytes();
    add(&mut state, vec![of(8, yesterday + 70, 1.0)], NOW + 40);
    assert!(
        state.minutes.contains_key(&NOW),
        "today's minute still adds up"
    );
    assert!(!state.minutes.contains_key(&(yesterday + 60)), "dropped");
    assert!(!state.days.is_open(day(yesterday)), "not opened again");
}
