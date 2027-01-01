use super::*;
use crate::metrics::{
    Kind, Point, SeriesKey, Value, otlp_attributes,
    store::{self, Doc, Segment},
};
use crate::traces::store::floor::roomy;

const GIB: u64 = 1 << 30;
const TOTAL: u64 = 100 * GIB;
/// 2027-01-15 08:00:00 UTC, unix nanoseconds.
const NOW: i64 = 1_800_000_000_000_000_000;

fn batch(n: usize) -> Batch {
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    let point = Point {
        project_id: 1,
        series: SeriesKey::new("sent", Kind::Counter, "", attrs).expect("series"),
        at: NOW + 10_000_000_000,
        value: Value::Count(1.0),
        exemplar: None,
        stream: None,
        span: None,
    };
    Batch {
        points: vec![point; n],
        noisy: Vec::new(),
    }
}

/// A full volume: nothing free.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the writer takes a fallible volume reader"
)]
fn full(_: &Path) -> Result<(u64, u64)> {
    Ok((0, TOTAL))
}

#[test]
fn the_metric_floor_sits_above_the_span_floor_and_waits_for_a_margin() {
    // 5% and 1% of 100 GiB: spans stop at 5 GiB and come back at 6.
    assert_eq!(
        (floor::floor(TOTAL), stop_below(TOTAL), resume_at(TOTAL)),
        (5 * GIB, 6 * GIB, 7 * GIB)
    );
    let f = Floor::default();
    assert_eq!(f.read(6 * GIB, TOTAL), None);
    assert_eq!(f.read(6 * GIB - 1, TOTAL), Some(true));
    assert_eq!(
        f.read(7 * GIB - 1, TOTAL),
        None,
        "still low below the margin"
    );
    assert!(f.low());
    assert_eq!(f.read(7 * GIB, TOTAL), Some(false));
    assert_eq!(
        f.refusal(),
        "free disk space on the data volume fell below the metric floor of 6.4 GB; metrics are refused until 7.5 GB is free"
    );
}

#[test]
fn the_queue_refuses_below_the_floor_before_it_is_full() {
    let floor = Floor::default();
    let (queue, inbox) = MetricQueue::bounded(2, 1 << 20, floor.clone());
    assert_eq!(queue.push(batch(3)), Err(MetricQueueError::TooLarge));
    assert_eq!(queue.push(batch(2)), Ok(()));
    assert_eq!(queue.push(batch(1)), Err(MetricQueueError::Full));
    floor.read(0, TOTAL);
    assert_eq!(queue.push(batch(1)), Err(MetricQueueError::LowDisk));
    drop(inbox);
    floor.read(TOTAL, TOTAL);
    assert_eq!(queue.push(batch(1)), Err(MetricQueueError::Stopped));
}

#[test]
fn a_batch_weighs_its_points_and_their_heap() {
    let one = batch(1);
    let two = batch(2);
    assert_eq!((one.rows(), two.rows()), (1, 2));
    assert_eq!(two.heap(), 2 * one.heap());
    assert!(one.heap() >= size_of::<Point>());
}

#[test]
fn a_writer_stops_cleanly_with_its_points_written() {
    let root = crate::test_support::scratch("metric-writer").join("metrics");
    let w = MetricWriter::start_on(
        root.clone(),
        HashKey::new([7; 32]),
        Refusals::default(),
        roomy,
        Arc::new(|| NOW + 20_000_000_000),
    )
    .expect("start");
    assert_eq!(w.queue.push(batch(3)), Ok(()));
    drop(w.queue);
    assert!(w.thread.join().expect("no panic"), "the last commit landed");

    let day = crate::time::day_of(NOW);
    assert_eq!(store::segments(&root, day).unwrap(), [(1, false)]);
    let segment = Segment::open(&root, day, 1, &HashKey::new([7; 32])).unwrap();
    let rows = store::rows(&segment, Doc::Minute, 0, i64::MAX).unwrap();
    let got: Vec<_> = rows.iter().map(|s| (s.at, s.row.sum)).collect();
    assert_eq!(got, [(1_800_000_000, Some(3.0))]);
}

#[test]
fn a_writer_started_below_the_floor_refuses_at_once() {
    let root = crate::test_support::scratch("metric-writer-full").join("metrics");
    let w = MetricWriter::start_on(
        root,
        HashKey::new([7; 32]),
        Refusals::default(),
        full,
        Arc::new(|| NOW),
    )
    .expect("start");
    assert!(w.queue.floor().low());
    assert_eq!(w.queue.push(batch(1)), Err(MetricQueueError::LowDisk));
    drop(w.queue);
    assert!(w.thread.join().expect("no panic"));
}
