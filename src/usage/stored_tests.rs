use super::*;
use crate::{
    event::ErrorEvent,
    logs::store::log_days::{LogDays, Mark, Row, Segment},
    store,
};
use serde_json::json;

/// 2026-11-23T00:00:00Z in unix milliseconds.
const NOV_23: i64 = 1_795_392_000_000;
const DAY_MS: i64 = 86_400_000;

fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "api").unwrap();
    store::create_project(&c, "shop").unwrap();
    c
}

fn day(s: &str) -> Date {
    s.parse().unwrap()
}

fn rows(rows: Vec<Row>) -> Flush {
    Flush {
        start: None,
        drops: Vec::new(),
        segments: vec![Segment {
            rows,
            marks: Vec::new(),
        }],
    }
}

fn row(d: &str, project: i64, records: u64, bytes: u64) -> Row {
    Row {
        day: day(d),
        project,
        count: Count { records, bytes },
    }
}

fn number(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn store_days(c: &Connection) -> Vec<(String, i64, i64, i64)> {
    let mut q = c
        .prepare("SELECT day, at, bytes, events FROM store_days ORDER BY day")
        .unwrap();
    q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn writes_add_to_the_days_rows_and_skip_unknown_projects() {
    let c = memory();
    let flush = rows(vec![
        row("2026-11-23", 1, 2, 30),
        row("2026-11-23", 3, 1, 10),
    ]);
    write(&c, &flush).unwrap();
    write(&c, &rows(vec![row("2026-11-23", 1, 1, 5)])).unwrap();
    let got = between(&c, day("2026-11-23"), day("2026-11-23"), None).unwrap();
    assert_eq!(
        got,
        HashMap::from([(
            1,
            Count {
                records: 3,
                bytes: 35
            }
        )])
    );
    assert_eq!(number(&c, "SELECT count(*) FROM log_days"), 1);
}

#[test]
fn counting_start_is_recorded_once() {
    let c = memory();
    let log_days = LogDays::new(NOV_23);
    let first = log_days.take();
    assert_eq!(first.start, Some(NOV_23));
    assert_eq!(log_days.take().start, None, "taken once");
    write(&c, &first).unwrap();
    // A server started later counts from then, but the first start stays.
    let later = Flush {
        start: Some(NOV_23 + DAY_MS),
        drops: Vec::new(),
        segments: Vec::new(),
    };
    write(&c, &later).unwrap();
    let at = "SELECT at FROM firsts WHERE what='log_days'";
    assert_eq!(number(&c, at), NOV_23);
}

#[test]
fn a_cut_row_stays_cut() {
    let c = memory();
    let d = day("2026-11-20");
    let flush = Flush {
        start: None,
        drops: Vec::new(),
        segments: vec![
            Segment {
                rows: vec![row("2026-11-20", 1, 1, 1), row("2026-11-20", 2, 1, 1)],
                marks: vec![Mark::Only(d, vec![1])],
            },
            Segment {
                rows: vec![row("2026-11-20", 1, 1, 1)],
                marks: vec![Mark::AllBut(d, vec![1, 2])],
            },
        ],
    };
    write(&c, &flush).unwrap();
    let cut = "SELECT group_concat(cut) FROM (SELECT cut FROM log_days ORDER BY project_id)";
    let cut: String = c.query_row(cut, [], |r| r.get(0)).unwrap();
    assert_eq!(cut, "1,0");
}

#[test]
fn store_days_samples_live_pages_and_events_once_a_day() {
    let c = memory();
    for message in ["boom", "boom", "bang"] {
        let e = ErrorEvent::parse(json!({"message": message})).unwrap();
        store::insert(&c, 1, &e).unwrap();
    }
    let live = number(&c, "PRAGMA page_count") - number(&c, "PRAGMA freelist_count");
    let bytes = live * number(&c, "PRAGMA page_size");
    sample(&c, NOV_23 + 5).unwrap();
    let e = ErrorEvent::parse(json!({"message": "later"})).unwrap();
    store::insert(&c, 2, &e).unwrap();
    sample(&c, NOV_23 + DAY_MS - 1).unwrap();
    assert_eq!(
        store_days(&c),
        [("2026-11-23".to_owned(), NOV_23 + 5, bytes, 3)]
    );
    sample(&c, NOV_23 + DAY_MS).unwrap();
    let next = store_days(&c).pop().unwrap();
    assert_eq!((next.0.as_str(), next.3), ("2026-11-24", 4));
}

#[test]
fn store_days_count_live_pages_not_free_ones() {
    let c = memory();
    let filler = "x".repeat(100_000);
    c.execute("CREATE TABLE filler(v TEXT)", []).unwrap();
    for _ in 0..20 {
        c.execute("INSERT INTO filler VALUES (?1)", [&filler])
            .unwrap();
    }
    c.execute("DELETE FROM filler", []).unwrap();
    assert!(number(&c, "PRAGMA freelist_count") > 400);
    let live = number(&c, "PRAGMA page_count") - number(&c, "PRAGMA freelist_count");
    sample(&c, NOV_23).unwrap();
    let bytes = number(&c, "SELECT bytes FROM store_days");
    assert_eq!(bytes, live * number(&c, "PRAGMA page_size"));
}

/// Marks every row of the days in `days` cut.
fn cut(c: &Connection, days: &[&str]) {
    let marks = days
        .iter()
        .map(|d| Mark::AllBut(day(d), Vec::new()))
        .collect();
    let segments = vec![Segment {
        rows: Vec::new(),
        marks,
    }];
    let flush = Flush {
        start: None,
        drops: Vec::new(),
        segments,
    };
    write(c, &flush).unwrap();
}

#[test]
fn log_days_and_store_days_are_pruned_after_400_days() {
    let c = memory();
    let flush = rows(vec![row("2025-10-19", 1, 1, 1), row("2025-10-20", 1, 1, 1)]);
    write(&c, &flush).unwrap();
    cut(&c, &["2025-10-19", "2025-10-20"]);
    // 2026-11-23 is 400 days after 2025-10-19.
    let old = NOV_23 - 400 * DAY_MS;
    sample(&c, old).unwrap();
    sample(&c, old + DAY_MS).unwrap();
    prune(&c, NOV_23).unwrap();
    let days = "SELECT group_concat(day) FROM log_days";
    let days: String = c.query_row(days, [], |r| r.get(0)).unwrap();
    assert_eq!(days, "2025-10-20");
    let kept: Vec<String> = store_days(&c).into_iter().map(|r| r.0).collect();
    assert_eq!(kept, ["2025-10-20"]);
}

#[test]
fn a_row_whose_logs_are_kept_is_not_pruned_after_400_days() {
    let c = memory();
    let flush = rows(vec![row("2024-11-23", 1, 1, 1), row("2024-11-23", 2, 1, 1)]);
    write(&c, &flush).unwrap();
    let flush = Flush {
        start: None,
        drops: Vec::new(),
        segments: vec![Segment {
            rows: Vec::new(),
            marks: vec![Mark::Only(day("2024-11-23"), vec![2])],
        }],
    };
    write(&c, &flush).unwrap();
    prune(&c, NOV_23).unwrap();
    let left = "SELECT coalesce(group_concat(project_id), '') FROM log_days";
    let left: String = c.query_row(left, [], |r| r.get(0)).unwrap();
    assert_eq!(left, "1");
}

#[test]
fn trace_days_are_read_per_day_and_pruned_after_400_days_once_cut() {
    let c = memory();
    let flush = rows(vec![
        row("2025-10-19", 1, 3, 30),
        row("2025-10-19", 2, 4, 40),
        row("2025-10-20", 1, 5, 50),
        row("2026-11-22", 2, 6, 60),
    ]);
    write_traces(&c, &flush).unwrap();
    // Project 2 still has spans on its first day.
    c.execute(
        "UPDATE trace_days SET cut=1 WHERE day<'2026-01-01' AND project_id=1",
        [],
    )
    .unwrap();
    let read = |from| -> Vec<(String, u64, bool)> {
        let days = trace_days(&c, day(from)).unwrap();
        days.into_iter()
            .map(|d| (d.day.to_string(), d.spans, d.cut))
            .collect()
    };
    assert_eq!(
        read("2025-10-20"),
        [
            ("2025-10-20".into(), 5, true),
            ("2026-11-22".into(), 6, false)
        ]
    );
    prune(&c, NOV_23).unwrap();
    assert_eq!(
        read("2025-01-01"),
        [
            ("2025-10-19".into(), 4, false),
            ("2025-10-20".into(), 5, true),
            ("2026-11-22".into(), 6, false),
        ]
    );
}

#[test]
fn the_sweep_deletes_at_most_10000_old_log_days_at_a_time() {
    let c = memory();
    let last = day("2025-10-19");
    let old: Vec<Row> = (0..5001)
        .flat_map(|i| {
            let d = last.checked_sub(i.days()).unwrap();
            [1, 2].map(|project| Row {
                day: d,
                project,
                count: Count::new(1, 1),
            })
        })
        .collect();
    write(&c, &rows(old)).unwrap();
    c.execute("UPDATE log_days SET cut=1", []).unwrap();
    assert_eq!(number(&c, "SELECT count(*) FROM log_days"), 10_002);
    prune(&c, NOV_23).unwrap();
    assert_eq!(number(&c, "SELECT count(*) FROM log_days"), 2);
    prune(&c, NOV_23).unwrap();
    assert_eq!(number(&c, "SELECT count(*) FROM log_days"), 0);
}

#[test]
fn a_sweep_job_samples_and_prunes() {
    let mut c = memory();
    write(&c, &rows(vec![row("2025-10-19", 1, 1, 1)])).unwrap();
    cut(&c, &["2025-10-19"]);
    let sweep = store::Write {
        job: store::Job::Sweep {
            at: NOV_23,
            error_days: crate::retention::Days::new(30).unwrap().into(),
        },
        done: tokio::sync::oneshot::channel().0,
    };
    assert_eq!(store::write_batch(&mut c, &[sweep]), [Ok(())]);
    assert_eq!(number(&c, "SELECT count(*) FROM log_days"), 0);
    assert_eq!(number(&c, "SELECT count(*) FROM store_days"), 1);
}

#[test]
fn a_failed_sample_fails_neither_the_sweep_nor_its_batch() {
    let mut c = memory();
    write(&c, &rows(vec![row("2025-10-19", 1, 1, 1)])).unwrap();
    cut(&c, &["2025-10-19"]);
    c.execute_batch("DROP INDEX issues_status_sorts").unwrap();
    let batch = [
        store::Job::Sweep {
            at: NOV_23,
            error_days: crate::retention::Days::new(30).unwrap().into(),
        },
        store::Job::First {
            what: crate::firsts::First::Log,
            at: NOV_23,
        },
    ]
    .map(|job| store::Write {
        job,
        done: tokio::sync::oneshot::channel().0,
    });
    assert_eq!(store::write_batch(&mut c, &batch), [Ok(()), Ok(())]);
    assert_eq!(number(&c, "SELECT count(*) FROM firsts"), 1);
    assert_eq!(number(&c, "SELECT count(*) FROM store_days"), 0);
    assert_eq!(
        number(&c, "SELECT count(*) FROM log_days"),
        1,
        "the prune is rolled back with the sample"
    );
}

#[test]
fn the_migration_adds_both_tables_to_a_store_of_version_19() {
    let mut c = memory();
    write(&c, &rows(vec![row("2026-11-23", 1, 1, 1)])).unwrap();
    c.execute_batch(&format!(
        "{rules} {hourly} {days} {maintenance} {domain} {dns} {tcp} {cert} {http} {status} {traces} {removal} {cap} {confirm} {} {} {} {} {} {} {} {} {UNDO} PRAGMA user_version=19;",
        crate::accounts::sso::UNDO,
        crate::ledger::UNDO,
        crate::tokens::UNDO,
        crate::quota::UNDO,
        crate::drops::UNDO,
        crate::usage::savings::UNDO,
        crate::self_report::own::UNDO,
        crate::vercel::UNDO,
        tcp = crate::monitor::tcp_store::UNDO,
        dns = crate::monitor::dns_store::UNDO,
        rules = crate::alert::tracker::undo_through_rules(),
        hourly = crate::compare::rollup::UNDO,
        days = crate::issues::days::UNDO,
        maintenance = crate::monitor::maintenance_store::UNDO,
        domain = crate::monitor::domain_store::UNDO,
        cert = crate::monitor::cert_store::UNDO,
        http = crate::monitor::http_store::UNDO,
        status = crate::status::UNDO,
        traces = crate::traces::UNDO,
        removal = removal::UNDO,
        cap = store::new_issues::UNDO,
        confirm = crate::alert::confirm::UNDO
    ))
    .unwrap();
    let tables = "SELECT count(*) FROM sqlite_master WHERE name IN ('log_days', 'store_days')";
    assert_eq!(number(&c, tables), 0);
    store::init(&mut c).unwrap();
    assert_eq!(number(&c, tables), 2);
    assert_eq!(number(&c, "SELECT count(*) FROM log_days"), 0);
    assert_eq!(
        number(&c, "PRAGMA user_version"),
        i64::from(store::SCHEMA_VERSION)
    );
}

/// The next job the flush puts in `inbox`, within 10 s, so a flush that
/// never sends it fails the test instead of hanging it.
async fn next(inbox: &crossbeam_channel::Receiver<store::Write>) -> store::Write {
    let wait = async {
        loop {
            if let Ok(write) = inbox.try_recv() {
                return write;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("the flush sends the next job within 10 s")
}

#[tokio::test]
async fn stored_logs_go_after_the_counts_and_come_back_when_the_writer_fails() {
    let (sender, inbox) = crossbeam_channel::bounded(1);
    let counter = crate::usage::Counter::default();
    counter.add(1, crate::usage::Signal::Logs, Count::new(1, 10));
    let stored = LogDays::new(1_795_392_000_000);
    let flush = tokio::spawn({
        let (counter, stored) = (counter.clone(), stored.clone());
        async move { crate::usage::flush(&counter, &stored.into(), &sender).await }
    });
    let write = next(&inbox).await;
    assert!(matches!(&write.job, store::Job::Usage(rows) if rows.len() == 1));
    write.done.send(Ok(())).unwrap();
    let write = next(&inbox).await;
    let store::Job::LogDays(sent) = &write.job else {
        panic!("a log_days job");
    };
    let sent = sent.clone();
    assert_eq!(sent.start, Some(1_795_392_000_000));
    write.done.send(Err("disk I/O error".into())).unwrap();
    let refused = flush.await.unwrap().unwrap_err();
    assert_eq!(refused.to_string(), "disk I/O error");
    assert_eq!(stored.take(), sent, "put back for the next flush");
}

#[tokio::test]
async fn a_stopped_flusher_waits_for_the_job_it_sent_and_puts_a_failed_one_back() {
    let (sender, inbox) = crossbeam_channel::bounded(1);
    let stored = LogDays::new(NOV_23);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(crate::usage::flush_every(
        crate::usage::Counter::default(),
        stored.clone().into(),
        sender,
        std::time::Duration::from_secs(3600),
        stopped,
    ));
    let write = next(&inbox).await;
    let store::Job::LogDays(sent) = &write.job else {
        panic!("a log_days job");
    };
    let sent = sent.clone();
    drop(stop);
    tokio::task::yield_now().await;
    write
        .done
        .send(Err("disk I/O error".into()))
        .expect("a stopped flusher still waits for the answer");
    task.await.unwrap();
    assert_eq!(stored.take(), sent, "put back for the last flush");
}

#[test]
fn since_reads_from_its_first_day_on() {
    let c = memory();
    let flush = rows(vec![
        row("2026-11-20", 1, 1, 10),
        row("2026-11-21", 2, 1, 20),
        row("2026-11-22", 1, 1, 30),
    ]);
    write(&c, &flush).unwrap();
    assert_eq!(
        since(&c, day("2026-11-21")).unwrap(),
        [
            (day("2026-11-21"), 2, 20, false),
            (day("2026-11-22"), 1, 30, false),
        ]
    );
}

#[test]
fn metric_days_are_pruned_after_400_days_once_cut() {
    let c = memory();
    c.execute_batch(
        "INSERT INTO metric_days(day, project_id, series, cut) VALUES ('2025-10-19', 1, 3, 1);
         INSERT INTO metric_days(day, project_id, series, cut) VALUES ('2025-10-19', 2, 3, 0);
         INSERT INTO metric_days(day, project_id, series, cut) VALUES ('2025-10-20', 1, 3, 1);",
    )
    .unwrap();
    prune(&c, NOV_23).unwrap();
    let left = "SELECT group_concat(day || ':' || project_id) FROM metric_days";
    let left: String = c.query_row(left, [], |r| r.get(0)).unwrap();
    assert_eq!(left, "2025-10-19:2,2025-10-20:1");
}

/// A flush of metric marks that holds only `marks`.
fn marks(marks: Vec<Mark>) -> Flush {
    Flush {
        start: None,
        drops: Vec::new(),
        segments: vec![Segment {
            rows: Vec::new(),
            marks,
        }],
    }
}

#[test]
fn a_metric_pass_cuts_the_days_of_the_projects_it_vouches_for_once() {
    let c = memory();
    removal::remove(&c, 2, "shop", NOV_23 - 5 * DAY_MS)
        .unwrap()
        .unwrap();
    c.execute(
        "INSERT INTO metric_days(day, project_id, refused) VALUES ('2026-11-17', 2, 4)",
        [],
    )
    .unwrap();
    let cut = "SELECT cut FROM metric_days WHERE project_id=2";
    let pass = marks(vec![Mark::Pass(day("2026-11-23"))]);
    write_metrics(&c, &pass).unwrap();
    assert_eq!(number(&c, cut), 1);
    // A pass that vouches for nobody new runs no update: it would scan
    // the table every minute.
    c.execute("UPDATE metric_days SET cut=0", []).unwrap();
    write_metrics(&c, &pass).unwrap();
    assert_eq!(number(&c, cut), 0);
}
