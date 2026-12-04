use super::*;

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
    assert_eq!(version, 33);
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
