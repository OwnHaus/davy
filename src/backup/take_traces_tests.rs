//! A backup of a directory that takes logs and spans while it runs. See
//! "Retention, usage and backup" under "Traces" in docs/design.md.

use super::tests::{a_moment, logged, record, source, wait_for_logs};
use super::*;
use crate::{
    logs::{
        LogRecord,
        store::{LogWriter, no_overrides},
    },
    test_support::scratch,
    time::DAY_NS,
    traces::{
        Batch, Span, SpanKind, SpanSource, SpanStatus,
        store::{TraceWriter, floor::roomy, read_trace},
    },
};
use jiff::civil::Date;
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

const TRACE: [u8; 16] = [7; 16];
const BATCH: u64 = 20;
/// Logs and spans of each before the pause, and of each during it: the
/// latter fit both queues whatever the writers have not taken yet.
const HALF: u64 = 5_000;

/// Span `n` of the test trace, ending at `end`.
fn span(project_id: i64, n: u64, end: i64) -> Span {
    Span {
        project_id,
        trace_id: TRACE,
        span_id: (n + 1).to_be_bytes(),
        parent_span_id: None,
        end,
        duration: 1_000,
        name: "job".into(),
        op: Some("queue.process".into()),
        service: None,
        kind: SpanKind::Unspecified,
        status: SpanStatus::Ok,
        segment: true,
        source: SpanSource::SpanV2,
        attributes: Vec::new(),
        resource: None,
    }
}

/// The numbers of the spans of the test trace in the trace directory
/// `root` on `days`.
fn spanned(root: &Path, project: i64, days: [Date; 2]) -> BTreeSet<u64> {
    days.iter()
        .flat_map(|day| read_trace(root, *day, project, TRACE).unwrap())
        .map(|s| u64::from_be_bytes(s.span_id) - 1)
        .collect()
}

/// The number of documents in each day index under `root`, opened as a
/// server would open it, by day.
fn days(root: &Path) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = link::entries(root)
        .unwrap()
        .into_iter()
        .filter(|(name, ..)| crate::logs::store::parse_day(name).is_some())
        .map(|(name, path, _)| {
            let index = tantivy::Index::open_in_dir(&path).unwrap();
            (name, index.reader().unwrap().searcher().num_docs())
        })
        .collect();
    out.sort();
    out
}

/// Logs and spans in batches of [`BATCH`], each on yesterday or today in
/// turn, on a thread of its own: [`HALF`] of each, then, once the backup
/// has paused both writers, as many again.
struct Ingest {
    paused: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: thread::JoinHandle<(LogWriter, TraceWriter)>,
}

impl Ingest {
    fn start(logs: LogWriter, traces: TraceWriter, project: i64, today: i64) -> Self {
        let (paused, done) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (p, d) = (paused.clone(), done.clone());
        let thread = thread::spawn(move || {
            let mut n = 0;
            while n < 2 * HALF {
                while n == HALF && !p.load(Ordering::SeqCst) {
                    thread::yield_now();
                }
                let at = today - i64::from(n % (2 * BATCH) == 0) * DAY_NS;
                let mut batch = Batch::new();
                batch.spans = (n..n + BATCH).map(|i| span(project, i, at)).collect();
                batch.recount();
                traces.queue.push(batch).unwrap();
                let records: Vec<LogRecord> =
                    (n..n + BATCH).map(|i| record(project, at, i)).collect();
                assert!(logs.queue.push(records).is_ok(), "the log queue is full");
                n += BATCH;
            }
            d.store(true, Ordering::SeqCst);
            (logs, traces)
        });
        Self {
            paused,
            done,
            thread,
        }
    }

    /// Waits for the source to end and stops both writers.
    fn stop(self) {
        let (logs, traces) = self.thread.join().unwrap();
        drop(logs.queue);
        drop(traces.queue);
        logs.thread.join().unwrap();
        traces.thread.join().unwrap();
    }
}

#[test]
fn a_backup_during_log_and_span_ingest_restores_every_day_as_of_its_pause() {
    let (data, project) = source();
    let (logs, traces) = (crate::logs::dir(&data), crate::traces::store::dir(&data));
    let log_writer = LogWriter::start(logs.clone(), 30, no_overrides()).unwrap();
    let trace_writer = TraceWriter::start_on(traces.clone(), roomy).unwrap();
    let now = crate::time::now_ns();
    let today = crate::time::day_of(now);
    let both = [today.yesterday().unwrap(), today];
    let ingest = Ingest::start(log_writer, trace_writer, project, now);
    wait_for_logs(&logs, 200);
    while spanned(&traces, project, both).len() < 200 {
        thread::yield_now();
    }
    // The second half arrives while both writers are paused: queued, and
    // written only after the pause, so not in the backup.
    let (paused, done) = (ingest.paused.clone(), ingest.done.clone());
    let (backup, taken) = take_with(&data, Vec::new(), &mut |step| {
        if step == Step::Paused {
            paused.store(true, Ordering::SeqCst);
            while !done.load(Ordering::SeqCst) {
                thread::yield_now();
            }
        }
    })
    .unwrap();
    assert!(taken.pause < Duration::from_secs(5), "{:?}", taken.pause);
    ingest.stop();
    assert_eq!(logged(&logs).len() as u64, 2 * HALF);
    assert_eq!(spanned(&traces, project, both).len() as u64, 2 * HALF);

    let into = scratch("backup-traces-restored");
    super::super::restore::restore(backup.as_slice(), &into, false).unwrap();
    let (logs, traces) = (crate::logs::dir(&into), crate::traces::store::dir(&into));
    let names = |d: &[(String, u64)]| d.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    let want = both.map(|d| d.to_string()).to_vec();
    let (log_days, span_days) = (days(&logs), days(&traces));
    assert_eq!((names(&log_days), names(&span_days)), (want.clone(), want));
    let restored_logs = logged(&logs);
    let restored_spans = spanned(&traces, project, both);
    for (what, got) in [("logs", &restored_logs), ("spans", &restored_spans)] {
        assert!(a_moment(got), "{} {what}, not 0..n", got.len());
        let n = got.len() as u64;
        assert!((200..=HALF).contains(&n), "{n} {what}");
    }
    let docs = |d: &[(String, u64)]| d.iter().map(|(_, n)| n).sum::<u64>();
    assert_eq!(docs(&span_days), restored_spans.len() as u64);
    assert_eq!(docs(&log_days), restored_logs.len() as u64);
    // What the trace writer keeps beside its days is not backed up.
    let mut kept: Vec<String> = link::entries(&traces)
        .unwrap()
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    kept.sort();
    assert_eq!(kept, names(&span_days));
}
