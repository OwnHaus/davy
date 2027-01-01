//! Hot segments: ended by the cold turn or by the maps' bound, a new one
//! with its own ids from 1, and the one of today opened again at a start.

use super::*;
use crate::metrics::store::Segment;

fn all_series(rows: &[Stored]) -> Vec<u64> {
    rows.iter().map(|s| s.series).collect()
}

#[test]
fn a_point_47_hours_old_after_the_cold_turn_goes_into_a_new_segment() {
    let dir = root("segments-cold");
    let old = NOW - 47 * HOUR;
    let mut state = start(&dir, NOW);
    add(
        &mut state,
        vec![count("a", old + 10, 1.0), count("b", old + 20, 2.0)],
        NOW,
    );
    tick(&mut state, NOW);
    assert_eq!(
        all_series(&rows(&state, Doc::Minute, old, old + 60)),
        [1, 2]
    );
    state.end(day(old), NOW * NS).expect("end");
    assert_eq!(store::segments(&dir, day(old)).unwrap(), [(1, true)]);

    add(&mut state, vec![count("b", old + 70, 3.0)], NOW + 1);
    tick(&mut state, NOW + 1);
    assert_eq!(
        store::segments(&dir, day(old)).unwrap(),
        [(1, true), (2, false)]
    );
    let segment = state.segment(day(old)).expect("the new segment");
    assert_eq!(segment.number, 2);
    let got = store::rows(segment, Doc::Minute, old, old + HOUR).unwrap();
    assert_eq!(sums(&got), [(old + 60, 1, Some(3.0))], "b is series 1 here");
}

#[test]
fn a_point_30_hours_late_in_a_fresh_segment_gets_its_hour_at_once() {
    let dir = root("segments-late");
    let late = NOW - 30 * HOUR;
    let hour = hour_of(late);
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("a", late + 10, 4.0)], NOW);
    assert_eq!(rows(&state, Doc::Minute, hour, hour + HOUR), []);
    assert_eq!(rows(&state, Doc::Hour, hour, hour + 1), []);
    tick(&mut state, NOW);

    let minutes = rows(&state, Doc::Minute, hour, hour + HOUR);
    assert_eq!(sums(&minutes), [(late, 1, Some(4.0))]);
    let hours = rows(&state, Doc::Hour, hour, hour + 1);
    assert_eq!(sums(&hours), [(hour, 1, Some(4.0))]);
    drop(state);
    let segment = Segment::open(&dir, day(late), 1, &HashKey::new(KEY)).unwrap();
    assert!(
        segment.marked.contains(&hour),
        "its marker is committed with them"
    );
    assert!(segment.unbuilt.is_empty());
}

#[test]
fn a_restart_opens_today_again_and_keeps_its_ids() {
    let dir = root("segments-restart");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("a", NOW + 10, 1.0)], NOW + 20);
    tick(&mut state, NOW + 120);
    state
        .stop(&Refusals::default(), (NOW + 130) * NS)
        .expect("stop");

    let mut state = start(&dir, NOW + 200);
    assert!(state.segment(day(NOW)).is_some(), "today is open");
    add(
        &mut state,
        vec![count("b", NOW + 210, 2.0), count("a", NOW + 220, 3.0)],
        NOW + 230,
    );
    tick(&mut state, NOW + 300);
    assert_eq!(store::segments(&dir, day(NOW)).unwrap(), [(1, false)]);
    let got = rows(&state, Doc::Minute, NOW, NOW + HOUR);
    assert_eq!(
        sums(&got),
        [
            (NOW, 1, Some(1.0)),
            (NOW + 180, 1, Some(3.0)),
            (NOW + 180, 2, Some(2.0))
        ]
    );
}

#[test]
fn the_hour_rows_of_each_segment_fold_its_minute_rows() {
    let dir = root("segments-fold");
    let bound = Limits {
        accumulators: ACCUMULATORS,
        maps: 1,
    };
    let mut state = start_with(&dir, bound, NOW);
    let mut r = Random(0x2545_f491_4f6c_dd1d);
    for step in 0..12 {
        let minute = NOW + step * 10 * MINUTE;
        add(
            &mut state,
            vec![random_point(&mut r, minute)],
            NOW + 3 * HOUR,
        );
    }
    state
        .stop(&Refusals::default(), (NOW + 3 * HOUR) * NS)
        .expect("stop");

    let found = store::segments(&dir, day(NOW)).unwrap();
    assert!(found.len() >= 6, "the maps' bound ends segments: {found:?}");
    for (number, _) in found {
        let segment = Segment::open(&dir, day(NOW), number, &HashKey::new(KEY)).unwrap();
        for hour in [NOW - HOUR, NOW, NOW + HOUR] {
            let minutes = store::rows(&segment, Doc::Minute, hour, hour + HOUR).unwrap();
            let hours = store::rows(&segment, Doc::Hour, hour, hour + 1).unwrap();
            assert_eq!(
                folded(&hours),
                folded(&minutes),
                "segment {number}, hour {hour}"
            );
            let first = minutes.iter().map(|s| s.series).min();
            assert!(first.is_none_or(|id| id == 1), "ids from 1");
        }
    }
}

#[test]
fn a_start_ends_the_hot_segments_of_days_before_the_window() {
    let dir = root("minutes-old-hot");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    tick(&mut state, NOW + 120);
    // Killed: the segment stays hot, its hour unbuilt.
    drop(state);
    assert_eq!(store::segments(&dir, day(NOW)).expect("list"), [(1, false)]);

    let state = start(&dir, NOW + 4 * 24 * HOUR);
    assert!(state.segment(day(NOW)).is_none(), "not left open");
    assert_eq!(store::segments(&dir, day(NOW)).expect("list"), [(1, true)]);
    let ended = Segment::open(&dir, day(NOW), 1, &HashKey::new(KEY)).expect("open");
    let hour = store::rows(&ended, Doc::Hour, NOW, NOW + 1).expect("rows");
    assert_eq!(sums(&hour), [(NOW, 1, Some(1.0))], "its hour built");
}

#[test]
fn a_broken_segment_before_the_window_is_skipped_one_in_it_stops_the_start() {
    let dir = root("minutes-old-broken");
    let old = store::segment_dir(&dir, day(NOW - 5 * 24 * HOUR), 1);
    std::fs::create_dir_all(&old).expect("dir");
    std::fs::write(old.join("meta.json"), "not an index").expect("write");
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", NOW + 10, 1.0)], NOW + 20);
    tick(&mut state, NOW + 120);
    assert_eq!(rows(&state, Doc::Minute, NOW, NOW + 60).len(), 1);
    drop(state);

    let today = store::segment_dir(&dir, day(NOW), 1);
    std::fs::write(today.join("meta.json"), "not an index").expect("write");
    let started = State::start(&dir, HashKey::new(KEY), Limits::default(), (NOW + 130) * NS);
    assert!(started.is_err(), "a day of the window is not skipped");
}

#[test]
fn a_day_that_leaves_the_window_is_ended() {
    let dir = root("minutes-leaves-window");
    let late = NOW - 47 * HOUR;
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", late + 10, 1.0)], NOW);
    tick(&mut state, NOW + 120);
    assert_eq!(
        store::segments(&dir, day(late)).expect("list"),
        [(1, false)]
    );

    // Midnight after: the day's last minute is 48 hours old.
    let midnight = NOW + 16 * HOUR;
    tick(&mut state, midnight);
    assert!(state.segment(day(late)).is_none());
    assert_eq!(store::segments(&dir, day(late)).expect("list"), [(1, true)]);
    let ended = Segment::open(&dir, day(late), 1, &HashKey::new(KEY)).expect("open");
    let hour = store::rows(&ended, Doc::Hour, hour_of(late), hour_of(late) + 1);
    assert_eq!(sums(&hour.expect("rows")), [(hour_of(late), 1, Some(1.0))]);
}

#[test]
fn a_day_that_leaves_the_window_closed_or_failing_is_ended_at_the_next_tick() {
    let dir = root("minutes-leaves-window-closed");
    let late = NOW - 47 * HOUR;
    let mut state = start(&dir, NOW);
    add(&mut state, vec![count("sent", late + 10, 1.0)], NOW);
    tick(&mut state, NOW + 120);
    state.days.close(day(late)).expect("close");

    let midnight = NOW + 16 * HOUR;
    state.days.unopenable = Some(day(late));
    assert!(state.tick(&Refusals::default(), midnight * NS).is_err());
    assert_eq!(
        store::segments(&dir, day(late)).expect("list"),
        [(1, false)]
    );
    state.days.unopenable = None;
    tick(&mut state, midnight + 10);
    assert_eq!(store::segments(&dir, day(late)).expect("list"), [(1, true)]);
    tick(&mut state, midnight + 20);
}

/// Ticks every 10 seconds after `from` through `to`.
fn every_ten(state: &mut State, from: i64, to: i64) {
    for at in (from + 10..=to).step_by(10) {
        tick(state, at);
    }
}

#[test]
fn a_restart_after_its_day_ended_marks_no_minute_twice() {
    let dir = root("segments-end-restart");
    let mut state = start(&dir, NOW);
    every_ten(&mut state, NOW, NOW + 300);
    state.end(day(NOW), (NOW + 300) * NS).expect("end");
    drop(state);

    // Started again five minutes back, then on.
    let mut state = start(&dir, NOW);
    every_ten(&mut state, NOW, NOW + 420);
    let marks = store::marks(state.segment(day(NOW)).expect("open")).expect("marks");
    assert_eq!(marks, [(0, NOW + 240, None), (0, NOW + 300, None)]);
}

#[test]
fn a_day_ended_from_disk_never_opens_a_fifth_segment() {
    let mut state = start(&root("segments-end-fifth"), NOW);
    let at: Vec<i64> = (0..5).map(|i| NOW + (i - 2) * 24 * HOUR).collect();
    let (mut failed, mut first) = (BTreeSet::new(), None);
    for a in &at {
        state
            .mark((0, *a), None, NOW, &mut failed, &mut first)
            .expect("mark");
    }
    assert!(!state.days.is_open(day(at[0])), "closed to make room");
    state.days.end(day(at[0])).expect("end");
    assert_eq!(
        state.days.live.most(),
        days::MAX_OPEN_DAYS,
        "segments alive"
    );
}
