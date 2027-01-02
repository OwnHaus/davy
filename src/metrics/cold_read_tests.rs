//! Reads of a cold metric segment: which of hot and cold a read opens
//! while a day turns, and what a file that does not read counts.

use super::tests::{AT, NOW_NS, day, fill, root, state};
use crate::{
    logs::store::cold::{Kind, layout, turn::Step},
    metrics::{
        cold::{self, minutes_root},
        read::Opened,
        retention::{Retention, lock_dir},
        stats::fixture::{self, PROJECT, ample},
        store,
    },
    retention::MetricLock,
};
use std::{collections::HashMap, path::Path};

fn retention(root: &Path) -> Retention {
    let lock = MetricLock::default().with_dir(&lock_dir(root));
    Retention::new(400, || Ok(HashMap::new()), lock).with_hot_days(Some(1))
}

/// A root whose test day has hot segment 1, ended and built.
fn filled(name: &str) -> std::path::PathBuf {
    let root = root(name);
    let mut seg = fixture::segment(&root, AT, 1);
    fill(&mut seg, 9, &[1, 2, 7]);
    fixture::done(seg);
    super::tests::built(&root);
    root
}

#[test]
fn a_minute_segment_alone_is_not_cold() {
    let root = filled("cold-read-minutes-alone");
    std::fs::create_dir_all(layout::segment_dir(&minutes_root(&root), day(), 1)).unwrap();
    assert!(!cold::read::is_cold(&root, day(), 1));
    assert!(!Opened::open(&root, day(), 1).unwrap().is_cold());
}

#[test]
fn a_segment_reads_cold_once_its_hours_are_in_place() {
    let root = filled("cold-read-committed");
    let mut r = retention(&root);
    r.cold.crash = Some(Step::Renamed);
    let mut st = state(&root);
    r.turn_cold(&mut st, &root, day(), NOW_NS).unwrap();
    assert!(
        store::segment_dir(&root, day(), 1)
            .join("meta.json")
            .exists(),
        "the hot segment is still there"
    );
    assert!(Opened::open(&root, day(), 1).unwrap().is_cold());
}

#[test]
fn an_hour_file_that_does_not_read_is_counted() {
    let root = filled("cold-read-failed");
    let mut r = retention(&root);
    let mut st = state(&root);
    r.turn_cold(&mut st, &root, day(), NOW_NS).unwrap();
    let seg = layout::segment_dir(&root, day(), 1);
    let file = layout::file(Kind::MetricHours, &seg, PROJECT.cast_unsigned());
    let good = std::fs::read(&file).unwrap();
    std::fs::write(&file, &good[..good.len() - 3]).unwrap();
    let opened = Opened::open(&root, day(), 1).unwrap();
    let (bounds, whole, skipped) = opened.bounds(PROJECT, &ample()).unwrap();
    assert!(bounds.is_empty() && whole);
    assert_eq!(skipped, 1, "the file that did not read");
    let q = fixture::query(
        "requests",
        crate::metrics::stats::Agg::Sum,
        AT,
        AT + 86_400,
        crate::metrics::stats::Step::Whole,
    );
    let stats = fixture::stats(&root, &q, NOW_NS / 1_000_000_000);
    assert!(stats.skipped > 0 && stats.partial, "{stats:?}");
}
