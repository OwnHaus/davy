use super::*;
use crate::{
    removal::testing::{Server, ingest, pass, seed_row},
    retention::Days,
    store, time,
};
use rusqlite::{params_from_iter, types::Null};

/// A store with projects `shop` and `api`.
fn store() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    for slug in ["shop", "api"] {
        store::create_project(&c, slug).unwrap();
    }
    c
}

fn number(c: &Connection, sql: &str, id: i64) -> i64 {
    c.query_row(sql, [id], |r| r.get(0)).unwrap()
}

#[test]
fn every_statement_of_the_sweep_finds_its_rows_through_an_index() {
    let c = store();
    let mut scans = Vec::new();
    for sql in statements() {
        let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let unbound = params_from_iter(std::iter::repeat_n(Null, q.parameter_count()));
        let plan: Vec<String> = q
            .query_map(unbound, |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        // `days` is the walk over the days a table holds, a row per day,
        // `r` the projects being removed, and `CONSTANT ROW` the one row
        // of `SELECT EXISTS`, which reads no table.
        let scanned = plan.iter().filter(|line| {
            line.strip_prefix("SCAN ")
                .is_some_and(|t| !matches!(t.split(' ').next(), Some("days" | "r" | "CONSTANT")))
        });
        scans.extend(scanned.map(|line| format!("{line} in {sql}")));
    }
    assert_eq!(scans, Vec::<String>::new());
}

/// Rows the tests give a table, half a batch more than one.
const ROWS: i64 = BATCH + 500;

/// Gives project `id` [`ROWS`] rows in a table led by day, in one led by
/// project, of checks of one monitor and of notifications of one channel,
/// with the same keys as every other project's.
fn fill(c: &Connection, id: i64) {
    let n = format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{ROWS})");
    c.execute_batch(&format!(
        "{n} INSERT INTO release_users SELECT i%7, {id}, 'v1', 'prod', i, 0 FROM n;
         {n} INSERT INTO session_seen SELECT {id}, CAST(i AS BLOB), 0, i FROM n;
         INSERT INTO monitors(project_id, name, kind, every_s, state, created_at)
           VALUES ({id}, 'cron', 'heartbeat', 60, 'pending', 1);
         {n} INSERT INTO checks(monitor_id, at, ok) SELECT (SELECT max(id) FROM monitors), i, 1 FROM n;
         INSERT INTO channels(project_id, kind, url, created_at) VALUES ({id}, 'webhook', 'https://example.com', 1);
         {n} INSERT INTO notifications(channel_id, type, payload, created_at, next_at, sent_at)
           SELECT (SELECT max(id) FROM channels), 'issue', '{{}}', i, i, i FROM n;"
    ))
    .unwrap();
}

/// What [`fill`] gave project `id` that is left, and its row.
fn left(c: &Connection, id: i64) -> [i64; 7] {
    [
        "SELECT count(*) FROM release_users WHERE project_id=?1",
        "SELECT count(*) FROM session_seen WHERE project_id=?1",
        "SELECT count(*) FROM checks WHERE monitor_id IN (SELECT id FROM monitors WHERE project_id=?1)",
        "SELECT count(*) FROM notifications WHERE channel_id IN (SELECT id FROM channels WHERE project_id=?1)",
        "SELECT count(*) FROM monitors WHERE project_id=?1",
        "SELECT count(*) FROM channels WHERE project_id=?1",
        "SELECT count(*) FROM projects WHERE id=?1",
    ]
    .map(|sql| number(c, sql, id))
}

#[test]
fn a_project_bigger_than_a_batch_goes_over_several_sweeps() {
    let c = store();
    for id in [1, 2] {
        fill(&c, id);
    }
    super::super::remove(&c, 1, "shop", 1).unwrap().unwrap();
    assert_eq!(left(&c, 1), [1500, 1500, 1500, 1500, 1, 1, 1]);
    // A budget of 0 is one batch of each class, as a sweep past its
    // budget gives.
    finish(&c, 1, Duration::ZERO, 1).unwrap();
    assert_eq!(left(&c, 1), [500, 500, 500, 500, 1, 1, 1]);
    finish(&c, 1, Duration::ZERO, 1).unwrap();
    assert_eq!(left(&c, 1), [0, 0, 0, 0, 0, 0, 1]);
    // The row waits for a full log retention pass after the removal.
    assert!(!forget(&c, 1).unwrap());
    pass(&c, time::day_of(0).tomorrow().unwrap());
    assert!(forget(&c, 1).unwrap());
    assert_eq!(left(&c, 1), [0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(left(&c, 2), [1500, 1500, 1500, 1500, 1, 1, 1]);
}

#[test]
fn one_forget_deletes_one_project_row_at_most() {
    let c = store();
    store::create_project(&c, "web").unwrap();
    for (id, slug) in [(1, "shop"), (3, "web")] {
        super::super::remove(&c, id, slug, 1).unwrap().unwrap();
    }
    sweep(&c, 1).unwrap();
    pass(&c, time::day_of(0).tomorrow().unwrap());
    let rows = "SELECT count(*) FROM projects WHERE id<>?1";
    assert!(forget(&c, 1).unwrap());
    assert_eq!(number(&c, rows, 2), 1);
    assert!(forget(&c, 1).unwrap());
    assert_eq!(number(&c, rows, 2), 0);
    assert!(!forget(&c, 1).unwrap());
}

#[test]
fn a_full_log_pass_proves_only_the_removals_well_before_its_day() {
    let c = store();
    let midnight = time::midnight(time::day_of(0).tomorrow().unwrap()) / 1_000_000;
    let late = midnight - crate::removal::LATE_MS;
    super::super::remove(&c, 1, "shop", late - 1)
        .unwrap()
        .unwrap();
    super::super::remove(&c, 2, "api", late).unwrap().unwrap();
    pass(&c, time::day_of(0).tomorrow().unwrap());
    let cut = "SELECT logs_cut FROM removed_projects WHERE id=?1";
    assert_eq!((number(&c, cut, 1), number(&c, cut, 2)), (1, 0));
}

#[test]
fn a_failed_removal_sweep_rolls_back_alone_and_keeps_its_batch() {
    let mut c = store();
    for table in ["releases", "issue_caps"] {
        seed_row(&c, table, 1);
    }
    super::super::remove(&c, 1, "shop", 1).unwrap().unwrap();
    c.execute_batch(
        "CREATE TRIGGER broken BEFORE DELETE ON issue_caps BEGIN SELECT RAISE(ABORT, 'broken'); END;",
    )
    .unwrap();
    let error_days = Days::new(90).unwrap().into();
    let job = store::Job::Sweep {
        at: time::now_ms(),
        error_days,
    };
    let batch: Vec<_> = [ingest(2, &["refused"]), job]
        .into_iter()
        .map(|job| store::Write {
            job,
            done: tokio::sync::oneshot::channel().0,
        })
        .collect();
    let outcomes = store::write_batch(&mut c, &batch);
    assert_eq!(outcomes, [Ok(()), Ok(())]);
    let held = |t: &str| {
        number(
            &c,
            &format!("SELECT count(*) FROM {t} WHERE project_id=?1"),
            1,
        )
    };
    assert_eq!(
        number(&c, "SELECT count(*) FROM events WHERE project_id=?1", 2),
        1
    );
    // The batch of releases went back with the failed one.
    assert_eq!((held("releases"), held("issue_caps")), (1, 1));
    c.execute_batch("DROP TRIGGER broken").unwrap();
    sweep(&c, time::now_ms()).unwrap();
    assert_eq!((held("releases"), held("issue_caps")), (0, 0));
}

#[test]
fn the_same_keys_of_two_projects_are_told_apart() {
    let c = store();
    for id in [1, 2] {
        c.execute_batch(&format!(
            "INSERT INTO client_reports VALUES (5, {id}, 'davy_quota', 'error', 1);
             INSERT INTO release_users VALUES (5, {id}, 'v1', 'prod', 9, 0);
             INSERT INTO release_sessions VALUES ({id}, 5, 'v1', 'prod', 1, 0, 0, 0);
             INSERT INTO refused_requests VALUES (5, {id}, 'davy_quota', 1);"
        ))
        .unwrap();
    }
    super::super::remove(&c, 1, "shop", 1).unwrap().unwrap();
    sweep(&c, 1).unwrap();
    pass(&c, time::day_of(0).tomorrow().unwrap());
    forget(&c, 1).unwrap();
    let rows = |id| {
        [
            "client_reports",
            "release_users",
            "release_sessions",
            "refused_requests",
        ]
        .map(|t| {
            number(
                &c,
                &format!("SELECT count(*) FROM {t} WHERE project_id=?1"),
                id,
            )
        })
    };
    assert_eq!(rows(1), [0, 0, 0, 0]);
    assert_eq!(rows(2), [1, 1, 1, 1]);
    assert_eq!(
        number(&c, "SELECT count(*) FROM projects WHERE id=?1", 1),
        0
    );
}

#[test]
fn a_removal_takes_its_share_of_the_error_sweep_and_no_more() {
    let s = Server::new("removal-fair");
    s.ingest(1, &["timeout"; 250]);
    s.ingest(2, &["refused"; 3]);
    s.c.execute("UPDATE events SET received_at=1 WHERE project_id=2", [])
        .unwrap();
    let events = |id: i64| number(&s.c, "SELECT count(*) FROM events WHERE project_id=?1", id);
    assert_eq!((events(1), events(2)), (250, 3));
    super::super::remove(&s.c, 1, "shop", 1).unwrap().unwrap();
    let days = Days::new(90).unwrap().into();
    crate::retention::errors::sweep(&s.c, time::now_ms(), days, Duration::ZERO).unwrap();
    // One batch of each class: 200 events of the removal, and the expired
    // events of the live project in a batch of their own.
    assert_eq!((events(1), events(2)), (50, 0));
}

#[test]
fn an_issue_left_without_events_goes_with_its_daily_counts() {
    let c = store();
    seed_row(&c, "issues", 1);
    let issue = number(&c, "SELECT id FROM issues WHERE project_id=?1", 1);
    c.execute("INSERT INTO issue_days VALUES(?1, 0, 'v1', 2)", [issue])
        .unwrap();
    super::super::remove(&c, 1, "shop", 1).unwrap().unwrap();
    sweep(&c, 1).unwrap();
    assert_eq!(
        number(&c, "SELECT count(*) FROM issues WHERE project_id=?1", 1),
        0
    );
    assert_eq!(
        number(
            &c,
            "SELECT count(*) FROM issue_days WHERE issue_id=?1",
            issue
        ),
        0
    );
    let stuck: Option<String> = c
        .query_row("SELECT stuck FROM removed_projects WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(stuck, None);
}

/// A removed project's metric days wait for a full metric retention
/// pass, which cuts them all, the days with nothing on the disk too, so
/// the project is forgotten and no metric day of it is left.
#[test]
fn a_removed_project_leaves_no_metric_day() {
    let c = store();
    c.execute_batch(
        "INSERT INTO metric_days(day, project_id, series, cut) VALUES ('2026-11-30', 1, 3, 0);
         INSERT INTO metric_days(day, project_id, refused, cut) VALUES ('2026-12-01', 1, 9, 0);
         INSERT INTO metric_days(day, project_id, series, cut) VALUES ('2026-11-30', 2, 3, 0);",
    )
    .unwrap();
    super::super::remove(&c, 1, "shop", 1).unwrap().unwrap();
    let tomorrow = time::day_of(0).tomorrow().unwrap();
    crate::removal::testing::log_pass(&c, tomorrow);
    crate::removal::testing::trace_pass(&c, tomorrow);
    sweep(&c, 1).unwrap();
    assert!(!forget(&c, 1).unwrap());
    let days = "SELECT count(*) FROM metric_days WHERE project_id=?1";
    assert_eq!(number(&c, days, 1), 2);
    crate::removal::testing::metric_pass(&c, tomorrow);
    sweep(&c, 1).unwrap();
    assert!(forget(&c, 1).unwrap());
    assert_eq!((number(&c, days, 1), number(&c, days, 2)), (0, 1));
    assert_eq!(
        number(&c, "SELECT count(*) FROM projects WHERE id=?1", 1),
        0
    );
}
