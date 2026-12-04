//! The trace writer as it runs on its own thread.

use super::{TraceQueueError, TraceWriter};
use crate::{
    test_support::scratch,
    traces::{
        Batch,
        store::{
            floor::{Volume, roomy},
            tests::{MIDNIGHT, ids, span},
        },
    },
};
use anyhow::{Result, bail};
use jiff::civil::date;
use std::{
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
