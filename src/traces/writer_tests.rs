//! The trace writer as it runs on its own thread.

use super::{TraceQueueError, TraceWriter};
use crate::{
    beat::{FAILED_WRITES, State},
    test_support::scratch,
    traces::{
        Batch,
        store::{
            floor::{Volume, roomy},
            tests::{MIDNIGHT, ids, span},
        },
    },
};
use crate::{
    retention::TraceLock,
    traces::store::{Retention, lock_dir},
};
use anyhow::{Result, bail};
use jiff::civil::date;
use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

const GIB: u64 = 1024 * 1024 * 1024;

fn one() -> Batch {
    let mut batch = Batch::new();
    batch.spans = vec![span(1, MIDNIGHT)];
    batch.recount();
    batch
}

#[test]
fn the_running_writer_commits_within_a_second_or_so() {
    let root = scratch("trace-commit-every");
    let writer = TraceWriter::start_on(root.clone(), roomy).unwrap();
    writer.queue.push(one()).unwrap();
    // Read while the writer runs, so only its commit each second can show
    // the span.
    let deadline = Instant::now() + Duration::from_secs(10);
    while ids(&root, date(2026, 12, 4)).is_empty() {
        assert!(Instant::now() < deadline, "no commit within 10 s");
        std::thread::yield_now();
    }
    drop(writer.queue);
    writer.thread.join().unwrap();
}

#[expect(clippy::unnecessary_wraps, reason = "a `Volume` returns a `Result`")]
fn full(_: &Path) -> Result<(u64, u64)> {
    Ok((0, 100 * GIB))
}

fn broken(_: &Path) -> Result<(u64, u64)> {
    bail!("no volume")
}

#[expect(clippy::unnecessary_wraps, reason = "a `Volume` returns a `Result`")]
fn sizeless(_: &Path) -> Result<(u64, u64)> {
    Ok((0, 0))
}

#[test]
fn a_volume_below_the_floor_refuses_the_first_spans() {
    let writer = TraceWriter::start_on(scratch("trace-floor-start"), full).unwrap();
    assert!(writer.queue.low_disk());
    assert_eq!(writer.queue.push(one()), Err(TraceQueueError::LowDisk));
    drop(writer.queue);
    writer.thread.join().unwrap();
}

#[test]
fn a_volume_that_cannot_be_read_does_not_refuse_spans() {
    let volumes: [Volume; 2] = [broken, sizeless];
    for volume in volumes {
        let writer = TraceWriter::start_on(scratch("trace-floor-broken"), volume).unwrap();
        assert!(!writer.queue.low_disk());
        assert_eq!(writer.queue.push(one()), Ok(()));
        drop(writer.queue);
        writer.thread.join().unwrap();
    }
}

/// Waits up to 10 s for `done`, while the writer runs.
fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "not {what} within 10 s");
        std::thread::yield_now();
    }
}

#[test]
fn spans_that_fail_on_the_disk_make_the_writer_failing_until_a_commit_lands() {
    let root = scratch("trace-beat");
    let writer = TraceWriter::start_on(root.clone(), roomy).unwrap();
    // A file where the trace directory was: no day can be made in it.
    // The directory, which holds the backup gate, waits beside it.
    let aside = root.with_extension("aside");
    std::fs::rename(&root, &aside).unwrap();
    std::fs::write(&root, b"").unwrap();
    for _ in 0..FAILED_WRITES {
        writer.queue.push(one()).unwrap();
    }
    until("failing", || writer.beat.state() == State::Failing);
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&aside, &root).unwrap();
    writer.queue.push(one()).unwrap();
    until("healthy", || writer.beat.state().healthy());
    assert_eq!(ids(&root, date(2026, 12, 4)), [[1; 8]]);
    drop(writer.queue);
    writer.thread.join().unwrap();
}

#[test]
fn a_writer_without_spans_starts_where_it_cannot_make_the_retention_lock() {
    let root = scratch("trace-no-lock-dir");
    std::fs::create_dir_all(&root).unwrap();
    // A file where the lock's directory goes, as on a trace directory the
    // server may not write.
    std::fs::write(lock_dir(&root), b"").unwrap();
    let retention = || {
        let lock = TraceLock::default().with_dir(&lock_dir(&root));
        Retention::new(30, || Ok(HashMap::new()), lock)
    };
    assert!(TraceWriter::start(root.clone(), true, retention(), None).is_err());
    let writer = TraceWriter::start(root.clone(), false, retention(), None).unwrap();
    drop(writer.queue);
    writer.thread.join().unwrap();
}
