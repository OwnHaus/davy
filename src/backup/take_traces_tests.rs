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
        store::{TraceWriter, floor::roomy},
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
use tantivy::{
    TantivyDocument,
    collector::DocSetCollector,
    query::TermQuery,
    schema::{IndexRecordOption, Value as _},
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

/// The numbers of the spans of `project` in the trace directory `root`
/// on `days`, every one of them: a trace lookup answers at most 500 and
/// the slowest of the rest, and the test trace has 10,000.
fn spanned(root: &Path, project: i64, days: [Date; 2]) -> BTreeSet<u64> {
    let mut all = BTreeSet::new();
    for day in days {
        let dir = root.join(day.to_string());
        if !dir.join("meta.json").exists() {
            continue;
        }
        let index = tantivy::Index::open_in_dir(&dir).unwrap();
        let schema = index.schema();
        let field = |name| schema.get_field(name).unwrap();
        let term = tantivy::Term::from_field_u64(field("project"), project.cast_unsigned());
        let query = TermQuery::new(term, IndexRecordOption::Basic);
        let searcher = index.reader().unwrap().searcher();
        for at in searcher.search(&query, &DocSetCollector).unwrap() {
            let doc: TantivyDocument = searcher.doc(at).unwrap();
            let id = doc.get_first(field("span_id")).and_then(|v| v.as_str());
            let id = crate::traces::span_id(id.unwrap()).unwrap();
            assert_eq!(
                doc.get_first(field("trace_id")).and_then(|v| v.as_str()),
                Some("07".repeat(16).as_str())
            );
            all.insert(u64::from_be_bytes(id) - 1);
        }
    }
    all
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
    let (backup, _) = take_with(&data, Vec::new(), &mut |step| {
        if step == Step::Paused {
            paused.store(true, Ordering::SeqCst);
            while !done.load(Ordering::SeqCst) {
                thread::yield_now();
            }
        }
    })
    .unwrap();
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

/// Whether another open file holds a lock on `path`, as a backup's pause
/// holds the writer's directory and its gate.
fn held(path: &Path) -> bool {
    let f = File::open(path).unwrap();
    !pause::try_lock(f.try_lock_shared()).unwrap()
}

/// What a backup at `step` finds of the writer of `root`: its directory
/// held, its gate held, and the writer there.
fn gate_of(root: &Path) -> [bool; 3] {
    [
        held(root),
        held(&root.join(pause::GATE)),
        pause::running(root).unwrap(),
    ]
}

/// Stops a log writer and a trace writer.
fn stop(logs: LogWriter, traces: TraceWriter) {
    drop(logs.queue);
    drop(traces.queue);
    logs.thread.join().unwrap();
    traces.thread.join().unwrap();
}

#[test]
fn a_backup_holds_both_gates_through_its_pause_and_lets_both_go_after() {
    let (data, _) = source();
    let (logs, traces) = (crate::logs::dir(&data), crate::traces::store::dir(&data));
    let log_writer = LogWriter::start(logs.clone(), 30, no_overrides()).unwrap();
    let trace_writer = TraceWriter::start_on(traces.clone(), roomy).unwrap();
    let mut seen = Vec::new();
    take_with(&data, Vec::new(), &mut |step| {
        seen.push((format!("{step:?}"), gate_of(&logs), gate_of(&traces)));
    })
    .unwrap();
    stop(log_writer, trace_writer);
    let paused = [true, true, true];
    let after = [false, false, true];
    assert_eq!(
        seen,
        [
            ("Paused".to_owned(), paused, paused),
            ("InPause".to_owned(), paused, paused),
            ("AfterPause".to_owned(), after, after),
        ]
    );
}

#[test]
fn a_running_trace_writer_pauses_and_a_stopped_one_is_not_found() {
    let data = scratch("backup-trace-writer");
    let traces = crate::traces::store::dir(&data);
    let writer = TraceWriter::start_on(traces.clone(), roomy).unwrap();
    let running = Paused::take(&traces, pause::TRACE_WRITER).unwrap();
    assert!(running.writer());
    running.end().unwrap();
    drop(writer.queue);
    writer.thread.join().unwrap();
    let stopped = Paused::take(&traces, pause::TRACE_WRITER).unwrap();
    assert!(!stopped.writer());
}

#[test]
fn a_backup_refuses_a_server_whose_trace_writer_has_no_gate() {
    let (data, _) = source();
    let (logs, traces) = (crate::logs::dir(&data), crate::traces::store::dir(&data));
    let log_writer = LogWriter::start(logs, 30, no_overrides()).unwrap();
    // A file where the gate goes keeps the trace writer from opening it.
    let gate = traces.join(pause::GATE);
    fs::create_dir_all(&traces).unwrap();
    fs::write(&gate, "").unwrap();
    let trace_writer = TraceWriter::start_on(traces.clone(), roomy).unwrap();
    fs::remove_file(&gate).unwrap();
    let refused = take(&data, Vec::new()).unwrap_err();
    stop(log_writer, trace_writer);
    let want = format!(
        "the server running on {} has no trace writer that pauses for backups",
        data.display()
    );
    assert!(refused.to_string().starts_with(&want), "{refused:#}");
}

#[test]
fn a_trace_directory_the_server_may_not_write_is_copied_as_before_traces() {
    // Root writes a directory of mode 0o555.
    if crate::test_support::as_root() {
        return;
    }
    let (data, _) = source();
    let logs = crate::logs::dir(&data);
    let traces = crate::traces::store::dir(&data);
    fs::create_dir_all(traces.join("2026-11-30")).unwrap();
    fs::write(traces.join("2026-11-30").join("meta.json"), "{}").unwrap();
    let mode = crate::test_support::Mode::set(&traces, 0o555, 0o755);
    let log_writer = LogWriter::start(logs, 30, no_overrides()).unwrap();
    let taken = take(&data, Vec::new());
    drop(log_writer.queue);
    log_writer.thread.join().unwrap();
    drop(mode);
    let (backup, _) = taken.unwrap();
    let into = scratch("backup-traces-read-only");
    super::super::restore::restore(backup.as_slice(), &into, false).unwrap();
    let traces = crate::traces::store::dir(&into);
    let names: Vec<String> = link::entries(&traces)
        .unwrap()
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    assert_eq!(names, ["2026-11-30"]);
    let meta = fs::read_to_string(traces.join("2026-11-30").join("meta.json")).unwrap();
    assert_eq!(meta, "{}");
}
