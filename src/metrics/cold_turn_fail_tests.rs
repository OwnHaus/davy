//! A metric day turning cold that fails past its commit: what is left,
//! and how the next scan finishes it without touching a committed
//! segment, as `src/traces/cold_turn_fail_tests.rs` checks for spans.

use super::{
    roots,
    tests::{AT, NOW_NS, answers, built, day, fill, is_cold, root, state},
};
use crate::{
    logs::store::cold::{
        Kind, layout,
        remote::{self, Remote},
    },
    metrics::{cold::minutes_root, retention::Retention, retention::lock_dir, stats::fixture},
    retention::MetricLock,
};
use std::{collections::HashMap, path::Path, sync::Arc};

fn retention(root: &Path) -> Retention {
    let lock = MetricLock::default().with_dir(&lock_dir(root));
    Retention::new(400, || Ok(HashMap::new()), lock).with_hot_days(Some(1))
}

/// Makes step 4 fail: the trash cannot be made while a file holds its
/// name.
fn block_trash(root: &Path) {
    std::fs::write(root.join(".trash"), b"").unwrap();
}

/// A root whose test day has the hot segments `numbers`, ended and built.
fn filled(name: &str, numbers: &[u32]) -> std::path::PathBuf {
    let root = root(name);
    for n in numbers {
        let mut seg = fixture::segment(&root, AT, *n);
        fill(&mut seg, u64::from(*n) + 3, &[1, 2]);
        fixture::done(seg);
    }
    built(&root);
    root
}

#[test]
fn a_hot_day_left_after_the_commit_is_finished_and_never_converted_again() {
    let root = filled("cold-fail-unfinished", &[1]);
    let before = answers(&root);
    let mut r = retention(&root);
    let mut st = state(&root);
    block_trash(&root);
    let turned = r.turn_cold(&mut st, &root, day(), NOW_NS);
    assert!(turned.is_err(), "the hot day is left: {turned:?}");
    assert!(r.cold.unfinished.contains(&day()));
    // What the uploader may have sent of the committed segment.
    let committed = layout::segment_dir(&root, day(), 1).join("sent");
    std::fs::write(&committed, b"").unwrap();

    // The next scan, the trash still blocked: no job converts the day
    // again over its committed segment.
    r.cold.next_scan = None;
    assert!(r.cold_tick(&mut st, &root, NOW_NS).is_err());
    assert!(r.cold.job.is_none(), "no job converts the day again");
    assert!(committed.exists(), "the committed segment stays");

    std::fs::remove_file(root.join(".trash")).unwrap();
    r.cold.next_scan = None;
    r.cold_tick(&mut st, &root, NOW_NS).unwrap();
    assert!(r.cold.job.is_none(), "finishing needs no conversion");
    assert!(r.cold.unfinished.is_empty());
    assert!(is_cold(&root, 1));
    assert!(committed.exists());
    assert!(!root.join(day().to_string()).exists(), "the hot day went");
    std::fs::remove_file(&committed).unwrap();
    assert_eq!(answers(&root), before);
}

#[test]
fn a_rename_that_fails_after_another_leaves_the_day_to_recovery() {
    let root = filled("cold-fail-partial", &[1, 2]);
    let mut r = retention(&root);
    r.recover_cold(&root).unwrap();
    // A committed hour segment 2, from a run before: it is never replaced.
    let committed = layout::segment_dir(&root, day(), 2);
    std::fs::create_dir_all(&committed).unwrap();
    std::fs::write(committed.join("sent"), b"").unwrap();
    let mut st = state(&root);
    let turned = r.turn_cold(&mut st, &root, day(), NOW_NS);
    assert!(turned.is_err(), "{turned:?}");
    assert!(committed.join("sent").exists(), "not replaced");
    assert!(
        !r.cold.recovered,
        "the segments renamed before the failure go to recovery"
    );
    r.recover_cold(&root).unwrap();
    assert!(layout::segment_dir(&root, day(), 1).is_dir());
    assert!(
        !root.join(day().to_string()).exists(),
        "each hot segment went"
    );
    assert!(committed.join("sent").exists());
}

#[test]
fn a_minute_segment_a_crash_left_is_tombstoned_before_it_goes() {
    let root = filled("cold-fail-tombstone", &[1]);
    let minutes = minutes_root(&root);
    let seg = layout::segment_dir(&minutes, day(), 1);
    std::fs::create_dir_all(&seg).unwrap();
    let file = layout::file(Kind::MetricMinutes, &seg, 1);
    std::fs::write(&file, b"").unwrap();
    let fake = crate::cold_store::fake::Fake::start();
    let mut r = retention(&root);
    r.cold.remotes[1] = Some(remote::fake_of(&fake, "davy", Kind::MetricMinutes));
    r.recover_cold(&root).unwrap();
    assert!(!seg.exists());
    assert!(
        !layout::day_dir(&minutes, day()).exists(),
        "the empty minute day goes with it"
    );
    let tombstone = layout::deletes_dir(&minutes).join(layout::tombstone(day(), 1, 1));
    assert!(tombstone.exists(), "the store's copy is deleted too");
    r.stop_cold(&root);
}

#[test]
fn a_recovery_retried_starts_the_uploader_that_did_not_start() {
    let root = filled("cold-fail-uploaders", &[1]);
    let fake = crate::cold_store::fake::Fake::start();
    let mut r = retention(&root);
    for (i, (dir, kind)) in roots(&root).into_iter().enumerate() {
        let remote: Arc<Remote> = remote::fake_of(&fake, "davy", kind);
        r.cold.remotes[i] = Some(remote);
        std::fs::create_dir_all(layout::cold_root(&dir)).unwrap();
    }
    // The minute uploader cannot read its holder.
    let holder = layout::cold_root(&minutes_root(&root)).join(".holder");
    std::fs::create_dir_all(&holder).unwrap();
    assert!(r.recover_cold(&root).is_err());
    assert_eq!(r.cold.uploads.len(), 1);
    std::fs::remove_dir(&holder).unwrap();
    r.recover_cold(&root).unwrap();
    let mut kinds: Vec<Kind> = r.cold.uploads.iter().map(|(k, _)| *k).collect();
    kinds.sort_by_key(|k| *k == Kind::MetricMinutes);
    assert_eq!(kinds, [Kind::MetricHours, Kind::MetricMinutes]);
    r.stop_cold(&root);
}
