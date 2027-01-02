use super::*;
use crate::store::{create_project, open};

fn job(n: i64) -> (Write, oneshot::Receiver<Outcome>) {
    let (done, outcome) = oneshot::channel();
    let job = Job::Sweep {
        at: n,
        error_days: crate::retention::Defaults::default().error_days(),
    };
    (Write { job, done }, outcome)
}

#[test]
fn a_job_from_a_person_goes_first_while_ingest_is_full() {
    let (ingest_tx, ingest) = crossbeam_channel::bounded(2);
    let (ui_tx, ui) = crossbeam_channel::bounded(UI_QUEUE);
    for n in 1..=2 {
        ingest_tx.try_send(job(n).0).unwrap();
    }
    assert!(ingest_tx.try_send(job(3).0).is_err(), "ingest is full");
    ui_tx.try_send(job(99).0).unwrap();
    let batch = Queues::new(ui, ingest).next_batch(None).unwrap();
    let order: Vec<_> = batch
        .iter()
        .map(|w| match w.job {
            Job::Sweep { at, .. } => at,
            _ => 0,
        })
        .collect();
    assert_eq!(order, [99, 1, 2]);
}

#[test]
fn people_who_keep_writing_leave_half_of_each_batch_to_ingest() {
    let (ingest_tx, ingest) = crossbeam_channel::bounded(BATCH);
    let (ui_tx, ui) = crossbeam_channel::bounded(UI_QUEUE);
    for n in 0..64 {
        ui_tx.try_send(job(1000 + n).0).unwrap();
        ingest_tx.try_send(job(n).0).unwrap();
    }
    let batch = Queues::new(ui, ingest).next_batch(None).unwrap();
    let people = batch
        .iter()
        .filter(|w| matches!(w.job, Job::Sweep { at, .. } if at >= 1000))
        .count();
    assert_eq!((batch.len(), people), (64, 32));
}

#[test]
fn a_batch_that_reads_first_waits_for_a_cli_write_instead_of_failing() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WAITED: AtomicBool = AtomicBool::new(false);
    fn waiting(_tries: i32) -> bool {
        WAITED.store(true, Ordering::SeqCst);
        thread::yield_now();
        true
    }
    let root = crate::test_support::scratch("store-batch-busy");
    let mut writer = open(&root).unwrap();
    writer.busy_handler(Some(waiting)).unwrap();
    // The CLI, as `davy resolve`, writing from a process of its own.
    let cli = open(&root).unwrap();
    cli.execute_batch("BEGIN IMMEDIATE; INSERT INTO id_floor(name, id) VALUES ('cli', 1);")
        .unwrap();
    // A sweep reads the late monitors before it writes.
    let batch = thread::spawn(move || write_batch(&mut writer, &[job(0).0]));
    while !WAITED.load(Ordering::SeqCst) && !batch.is_finished() {
        thread::yield_now();
    }
    cli.execute_batch("COMMIT").unwrap();
    assert_eq!(batch.join().unwrap(), [Ok(())]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_retention_change_waits_while_the_log_writer_deletes() {
    use crate::retention::{By, Change, Setting, log_days};
    let root = crate::test_support::scratch("store-retention-lock");
    let c = open(&root).unwrap();
    let (api, _) = create_project(&c, "api").unwrap();
    let writer = Writer::start(open(&root).unwrap(), 8).unwrap();
    let deleting = writer.retention.hold();
    let change = Change {
        project: "api".into(),
        logs_days: Some(Setting::Days(2)),
        errors_days: None,
        traces_days: None,
        metrics_days: None,
    };
    let (done, outcome) = oneshot::channel();
    let job = Job::SetRetention(change, By::Person);
    writer.ui.send(Write { job, done }).unwrap();
    let (saved, waited) = std::sync::mpsc::channel();
    thread::spawn(move || saved.send(outcome.blocking_recv()).unwrap());
    let early = waited.recv_timeout(std::time::Duration::from_millis(300));
    assert!(early.is_err(), "saved during a deletion: {early:?}");
    assert!(log_days(&c).unwrap().is_empty());
    drop(deleting);
    assert_eq!(waited.recv().unwrap().unwrap(), Ok(()));
    let saved = std::collections::HashMap::from([(api.cast_unsigned(), 2)]);
    assert_eq!(log_days(&c).unwrap(), saved);
    drop((writer.sender, writer.ui));
    writer.thread.join().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// Queues `change` as the web UI does. Its outcome comes on the receiver.
fn change(writer: &Writer, change: crate::retention::Change) -> oneshot::Receiver<Outcome> {
    let (done, outcome) = oneshot::channel();
    let job = Job::SetRetention(change, crate::retention::By::Person);
    writer.ui.send(Write { job, done }).unwrap();
    outcome
}

#[test]
fn errors_are_stored_while_a_trace_cut_holds_up_a_trace_retention_change() {
    use crate::{
        event::ErrorEvent,
        retention::{Change, Setting, log_days, trace_days},
    };
    let root = crate::test_support::scratch("store-trace-lock");
    let c = open(&root).unwrap();
    let (api, _) = create_project(&c, "api").unwrap();
    let writer = Writer::start(open(&root).unwrap(), 8).unwrap();
    let cutting = writer.traces.hold();
    let days = |logs: Option<u32>, traces: Option<u32>| Change {
        project: "api".into(),
        logs_days: logs.map(Setting::Days),
        errors_days: None,
        traces_days: traces.map(Setting::Days),
        metrics_days: None,
    };
    let traces = change(&writer, days(None, Some(3)));
    // Queued after it, so it waits too and the two keep their order.
    let mut logs = change(&writer, days(Some(5), None));
    let event = serde_json::json!({"message": "payment declined", "environment": "prod"});
    let mut event = ErrorEvent::parse(event).unwrap();
    event.received_at = time::now_ms();
    event.timestamp = event.received_at;
    let (done, stored) = oneshot::channel();
    let job = Job::Ingest {
        project: api,
        events: vec![event],
        held: crate::http::body::Budget::new(0).hold(),
    };
    writer.sender.send(Write { job, done }).unwrap();
    assert_eq!(stored.blocking_recv().unwrap(), Ok(()));
    let events = "SELECT count(*) FROM events";
    assert_eq!(c.query_row(events, [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    assert!(logs.try_recv().is_err(), "the later change waits");
    assert!(trace_days(&c).unwrap().is_empty());
    assert!(log_days(&c).unwrap().is_empty());
    drop(cutting);
    assert_eq!(traces.blocking_recv().unwrap(), Ok(()));
    assert_eq!(logs.blocking_recv().unwrap(), Ok(()));
    let id = api.cast_unsigned();
    assert_eq!(
        trace_days(&c).unwrap(),
        std::collections::HashMap::from([(id, 3)])
    );
    assert_eq!(
        log_days(&c).unwrap(),
        std::collections::HashMap::from([(id, 5)])
    );
    drop((writer.sender, writer.ui));
    writer.thread.join().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_usage_write_that_fails_leaves_the_rest_of_its_batch_stored() {
    let mut c = Connection::open_in_memory().unwrap();
    super::super::init(&mut c).unwrap();
    create_project(&c, "api").unwrap();
    c.execute_batch(crate::usage::UNDO).unwrap();
    let first = Job::First {
        what: crate::firsts::First::Log,
        at: 1_795_392_000_000,
    };
    let count = Job::Usage(vec![crate::usage::Row {
        day: "2026-11-23".parse().unwrap(),
        project: 1,
        signal: crate::usage::Signal::Logs,
        count: crate::usage::Count::new(1, 10),
    }]);
    let batch: Vec<Write> = [first, count]
        .into_iter()
        .map(|job| Write {
            job,
            done: oneshot::channel().0,
        })
        .collect();
    let outcomes = write_batch(&mut c, &batch);
    assert_eq!(
        outcomes,
        [Ok(()), Err("no such table: usage_daily".to_owned())]
    );
    let firsts: i64 = c
        .query_row("SELECT count(*) FROM firsts WHERE what='log'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(firsts, 1);
}

#[test]
fn a_log_days_write_that_fails_leaves_the_rest_of_its_batch_stored() {
    let mut c = Connection::open_in_memory().unwrap();
    super::super::init(&mut c).unwrap();
    create_project(&c, "api").unwrap();
    c.execute_batch(crate::usage::stored::UNDO).unwrap();
    let first = Job::First {
        what: crate::firsts::First::Log,
        at: 1_795_392_000_000,
    };
    let stored = Job::LogDays(crate::logs::store::log_days::Flush {
        start: Some(1_795_392_000_000),
        drops: Vec::new(),
        segments: vec![crate::logs::store::log_days::Segment {
            rows: vec![crate::logs::store::log_days::Row {
                day: "2026-11-23".parse().unwrap(),
                project: 1,
                count: crate::usage::Count::new(1, 10),
            }],
            marks: Vec::new(),
        }],
    });
    let batch: Vec<Write> = [first, stored]
        .into_iter()
        .map(|job| Write {
            job,
            done: oneshot::channel().0,
        })
        .collect();
    let outcomes = write_batch(&mut c, &batch);
    assert_eq!(
        outcomes,
        [Ok(()), Err("no such table: log_days".to_owned())]
    );
    let firsts: Vec<String> = c
        .prepare("SELECT what FROM firsts")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    // The start of counting went back with its job.
    assert_eq!(firsts, ["log"]);
}

#[test]
fn a_search_write_that_fails_leaves_the_rest_of_its_batch_stored() {
    use crate::usage::savings::searches::{By, Search};
    let mut c = Connection::open_in_memory().unwrap();
    super::super::init(&mut c).unwrap();
    create_project(&c, "api").unwrap();
    c.execute_batch("DROP TABLE search_days").unwrap();
    let first = Job::First {
        what: crate::firsts::First::Log,
        at: 1_795_392_000_000,
    };
    let search = Job::Search {
        at: 1_795_392_000_000,
        search: Search {
            by: By::Agent,
            project: Some(1),
            since: 0,
            until: 1,
            level: None,
            pattern: None,
            query: None,
        },
    };
    let batch: Vec<Write> = [first, search]
        .into_iter()
        .map(|job| Write {
            job,
            done: oneshot::channel().0,
        })
        .collect();
    let outcomes = write_batch(&mut c, &batch);
    assert_eq!(
        outcomes,
        [Ok(()), Err("no such table: search_days".to_owned())]
    );
    let rows: (i64, i64) = c
        .query_row(
            "SELECT (SELECT count(*) FROM firsts WHERE what='log'), (SELECT count(*) FROM searches)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // The first log stays, and the search went back with its own job.
    assert_eq!(rows, (1, 0));
}

/// 2026-11-25T10:00:00Z, the start of an hour.
const HOUR: i64 = 1_795_600_800_000;

/// A new error `message`, received at `at`.
fn ingest(project: i64, n: u32, message: &str, at: i64) -> (Write, oneshot::Receiver<Outcome>) {
    let mut e = crate::event::ErrorEvent::parse(serde_json::json!({
        "event_id": format!("{n:032x}"),
        "message": message,
    }))
    .unwrap();
    e.received_at = at;
    let (done, outcome) = oneshot::channel();
    let job = Job::Ingest {
        project,
        events: vec![e],
        held: crate::http::body::Budget::new(0).hold(),
    };
    (Write { job, done }, outcome)
}

fn titles(c: &Connection) -> Vec<String> {
    c.prepare("SELECT title FROM issues ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn a_batch_that_rolls_back_takes_back_the_new_issues_it_counted() {
    let root = crate::test_support::scratch("store-cap-rollback");
    let mut c = open(&root).unwrap();
    create_project(&c, "api").unwrap();
    let mut issues = NewIssues::new(1);
    // No project 9, so the batch fails after its first job opened an issue
    // and its second reached the cap.
    let batch = [
        ingest(1, 1, "first", HOUR).0,
        ingest(1, 2, "over", HOUR).0,
        ingest(9, 3, "other", HOUR).0,
    ];
    assert!(
        write(&mut c, &batch, &mut issues, &Beat::default())
            .iter()
            .all(Result::is_err)
    );
    assert!(issues.reached.is_empty(), "nothing to warn of");
    let batch = [ingest(1, 4, "second", HOUR + 1).0];
    assert_eq!(
        write(&mut c, &batch, &mut issues, &Beat::default()),
        [Ok(())]
    );
    assert_eq!(titles(&c), ["second"]);
    let batch = [ingest(1, 5, "third", HOUR + 2).0];
    assert_eq!(
        write(&mut c, &batch, &mut issues, &Beat::default()),
        [Ok(())]
    );
    assert!(
        issues.reached.is_empty(),
        "warned once the batch was stored"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn the_cap_counts_across_batches() {
    let root = crate::test_support::scratch("store-cap-batches");
    let c = open(&root).unwrap();
    create_project(&c, "api").unwrap();
    let writer = Writer::start_with(open(&root).unwrap(), 8, NewIssues::new(2)).unwrap();
    // Each job is its own batch: the next goes once the last is stored.
    for (n, message) in [(1, "first"), (2, "second"), (3, "third")] {
        let (job, outcome) = ingest(1, n, message, HOUR + i64::from(n));
        writer.sender.send(job).unwrap();
        assert_eq!(outcome.await.unwrap(), Ok(()));
    }
    let Writer {
        sender, ui, thread, ..
    } = writer;
    drop((sender, ui));
    thread.join().unwrap();
    assert_eq!(titles(&c), ["first", "second"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn a_restart_keeps_the_counts_of_the_hour() {
    let root = crate::test_support::scratch("store-cap-restart");
    let c = open(&root).unwrap();
    create_project(&c, "api").unwrap();
    for (n, message) in [(1, "first"), (2, "second")] {
        let writer = Writer::start_with(open(&root).unwrap(), 8, NewIssues::new(1)).unwrap();
        let (job, outcome) = ingest(1, n, message, HOUR + i64::from(n));
        writer.sender.send(job).unwrap();
        assert_eq!(outcome.await.unwrap(), Ok(()));
        let Writer {
            sender, ui, thread, ..
        } = writer;
        drop((sender, ui));
        thread.join().unwrap();
    }
    assert_eq!(titles(&c), ["first"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn writes_that_fail_on_the_disk_fail_the_writer_and_a_refused_job_does_not() {
    use crate::beat::{FAILED_WRITES, State};
    let root = crate::test_support::scratch("store-writer-disk");
    let mut c = open(&root).unwrap();
    let beat = Beat::default();
    // No project 9: the database refuses the job, the disk is fine.
    for n in 1..=FAILED_WRITES {
        let batch = [ingest(9, n, "other", HOUR).0];
        assert!(write(&mut c, &batch, &mut NewIssues::default(), &beat)[0].is_err());
    }
    assert_eq!(beat.state(), State::Idle);
    // A read-only database stands for a disk that takes no writes.
    c.pragma_update(None, "query_only", true).unwrap();
    let writer = Writer::start(c, 8).unwrap();
    for n in 1..=FAILED_WRITES {
        let (w, done) = job(n.into());
        writer.sender.send(w).unwrap();
        assert!(done.blocking_recv().unwrap().is_err());
    }
    assert_eq!(writer.beat.state(), State::Failing);
    drop((writer.sender, writer.ui));
    writer.thread.join().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}
