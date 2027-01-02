//! What the index of a cold hour file takes: the budget is looked at
//! before each frame, and a file past the cap is not read.

use super::{ColdSegment, MAX_ENTRIES};
use crate::{
    metrics::{
        read::Budget,
        retention::{
            Retention, lock_dir,
            turn::tests::{AT, NOW_NS, built, day, fill, root, state},
        },
        stats::fixture::{self, PROJECT, ample},
    },
    retention::MetricLock,
};
use std::{collections::HashMap, path::PathBuf};

/// A root whose test day turned cold.
fn cold(name: &str) -> PathBuf {
    let root = root(name);
    let mut seg = fixture::segment(&root, AT, 1);
    fill(&mut seg, 11, &[1, 2]);
    fixture::done(seg);
    built(&root);
    let lock = MetricLock::default().with_dir(&lock_dir(&root));
    let mut r = Retention::new(400, || Ok(HashMap::new()), lock).with_hot_days(Some(1));
    r.turn_cold(&mut state(&root), &root, day(), NOW_NS)
        .unwrap();
    root
}

#[test]
fn an_index_past_its_cap_is_refused_and_the_file_counted() {
    let root = cold("cold-read-cap");
    let seg = ColdSegment::open(&root, day(), 1);
    let hours = seg.hours(PROJECT, &ample());
    let Err(err) = hours.index_of(day(), &ample(), 2) else {
        panic!("read past the cap");
    };
    assert!(err.to_string().contains("past 2 series"), "{err:#}");
    assert!(hours.failed.get(), "the file did not read");
    assert!(hours.index_of(day(), &ample(), 2).is_err(), "nor again");
    let (bounds, whole, skipped) = seg.bounds(PROJECT, &ample());
    assert!(bounds.is_empty() && whole);
    assert_eq!(skipped, 1);
    let seg = ColdSegment::open(&root, day(), 1);
    let hours = seg.hours(PROJECT, &ample());
    let index = hours.index_of(day(), &ample(), MAX_ENTRIES).unwrap();
    assert!(index.is_some_and(|i| i.names.len() > 2));
}

#[test]
fn an_index_stops_when_the_budget_passed_and_reads_later() {
    let root = cold("cold-read-index-budget");
    let seg = ColdSegment::open(&root, day(), 1);
    let hours = seg.hours(PROJECT, &ample());
    let stopped = hours.index_of(day(), &Budget::checks(0), MAX_ENTRIES);
    assert!(stopped.unwrap().is_none(), "not read past the budget");
    assert!(!hours.failed.get());
    let later = hours.index_of(day(), &ample(), MAX_ENTRIES).unwrap();
    assert!(later.is_some_and(|i| !i.names.is_empty()), "nor kept empty");
}
