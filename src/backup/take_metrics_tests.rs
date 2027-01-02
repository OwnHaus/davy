//! A backup of a directory whose metric writer takes points while it
//! runs. See "Backup and restore" under "Metrics" in docs/design.md.

use super::*;
use crate::{
    logs::store::{LogWriter, no_overrides},
    metrics::{
        HashKey, Kind, Point, SeriesKey, Value,
        cumulative::Batch,
        minutes::Refusals,
        otlp_attributes,
        store::{self as metric_store, Doc, Segment},
        writer::MetricWriter,
    },
    test_support::scratch,
    traces::store::{TraceWriter, floor::roomy},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};

const KEY: [u8; 32] = [7; 32];
/// 2027-01-15 08:00:00 UTC, unix nanoseconds: the writers' clock.
const NOW: i64 = 1_800_000_000_000_000_000;
/// Five minutes before [`NOW`], where every point goes.
const AT: i64 = NOW - 300_000_000_000;

/// `n` points of one counter of `project`, 1 each.
fn batch(project_id: i64, n: usize) -> Batch {
    let attrs = otlp_attributes(vec![], vec![]).unwrap();
    let point = Point {
        project_id,
        series: SeriesKey::new("sent", Kind::Counter, "", attrs).unwrap(),
        at: AT,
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

fn writer(root: &Path) -> MetricWriter {
    MetricWriter::start_on(
        root.to_path_buf(),
        HashKey::new(KEY),
        Refusals::default(),
        roomy,
        Arc::new(|| NOW),
    )
    .unwrap()
}

/// The sum of every minute row in the metric directory `root`, reading
/// each segment of each day: one that does not open fails the test.
fn counted(root: &Path) -> f64 {
    let day = crate::time::day_of(NOW);
    let mut sum = 0.0;
    for (n, _) in metric_store::segments(root, day).unwrap() {
        let segment = Segment::open(root, day, n, &HashKey::new(KEY)).unwrap();
        for row in metric_store::rows(&segment, Doc::Minute, 0, i64::MAX).unwrap() {
            sum += row.row.sum.unwrap_or(0.0);
        }
    }
    sum
}

/// Whether another open file holds a lock on `path`.
fn held(path: &Path) -> bool {
    let f = File::open(path).unwrap();
    !pause::try_lock(f.try_lock_shared()).unwrap()
}

#[test]
fn a_backup_under_metric_writes_restores_whole_and_leaves_the_stream_files_out() {
    let (data, project) = tests::source();
    let (logs, traces) = (crate::logs::dir(&data), crate::traces::store::dir(&data));
    let metrics = crate::metrics::writer::dir(&data);
    // What is written and committed before the backup.
    let first = writer(&metrics);
    first.queue.push(batch(project, 3)).unwrap();
    drop(first.queue);
    assert!(first.thread.join().unwrap());
    let before = counted(&metrics);
    assert!((before - 3.0).abs() < f64::EPSILON, "{before}");
    for name in METRICS_LEFT_OUT {
        fs::write(metrics.join(name), "kept beside the days").unwrap();
    }

    let log_writer = LogWriter::start(logs.clone(), 30, no_overrides()).unwrap();
    let trace_writer = TraceWriter::start_on(traces.clone(), roomy).unwrap();
    let second = writer(&metrics);
    // Points arrive all through the backup, so the writer turns its loop
    // and meets its gate.
    let (stop, pushed) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
    );
    let ingest = {
        let (stop, pushed, queue) = (stop.clone(), pushed.clone(), second.queue.clone());
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                if queue.push(batch(project, 1)).is_ok() {
                    pushed.fetch_add(1, Ordering::SeqCst);
                }
                thread::yield_now();
            }
        })
    };
    let mut gates = Vec::new();
    let (backup, _) = take_with(&data, Vec::new(), &mut |step| {
        let gate = metrics.join(pause::GATE);
        gates.push((format!("{step:?}"), held(&metrics), held(&gate)));
    })
    .unwrap();
    stop.store(true, Ordering::SeqCst);
    ingest.join().unwrap();
    drop(second.queue);
    assert!(second.thread.join().unwrap());
    drop(log_writer.queue);
    log_writer.thread.join().unwrap();
    drop(trace_writer.queue);
    trace_writer.thread.join().unwrap();
    let after = counted(&metrics);
    #[expect(clippy::cast_precision_loss, reason = "a test's count of points")]
    let total = 3.0 + pushed.load(Ordering::SeqCst) as f64;
    assert!((after - total).abs() < f64::EPSILON, "{after} of {total}");
    assert_eq!(
        gates,
        [
            ("Paused".to_owned(), true, true),
            ("InPause".to_owned(), true, true),
            ("AfterPause".to_owned(), false, false),
        ]
    );

    let into = scratch("backup-metrics-restored");
    super::super::restore::restore(backup.as_slice(), &into, false).unwrap();
    let restored = crate::metrics::writer::dir(&into);
    let got = counted(&restored);
    assert!(
        (before..=after).contains(&got),
        "{got} not in {before}..={after}"
    );
    let mut names: Vec<String> = link::entries(&restored)
        .unwrap()
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    names.sort();
    assert_eq!(names, [crate::time::day_of(NOW).to_string()]);
}

#[test]
fn a_metric_writer_holds_its_gate_once_it_started() {
    let metrics = crate::metrics::writer::dir(&scratch("backup-metrics-gate"));
    let w = writer(&metrics);
    // Entered before the start returns, so a backup that follows finds
    // the writer and waits for it to pause.
    assert!(pause::running(&metrics).unwrap());
    // It passed its gate before the start returned: it holds the
    // directory shared, so a backup's exclusive lock does not get it.
    let dir = File::open(&metrics).unwrap();
    assert!(!pause::try_lock(dir.try_lock()).unwrap());
    drop(dir);
    drop(w.queue);
    assert!(w.thread.join().unwrap());
}
