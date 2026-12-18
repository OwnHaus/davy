use super::*;

#[test]
fn only_the_writer_keeps_its_temporary_files_in_memory() {
    let root = crate::test_support::scratch("store-temp");
    let temp =
        |c: &Connection| -> i64 { c.query_row("PRAGMA temp_store", [], |r| r.get(0)).unwrap() };
    let writer = Writer::start(open(&root).unwrap(), 1).unwrap();
    assert_eq!(temp(&open(&root).unwrap()), 0);
    drop((writer.sender, writer.ui));
    assert_eq!(temp(&writer.thread.join().unwrap()), 2);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_store_that_a_newer_davy_migrated_is_refused_unchanged() {
    let root = crate::test_support::scratch("store-newer");
    let newer = i64::try_from(MIGRATIONS.len()).unwrap() + 1;
    let c = open(&root).unwrap();
    c.pragma_update(None, "user_version", newer).unwrap();
    drop(c);
    let refused = open(&root).unwrap_err().to_string();
    assert!(refused.contains("newer Davy"), "{refused}");
    assert!(refused.contains("restore the backup"), "{refused}");
    let c = Connection::open(root.join(DB_FILE)).unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, newer);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_upgrade_builds_the_issue_timestamp_index_in_its_migration() {
    let root = crate::test_support::scratch("store-issue-timestamp");
    // A store as version 15 left it, built from the migrations before, so
    // the migrations after 16 find what they expect.
    std::fs::create_dir_all(&root).unwrap();
    let c = Connection::open(root.join(DB_FILE)).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    for sql in &MIGRATIONS[..15] {
        c.execute_batch(sql).unwrap();
    }
    c.execute_batch("PRAGMA user_version=15;").unwrap();
    drop(c);
    let c = open(&root).unwrap();
    let built: i64 = c
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='events_issue_timestamp'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let latest = i64::try_from(MIGRATIONS.len()).unwrap();
    assert_eq!((built, version), (1, latest));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_upgrade_counts_every_channel_it_finds_as_confirmed() {
    let root = crate::test_support::scratch("store-confirmed");
    // A store as the version before confirmations left it, with an e-mail
    // channel its operator added, which already gets alerts.
    let before = MIGRATIONS
        .iter()
        .position(|m| *m == alert::confirm::MIGRATION)
        .unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let c = Connection::open(root.join(DB_FILE)).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    for sql in &MIGRATIONS[..before] {
        c.execute_batch(sql).unwrap();
    }
    c.pragma_update(None, "user_version", i64::try_from(before).unwrap())
        .unwrap();
    c.execute(
        "INSERT INTO channels(kind,url,created_at) VALUES ('email','mailto:ops@example.com',7)",
        [],
    )
    .unwrap();
    drop(c);
    let c = open(&root).unwrap();
    let channels = alert::store::list(&c).unwrap();
    assert!(channels[0].confirmed);
    let at: i64 = c
        .query_row("SELECT confirmed_at FROM channels", [], |r| r.get(0))
        .unwrap();
    assert_eq!(at, 7);
    std::fs::remove_dir_all(&root).unwrap();
}

/// The columns migration 33 gives `projects`, in order.
const TRACE_COLUMNS: &str =
    "SELECT trace_retention_days, traces_keep, quota_spans, spike_spans FROM projects WHERE id=?1";

#[test]
fn an_upgrade_to_traces_makes_a_removal_in_progress_wait_for_its_spans() {
    let root = crate::test_support::scratch("store-traces");
    // A store as version 32 left it, with a live project, a project being
    // removed, and an error event that carries a trace id.
    let before = MIGRATIONS
        .iter()
        .position(|m| *m == crate::traces::MIGRATION)
        .unwrap();
    assert_eq!(before, 32);
    std::fs::create_dir_all(&root).unwrap();
    let c = Connection::open(root.join(DB_FILE)).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    for sql in &MIGRATIONS[..before] {
        c.execute_batch(sql).unwrap();
    }
    c.execute_batch(
        "PRAGMA user_version=32;
         INSERT INTO projects(id,slug,public_key,created_at) VALUES (1,'web','k1',0),(2,'old','k2',0);
         INSERT INTO removed_projects(id, slug, removed_at) VALUES (2, 'old', 5);
         INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,level,status,first_seen,last_seen,event_count)
           VALUES (1,1,1,'f','t','error','unresolved',0,0,1);
         INSERT INTO events(project_id,issue_id,event_id,timestamp,received_at,level,trace_id)
           VALUES (1,1,'e1',0,0,'error','0af7651916cd43dd8448eb211c80319c');",
    )
    .unwrap();
    drop(c);
    let c = open(&root).unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 43);
    let cut: (i64, i64) = c
        .query_row(
            "SELECT logs_cut, traces_cut FROM removed_projects WHERE id=2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // A 0.5 server with `--unstable-traces` may hold spans of a removal in
    // progress, so it waits for a trace retention pass, as one made after
    // the upgrade does.
    assert_eq!(cut, (0, 0));
    c.execute_batch("INSERT INTO removed_projects(id, slug, removed_at) VALUES (1, 'web', 6);")
        .unwrap();
    let cut: i64 = c
        .query_row(
            "SELECT traces_cut FROM removed_projects WHERE id=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cut, 0);
    let unset: (Option<i64>, Option<f64>, Option<i64>, Option<i64>) = c
        .query_row(TRACE_COLUMNS, [1], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap();
    assert_eq!(unset, (None, None, None, None));
    let days: i64 = c
        .query_row("SELECT count(*) FROM trace_days", [], |r| r.get(0))
        .unwrap();
    assert_eq!(days, 0);
    // SQLite keeps the statement as written, whatever its version words a
    // query plan as.
    let index: String = c
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND tbl_name='events' AND name='events_trace'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        index,
        "CREATE INDEX events_trace ON events(trace_id) WHERE trace_id IS NOT NULL"
    );
    let found: String = c
        .query_row(
            "SELECT event_id FROM events WHERE trace_id='0af7651916cd43dd8448eb211c80319c'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(found, "e1");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_trace_settings_refuse_values_out_of_range() {
    let mut c = Connection::open_in_memory().unwrap();
    init(&mut c).unwrap();
    c.execute_batch("INSERT INTO projects(id,slug,public_key,created_at) VALUES (1,'web','k',0);")
        .unwrap();
    for set in [
        "trace_retention_days=0",
        "trace_retention_days=36501",
        "traces_keep=-0.1",
        "traces_keep=1.1",
        "quota_spans=-1",
        "spike_spans=-1",
    ] {
        let sql = format!("UPDATE projects SET {set} WHERE id=1");
        assert!(c.execute_batch(&sql).is_err(), "{set}");
    }
    c.execute_batch(
        "UPDATE projects SET trace_retention_days=36500, traces_keep=0, quota_spans=0, spike_spans=0 WHERE id=1",
    )
    .unwrap();
}

/// A store as version 33 left it: projects `web` and `api`, an HTTP
/// monitor and a heartbeat of `web`, an HTTP monitor of `api`, and a full
/// agent token.
fn at_traces(root: &Path) -> Connection {
    let before = MIGRATIONS
        .iter()
        .position(|m| *m == crate::status::MIGRATION)
        .unwrap();
    assert_eq!(before, 33);
    std::fs::create_dir_all(root).unwrap();
    let c = Connection::open(root.join(DB_FILE)).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    for sql in &MIGRATIONS[..before] {
        c.execute_batch(sql).unwrap();
    }
    c.execute_batch(
        "PRAGMA user_version=33;
         INSERT INTO projects(id,slug,public_key,created_at) VALUES (1,'web','k1',0),(2,'api','k2',0);
         INSERT INTO monitors(id, project_id, name, kind, url, expect, timeout_s, every_s, state, created_at)
           VALUES (1, 1, 'site', 'http', 'https://example.com', 'status', 5, 60, 'up', 0),
                  (3, 2, 'api', 'http', 'https://example.com/api', 'status', 5, 30, 'up', 0);
         INSERT INTO monitors(id, project_id, name, kind, every_s, state, created_at, heartbeat_token, due_at, last_check_at)
           VALUES (2, 1, 'cron', 'heartbeat', 300, 'up', 0, '0123456789abcdef0123456789abcdef', 1, 5);
         INSERT INTO monitors(id, project_id, name, kind, every_s, state, created_at, source, slug)
           VALUES (4, 2, 'nightly', 'heartbeat', 3600, 'pending', 0, 'sdk', 'nightly');
         INSERT INTO checks(monitor_id, at, ok) VALUES (1, 10, 1), (1, 20, 1), (3, 10, 1);
         INSERT INTO agent_tokens(name, hash, level, created_at, unlocked_at, unlocked_by)
           VALUES ('bot', x'01', 'full', 0, 1, 'cli');",
    )
    .unwrap();
    c
}

/// The number `sql` counts on `c`.
fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn the_upgrade_to_status_pages_keeps_each_interval_and_unlocks_no_token() {
    let root = crate::test_support::scratch("store-status");
    drop(at_traces(&root));
    let c = open(&root).unwrap();
    assert_eq!(count(&c, "PRAGMA user_version"), 43);
    let every: Vec<(i64, i64, i64)> = c
        .prepare("SELECT monitor_id, since, every_s FROM monitor_every ORDER BY monitor_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    // An SDK monitor (4) gets no interval row, as a new one gets none.
    assert_eq!(every, [(1, 0, 60), (2, 0, 300), (3, 0, 30)]);
    // The oldest check kept, or the last check when its rows expired.
    let first: Vec<(i64, Option<i64>)> = c
        .prepare("SELECT id, first_check_at FROM monitors ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        first,
        [(1, Some(10)), (2, Some(5)), (3, Some(10)), (4, None)]
    );
    let unlocked = "SELECT count(*) FROM agent_tokens WHERE publish_unlocked_at IS NOT NULL OR publish_unlocked_by IS NOT NULL";
    assert_eq!(count(&c, unlocked), 0);
    // A token unlocked for destructive changes keeps that unlock and gains
    // no publish.
    let bot = crate::tokens::one(&c, "bot").unwrap().unwrap();
    assert_eq!((bot.destructive, bot.publish), (true, false));
    // Only a full token takes the publish unlock.
    c.execute_batch("UPDATE agent_tokens SET publish_unlocked_at=5, publish_unlocked_by='cli'")
        .unwrap();
    assert!(
        c.execute_batch("UPDATE agent_tokens SET level='triage'")
            .is_err()
    );
    for table in [
        "status_pages",
        "status_components",
        "status_notices",
        "status_updates",
    ] {
        assert_eq!(count(&c, &format!("SELECT count(*) FROM {table}")), 0);
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn removing_a_project_takes_its_components_and_their_history_and_keeps_the_page() {
    let root = crate::test_support::scratch("store-status-removal");
    drop(at_traces(&root));
    let c = open(&root).unwrap();
    // A page with a component on the site of `web` (1) and one on the API
    // of `api` (2), each with its history, and an incident on both.
    c.execute_batch(
        "INSERT INTO status_pages(id, slug, title, feed_tag, created_at, changed_at) VALUES (1, 'acme', 'Acme', 'acme.com,2026-12-07', 0, 0);
         INSERT INTO status_components(id, page_id, monitor_id, name, position, history_from, created_at)
           VALUES (1, 1, 1, 'Website', 0, 0, 0), (2, 1, 3, 'API', 1, 0, 0);
         INSERT INTO status_daily VALUES (1, 20793, 0, 0), (1, 20794, 0, 60000), (3, 20794, 0, 0);
         INSERT INTO status_component_daily VALUES (1, 20794, 3600000, 0);
         INSERT INTO status_reroll VALUES (1, 20793);
         INSERT INTO status_notices(id, page_id, kind, title, impact, starts_at, published_at, created_at)
           VALUES (1, 1, 'incident', 'Slow pages', 'minor', 5, 5, 5);
         INSERT INTO status_notice_components VALUES (1, 1, 'degraded_performance'), (1, 2, 'partial_outage');
         INSERT INTO status_updates(id, notice_id, state, body, author_kind, author, created_at, published_at)
           VALUES (1, 1, 'investigating', 'Looking', 'cli', 'cli', 5, 5);
         INSERT INTO status_update_components VALUES (1, 1, 'major_outage');",
    )
    .unwrap();
    let now = crate::time::now_ms();
    crate::removal::remove(&c, 1, "web", now).unwrap().unwrap();
    // Each sweep removes at least one monitor, and `web` has two.
    for _ in 0..4 {
        crate::removal::sweep(&c, now).unwrap();
    }
    assert_eq!(
        count(&c, "SELECT count(*) FROM monitors WHERE project_id=1"),
        0
    );
    let left = |table: &str, column: &str| -> Vec<i64> {
        c.prepare(&format!("SELECT {column} FROM {table} ORDER BY 1"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(left("status_components", "id"), [2]);
    assert_eq!(left("status_daily", "monitor_id"), [3]);
    assert_eq!(
        left("status_component_daily", "component_id"),
        Vec::<i64>::new()
    );
    assert_eq!(left("status_reroll", "monitor_id"), Vec::<i64>::new());
    assert_eq!(left("monitor_every", "monitor_id"), [3]);
    assert_eq!(left("status_notice_components", "component_id"), [2]);
    assert_eq!(
        left("status_update_components", "component_id"),
        Vec::<i64>::new()
    );
    // The page belongs to the server, and the notice and its update stay
    // with the component left.
    assert_eq!(left("status_pages", "id"), [1]);
    assert_eq!(left("status_notices", "id"), [1]);
    assert_eq!(left("status_updates", "id"), [1]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_upgrade_to_http_requests_keeps_each_http_monitor_a_plain_get() {
    let root = crate::test_support::scratch("store-http");
    let before = MIGRATIONS
        .iter()
        .position(|m| *m == crate::monitor::http_store::MIGRATION)
        .unwrap();
    assert_eq!(before, 34);
    std::fs::create_dir_all(&root).unwrap();
    let c = Connection::open(root.join(DB_FILE)).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    for sql in &MIGRATIONS[..before] {
        c.execute_batch(sql).unwrap();
    }
    c.execute_batch(
        "PRAGMA user_version=34;
         INSERT INTO projects(id,slug,public_key,created_at) VALUES (1,'web','k1',0);
         INSERT INTO monitors(id, project_id, name, kind, url, expect, keyword, timeout_s, every_s, state, created_at)
           VALUES (1, 1, 'site', 'http', 'https://example.com/health', 'keyword', 'ok', 5, 60, 'up', 0);
         INSERT INTO monitors(id, project_id, name, kind, every_s, state, created_at, heartbeat_token)
           VALUES (2, 1, 'cron', 'heartbeat', 300, 'up', 0, '0123456789abcdef0123456789abcdef');",
    )
    .unwrap();
    drop(c);
    let c = open(&root).unwrap();
    assert_eq!(count(&c, "PRAGMA user_version"), 43);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM monitors WHERE method IS NULL AND headers IS NULL
             AND body IS NULL AND statuses IS NULL AND redirects IS NULL"
        ),
        2
    );
    assert_eq!(
        crate::monitor::http_store::read(&c, 1).unwrap(),
        Some(crate::monitor::http::HttpTarget::get(
            crate::monitor::CheckUrl::parse("https://example.com/health").unwrap(),
            crate::monitor::Expect::Keyword("ok".into()),
            std::time::Duration::from_secs(5),
        ))
    );
    assert_eq!(crate::monitor::http_store::read(&c, 2).unwrap(), None);
    drop(c);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_upgrade_to_certificates_turns_the_expiry_warning_on_for_each_http_monitor() {
    let root = crate::test_support::scratch("store-cert");
    let before = MIGRATIONS
        .iter()
        .position(|m| *m == crate::monitor::cert_store::MIGRATION)
        .unwrap();
    assert_eq!(before, 35);
    std::fs::create_dir_all(&root).unwrap();
    let c = Connection::open(root.join(DB_FILE)).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    for sql in &MIGRATIONS[..before] {
        c.execute_batch(sql).unwrap();
    }
    c.execute_batch(
        "PRAGMA user_version=35;
         INSERT INTO projects(id,slug,public_key,created_at) VALUES (1,'web','k1',0);
         INSERT INTO monitors(id, project_id, name, kind, url, expect, timeout_s, every_s, state, created_at)
           VALUES (1, 1, 'site', 'http', 'https://example.com/health', 'status', 5, 60, 'up', 0),
                  (2, 1, 'plain', 'http', 'http://example.com/', 'status', 5, 60, 'up', 0);
         INSERT INTO monitors(id, project_id, name, kind, every_s, state, created_at, heartbeat_token)
           VALUES (3, 1, 'cron', 'heartbeat', 300, 'up', 0, '0123456789abcdef0123456789abcdef');",
    )
    .unwrap();
    drop(c);
    let c = open(&root).unwrap();
    assert_eq!(count(&c, "PRAGMA user_version"), 43);
    let rows: Vec<(i64, Option<i64>)> = c
        .prepare("SELECT id,tls_expiry_s FROM monitors ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        [(1, Some(1_209_600)), (2, Some(1_209_600)), (3, None)]
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM monitors WHERE tls_host IS NULL
             AND tls_valid_from IS NULL AND tls_not_after IS NULL"
        ),
        3
    );
    assert_eq!(count(&c, "SELECT count(*) FROM expiry_warnings"), 0);
    drop(c);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_upgrade_to_tcp_checks_leaves_each_monitor_as_it_was() {
    let root = crate::test_support::scratch("store-tcp");
    let before = MIGRATIONS
        .iter()
        .position(|m| *m == crate::monitor::tcp_store::MIGRATION)
        .unwrap();
    assert_eq!(before, 36);
    std::fs::create_dir_all(&root).unwrap();
    let c = Connection::open(root.join(DB_FILE)).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    for sql in &MIGRATIONS[..before] {
        c.execute_batch(sql).unwrap();
    }
    c.execute_batch(
        "PRAGMA user_version=36;
         INSERT INTO projects(id,slug,public_key,created_at) VALUES (1,'web','k1',0);
         INSERT INTO monitors(id, project_id, name, kind, url, expect, timeout_s, every_s, state, created_at)
           VALUES (1, 1, 'site', 'http', 'https://example.com/health', 'status', 5, 60, 'up', 0);
         INSERT INTO monitors(id, project_id, name, kind, every_s, state, created_at, heartbeat_token)
           VALUES (2, 1, 'cron', 'heartbeat', 300, 'up', 0, '0123456789abcdef0123456789abcdef');",
    )
    .unwrap();
    drop(c);
    let c = open(&root).unwrap();
    assert_eq!(count(&c, "PRAGMA user_version"), 43);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM monitors WHERE host IS NULL AND port IS NULL AND tls IS NULL"
        ),
        2
    );
    assert_eq!(crate::monitor::tcp_store::read(&c, 1).unwrap(), None);
    assert!(crate::monitor::http_store::read(&c, 1).unwrap().is_some());
    drop(c);
    std::fs::remove_dir_all(&root).unwrap();
}
