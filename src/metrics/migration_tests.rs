use super::{MIGRATION, UNDO};
use crate::store;
use rusqlite::Connection;

const RULE: &str = "INSERT INTO drop_rules(project_id, position, live, by, pattern, level, message, keep_percent, created_at, changed_at) VALUES (1, ?1, 1, 'person', ?2, ?3, ?4, 0, 5, 5)";

fn number(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

type Rule = (i64, i64, Option<i64>, Option<i64>, Option<String>);

fn rules(c: &Connection) -> Vec<Rule> {
    c.prepare("SELECT id, position, pattern, level, message FROM drop_rules ORDER BY id")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A store of schema 47 with a project and three drop rules left of four,
/// so the sequence is past the highest id.
fn at_47() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    c.execute_batch(&format!("{UNDO} PRAGMA user_version=47;"))
        .unwrap();
    store::create_project(&c, "shop").unwrap();
    let none: Option<i64> = None;
    let text: Option<&str> = None;
    c.execute(RULE, rusqlite::params![1, 77, none, text])
        .unwrap();
    c.execute(RULE, rusqlite::params![2, none, 3, text])
        .unwrap();
    c.execute(RULE, rusqlite::params![3, none, none, "timed out"])
        .unwrap();
    c.execute(RULE, rusqlite::params![4, 78, none, text])
        .unwrap();
    c.execute("DELETE FROM drop_rules WHERE id=4", []).unwrap();
    c
}

#[test]
fn the_migration_from_schema_47_keeps_every_drop_rule_by_id() {
    let mut c = at_47();
    let before = rules(&c);
    store::init(&mut c).unwrap();
    assert_eq!(number(&c, "PRAGMA user_version"), 48);
    assert_eq!(rules(&c), before);
    assert_eq!(
        number(
            &c,
            "SELECT seq FROM sqlite_sequence WHERE name='drop_rules'"
        ),
        4
    );
    assert_eq!(
        number(
            &c,
            "SELECT count(*) FROM sqlite_sequence WHERE name LIKE 'drop_rules_%'"
        ),
        0
    );
    // A rule that names a metric takes the next id, not a removed one's.
    c.execute(
        "INSERT INTO drop_rules(project_id, position, live, by, metric, keep_percent, created_at, changed_at) VALUES (1, 4, 1, 'agent', 'http.server.duration', 0, 6, 6)",
        [],
    )
    .unwrap();
    assert_eq!(number(&c, "SELECT max(id) FROM drop_rules"), 5);
    // Exactly one of the four, and the same metric twice is one rule.
    let two = "INSERT INTO drop_rules(project_id, position, live, by, level, metric, keep_percent, created_at, changed_at) VALUES (1, 5, 1, 'agent', 3, 'x', 0, 6, 6)";
    assert!(c.execute(two, []).is_err());
    let again = "INSERT INTO drop_rules(project_id, position, live, by, metric, keep_percent, created_at, changed_at) VALUES (1, 5, 1, 'agent', 'http.server.duration', 0, 6, 6)";
    assert!(c.execute(again, []).is_err());
    let foreign = number(&c, "SELECT count(*) FROM pragma_foreign_key_check");
    assert_eq!(foreign, 0);
}

#[test]
fn the_migration_adds_empty_columns_and_tables() {
    let mut c = at_47();
    c.execute_batch("INSERT INTO removed_projects(id, slug, removed_at) VALUES (9, 'gone', 1);")
        .unwrap();
    store::init(&mut c).unwrap();
    let nulls = "SELECT count(*) FROM projects WHERE quota_metrics IS NULL AND spike_metrics IS NULL AND metric_series IS NULL AND metric_retention_days IS NULL";
    assert_eq!(number(&c, nulls), 1);
    assert_eq!(number(&c, "SELECT count(*) FROM metric_days"), 0);
    assert_eq!(
        number(&c, "SELECT metrics_cut FROM removed_projects WHERE id=9"),
        0
    );
    let reading = "SELECT count(*) FROM pragma_table_info('rule_firings') WHERE name='reading' AND type='REAL'";
    assert_eq!(number(&c, reading), 1);
    // A cap of the series outside 100 to 100,000 is refused.
    for bad in [99, 100_001] {
        let set = c.execute("UPDATE projects SET metric_series=?1", [bad]);
        assert!(set.is_err(), "{bad}");
    }
    c.execute("UPDATE projects SET metric_series=100000", [])
        .unwrap();
    c.execute(
        "INSERT INTO metric_days(day, project_id, series) VALUES ('2027-01-01', 1, 7)",
        [],
    )
    .unwrap();
    assert_eq!(number(&c, "SELECT points + refused FROM metric_days"), 0);
}

#[test]
fn the_migration_runs_again_after_its_undo() {
    let mut c = at_47();
    store::init(&mut c).unwrap();
    c.execute(
        "INSERT INTO drop_rules(project_id, position, live, by, metric, keep_percent, created_at, changed_at) VALUES (1, 4, 1, 'agent', 'jobs', 0, 6, 6)",
        [],
    )
    .unwrap();
    c.execute_batch(&format!("{UNDO} PRAGMA user_version=47;"))
        .unwrap();
    // The metric rule goes; the others and the sequence stay.
    assert_eq!(rules(&c).len(), 3);
    assert_eq!(
        number(
            &c,
            "SELECT seq FROM sqlite_sequence WHERE name='drop_rules'"
        ),
        5
    );
    store::init(&mut c).unwrap();
    assert_eq!(number(&c, "PRAGMA user_version"), 48);
    assert!(MIGRATION.contains("coalesce(metric,'')"));
}
