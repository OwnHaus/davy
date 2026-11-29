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
