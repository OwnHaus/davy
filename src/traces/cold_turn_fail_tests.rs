//! A span day turning cold that fails at each step: what it leaves, what
//! reads see, and how the next tick or start finishes it, as
//! `src/logs/cold_turn_fail_tests.rs` checks for logs.

use super::{
    super::super::{Retention, State, lock_dir},
    Step,
    tests::{nth, read, ten_days_back},
};
use crate::{logs::store::cold::layout, retention::TraceLock, time::now_ns};
use jiff::civil::Date;
use std::{
    collections::HashMap,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    time::{Duration, Instant},
};

const HALFWAY: Duration = Duration::from_secs(60);

/// A retention on `root` whose lock another process, `cli`, holds: taking
/// it fails at once.
fn locked(root: &Path) -> (Retention, std::fs::File) {
    let cli = std::fs::File::open(lock_dir(root)).unwrap();
    cli.lock().unwrap();
    let lock = TraceLock::default()
        .with_dir(&lock_dir(root))
        .waiting(Duration::ZERO);
    let r = Retention::new(30, || Ok(HashMap::new()), lock).with_hot_days(Some(3));
    (r, cli)
}

fn hot(root: &Path, day: Date) -> std::path::PathBuf {
    root.join(day.to_string())
}

/// How many spans of the test day reads find.
fn count(root: &Path, day: Date) -> usize {
    read(root, day).iter().map(Vec::len).sum()
}

/// Makes step 4 fail: the trash cannot be made while a file holds its
/// name.
fn block_trash(root: &Path) {
    std::fs::write(root.join(".trash"), b"").unwrap();
}

#[test]
fn a_failure_after_the_rename_keeps_the_seal_and_the_next_tick_finishes() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-unfinished");
    let before = read(&root, day);
    block_trash(&root);
    let turned = state.turn_cold(day, &mut r).unwrap_err();
    assert!(
        format!("{turned:#}").contains("segment 1 is in place"),
        "{turned:#}"
    );
    assert!(
        !state.cold.failed.contains(&day),
        "the next tick tries again"
    );
    assert!(hot(&root, day).exists());
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), Some(1));
    assert_eq!(layout::segments(&root, day).unwrap(), [1]);
    assert_eq!(read(&root, day), before, "the segment alone is read");

    std::fs::remove_file(root.join(".trash")).unwrap();
    state.cold.recovered = true;
    // The try a minute later.
    state.cold.next_scan = Instant::now();
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert!(state.cold.job.is_none(), "step 4 needs no conversion");
    assert!(!hot(&root, day).exists());
    assert_eq!(layout::segments(&root, day).unwrap(), [1]);
    assert_eq!(read(&root, day), before);
    state.close_all().unwrap();
}

#[test]
fn a_start_after_a_failure_past_the_rename_finishes_the_day() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-unfinished-start");
    let before = read(&root, day);
    block_trash(&root);
    state.turn_cold(day, &mut r).unwrap_err();
    drop(state);

    // Still failing: the day is read from its segment, and each tick
    // tries step 4 again.
    let mut state = State::new(root.clone());
    state.recover_cold(&r.lock).unwrap();
    assert!(!state.cold.failed.contains(&day));
    assert!(state.cold.unfinished.contains(&day));
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), Some(1));
    assert_eq!(read(&root, day), before);
    drop(state);

    std::fs::remove_file(root.join(".trash")).unwrap();
    let mut state = State::new(root.clone());
    state.recover_cold(&r.lock).unwrap();
    assert!(!hot(&root, day).exists());
    assert_eq!(layout::segments(&root, day).unwrap(), [1]);
    assert_eq!(read(&root, day), before);
}

#[test]
fn a_failed_recovery_is_tried_on_each_tick_and_no_day_turns_cold_before() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-recover-locked");
    state.cold.crash = Some(Step::Renamed);
    state.turn_cold(day, &mut r).unwrap();
    drop(state);
    let before = read(&root, day);

    let (mut r, cli) = locked(&root);
    let mut state = State::new(root.clone());
    assert!(state.recover_cold(&r.lock).is_err());
    let ticked = state.cold_tick(&mut r, now_ns()).unwrap_err();
    assert!(format!("{ticked:#}").contains("before any day turns cold"));
    assert!(state.cold.job.is_none());
    assert!(!state.cold.recovered);
    assert_eq!(read(&root, day), before);

    // A span for the day while recovery fails: the seal names a segment
    // that exists, so the hot day goes first and the span starts a new one.
    state.add(vec![nth(day, 30)]).unwrap();
    state.commit().unwrap();
    assert_eq!(count(&root, day), 31);
    assert_eq!(layout::segments(&root, day).unwrap(), [1]);
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), None);

    drop(cli);
    state.close_all().unwrap();
    state.cold.next_scan = Instant::now();
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert!(state.cold.recovered);
    assert!(state.cold.busy(day));
    state.end_job(&mut r).unwrap();
    assert!(!hot(&root, day).exists());
    assert_eq!(layout::segments(&root, day).unwrap(), [1, 2]);
    assert_eq!(count(&root, day), 31);
}

#[test]
fn a_day_that_fails_recovery_does_not_hold_back_the_others() {
    let (root, mut state, mut r, bad) = ten_days_back("span-cold-recover-one-bad");
    let good = bad.yesterday().unwrap();
    state.add(vec![nth(good, 1)]).unwrap();
    state.commit().unwrap();
    state.cold.crash = Some(Step::Renamed);
    state.turn_cold(bad, &mut r).unwrap();
    state.turn_cold(good, &mut r).unwrap();
    drop(state);
    let seal = hot(&root, bad).join("cold-seal");
    std::fs::set_permissions(&seal, std::fs::Permissions::from_mode(0o000)).unwrap();

    let mut state = State::new(root.clone());
    state.recover_cold(&r.lock).unwrap();
    assert!(state.cold.recovered);
    assert!(state.cold.failed.contains(&bad), "its seal cannot be read");
    assert!(hot(&root, bad).exists());
    assert!(!state.cold.failed.contains(&good));
    assert!(!hot(&root, good).exists());
    assert_eq!(layout::segments(&root, good).unwrap(), [1]);
    std::fs::set_permissions(&seal, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn a_span_for_a_day_with_a_stale_seal_and_no_job_takes_the_seal_off() {
    let (root, mut state, _, day) = ten_days_back("span-cold-stale-seal");
    state.close_all().unwrap();
    layout::write_seal(&hot(&root, day), 7).unwrap();
    assert_eq!(count(&root, day), 30, "a seal for no segment reads hot");
    state.add(vec![nth(day, 30)]).unwrap();
    state.commit().unwrap();
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), None);
    assert_eq!(count(&root, day), 31);
    state.close_all().unwrap();
}

#[test]
fn a_span_while_the_day_turns_cold_keeps_it_hot_and_whole() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-late-paused");
    let (there, go) = state.cold.pause_next();
    state.start_job(day).unwrap();
    there.recv_timeout(HALFWAY).unwrap();
    assert_eq!(layout::temps(&root, day).unwrap(), [1]);
    state.add(vec![nth(day, 30)]).unwrap();
    state.commit().unwrap();
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), None);
    go.send(()).unwrap();
    state.end_job(&mut r).unwrap();
    assert!(!state.cold.failed.contains(&day), "it may turn cold later");
    assert!(hot(&root, day).exists());
    assert_eq!(layout::segments(&root, day).unwrap(), Vec::<u32>::new());
    assert_eq!(layout::temps(&root, day).unwrap(), Vec::<u32>::new());
    assert_eq!(count(&root, day), 31);
    state.close_all().unwrap();
}

#[test]
fn a_conversion_that_fails_leaves_the_day_hot_until_the_next_start() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-convert-fails");
    let before = read(&root, day);
    let (there, go) = state.cold.pause_next();
    state.start_job(day).unwrap();
    there.recv_timeout(HALFWAY).unwrap();
    std::fs::remove_dir_all(layout::temp_dir(&root, day, 1)).unwrap();
    go.send(()).unwrap();
    let ended = state.end_job(&mut r).unwrap_err();
    assert!(format!("{ended:#}").contains("left hot"), "{ended:#}");
    assert!(state.cold.failed.contains(&day));
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), None);
    assert_eq!(layout::segments(&root, day).unwrap(), Vec::<u32>::new());
    assert_eq!(layout::temps(&root, day).unwrap(), Vec::<u32>::new());
    assert_eq!(read(&root, day), before);
    assert_eq!(state.next_cold(&r, now_ns()).unwrap(), None);
    state.close_all().unwrap();
}

#[test]
fn a_lock_held_at_the_rename_leaves_the_day_hot_for_a_later_try() {
    let (root, state, _, day) = ten_days_back("span-cold-locked-rename");
    drop(state);
    let before = read(&root, day);
    let (mut r, cli) = locked(&root);
    let mut state = State::new(root.clone());
    state.cold.recovered = true;
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert!(state.cold.busy(day));
    let ended = state.end_job(&mut r).unwrap_err();
    assert!(format!("{ended:#}").contains("retention lock"), "{ended:#}");
    assert!(
        !state.cold.failed.contains(&day),
        "a later try takes it again"
    );
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), None);
    assert_eq!(layout::temps(&root, day).unwrap(), Vec::<u32>::new());
    assert_eq!(layout::segments(&root, day).unwrap(), Vec::<u32>::new());
    assert_eq!(read(&root, day), before);
    // No new conversion on the next commit while the lock may be held.
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert!(state.cold.job.is_none());

    drop(cli);
    state.cold.next_scan = Instant::now();
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert!(state.cold.busy(day));
    state.end_job(&mut r).unwrap();
    assert!(!hot(&root, day).exists());
    assert_eq!(layout::segments(&root, day).unwrap(), [1]);
    assert_eq!(read(&root, day), before);
    state.close_all().unwrap();
}

#[test]
fn a_failure_of_step_4_that_stays_is_tried_each_minute_until_it_works() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-unfinished-stays");
    let before = read(&root, day);
    block_trash(&root);
    state.turn_cold(day, &mut r).unwrap_err();
    state.cold.recovered = true;
    for tick in 0..3 {
        state.cold.next_scan = Instant::now();
        let ticked = state.cold_tick(&mut r, now_ns()).unwrap_err();
        assert!(format!("{ticked:#}").contains("finishing"), "{ticked:#}");
        assert!(!state.cold.failed.contains(&day), "tick {tick}");
        assert!(state.cold.job.is_none(), "tick {tick}: no other day starts");
        // One warning a tick at most: the next commit waits.
        state.cold_tick(&mut r, now_ns()).unwrap();
        assert_eq!(layout::seal(&hot(&root, day)).unwrap(), Some(1));
        assert_eq!(read(&root, day), before, "tick {tick}");
    }

    std::fs::remove_file(root.join(".trash")).unwrap();
    state.cold.next_scan = Instant::now();
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert!(!hot(&root, day).exists());
    assert_eq!(layout::segments(&root, day).unwrap(), [1]);
    assert!(state.cold.job.is_none(), "step 4 needs no conversion");
    assert_eq!(read(&root, day), before);
    state.close_all().unwrap();
}

#[test]
fn a_late_span_for_a_day_whose_step_4_failed_is_taken_once_the_fault_is_gone() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-unfinished-late");
    block_trash(&root);
    state.turn_cold(day, &mut r).unwrap_err();
    state.cold.recovered = true;
    state.cold.next_scan = Instant::now();
    state.cold_tick(&mut r, now_ns()).unwrap_err();
    assert!(state.add(vec![nth(day, 30)]).is_err());
    assert_eq!(count(&root, day), 30);

    std::fs::remove_file(root.join(".trash")).unwrap();
    state.add(vec![nth(day, 30)]).unwrap();
    state.commit().unwrap();
    assert_eq!(count(&root, day), 31);
    state.cold.next_scan = Instant::now();
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), None);
    assert_eq!(layout::segments(&root, day).unwrap(), [1]);
    state.close_all().unwrap();
}
