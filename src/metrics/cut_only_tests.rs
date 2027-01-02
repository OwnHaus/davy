//! Metric retention on a server without `--unstable-metrics`.

use super::CutOnly;
use crate::{
    logs::store::log_days::Mark,
    metrics::{
        read::DAY,
        retention::{Retention, lock_dir},
        stats::fixture::{NOW, day},
    },
    retention::MetricLock,
    test_support::scratch,
};
use std::{collections::HashMap, sync::Arc};

#[test]
fn a_server_without_the_flag_still_cuts_and_vouches_for_a_removal() {
    let root = scratch("metric-cut-only").join("metrics");
    std::fs::create_dir_all(lock_dir(&root)).unwrap();
    // Project 2 is being removed: its retention is 0 days.
    let lock = MetricLock::default().with_dir(&lock_dir(&root));
    let retention = Retention::new(400, || Ok(HashMap::from([(2, 0)])), lock);
    let cutting = CutOnly::start(root, retention, Arc::new(|| NOW * 1_000_000_000)).unwrap();
    let marks = cutting.marks();
    cutting.finish().unwrap();
    let got: Vec<Mark> = marks
        .take_up_to(10)
        .map(|f| f.segments.into_iter().flat_map(|s| s.marks).collect())
        .unwrap_or_default();
    assert_eq!(got.last(), Some(&Mark::Pass(day(NOW - 3 * DAY))));
}
