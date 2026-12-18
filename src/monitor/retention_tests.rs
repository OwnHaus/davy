use super::{NewMonitor, Target, checkin_store_tests::memory, retention, store};
use rusqlite::{Connection, params_from_iter, types::Null};
use std::time::Duration;

/// 31 days after the epoch, so rows at 0 are past the 30 days kept.
const NOW: i64 = 2_678_400_000;

/// 2,500 expired checks and resolved incidents, 10 recent checks and one
/// open incident. One of the expired checks is the monitor's last before
/// the oldest day whose checks are kept, which stays.
fn backlog() -> Connection {
    let c = memory();
    let heartbeat = Target::Heartbeat {
        grace: Duration::ZERO,
        slug: None,
    };
    let m = store::add(&c, 1, &NewMonitor::new("job", heartbeat, None).unwrap(), 0).unwrap();
    c.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2500)
         INSERT INTO checks(monitor_id,at,ok) SELECT {id},0,1 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2500)
         INSERT INTO incidents(monitor_id,started_at,resolved_at,reason) SELECT {id},0,1,'late' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10)
         INSERT INTO checks(monitor_id,at,ok) SELECT {id},{NOW}-i,1 FROM n;
         INSERT INTO incidents(monitor_id,started_at,reason) VALUES ({id},0,'late');",
        id = m.id
    ))
    .unwrap();
    c
}

fn left(c: &Connection) -> (i64, i64) {
    c.query_row(
        "SELECT (SELECT count(*) FROM checks),(SELECT count(*) FROM incidents)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

#[test]
fn a_sweep_with_time_left_deletes_every_expired_batch() {
    let c = backlog();
    retention::prune(&c, NOW, i64::MAX, Duration::from_hours(1)).unwrap();
    assert_eq!(left(&c), (11, 1));
}

#[test]
fn a_spent_budget_stops_after_one_batch_per_class() {
    let c = backlog();
    retention::prune(&c, NOW, i64::MAX, Duration::ZERO).unwrap();
    assert_eq!(left(&c), (1510, 1501));
    retention::prune(&c, NOW, i64::MAX, Duration::ZERO).unwrap();
    assert_eq!(left(&c), (510, 501));
}

#[test]
fn each_class_finds_the_rows_it_deletes_by_their_key() {
    let c = memory();
    let first: Vec<String> = retention::CLASSES
        .iter()
        .map(|(sql, ..)| {
            let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let unbound = params_from_iter(std::iter::repeat_n(Null, q.parameter_count()));
            q.query_row(unbound, |r| r.get::<_, String>(3)).unwrap()
        })
        .filter(|step| !step.starts_with("SEARCH "))
        .collect();
    assert_eq!(first, Vec::<String>::new());
}

#[test]
fn the_classes_of_two_column_keys_search_each_row_by_its_whole_key() {
    let c = memory();
    let first: Vec<String> = retention::CLASSES
        .iter()
        .filter(|(sql, ..)| sql.contains(") IN (SELECT * FROM ("))
        .map(|(sql, ..)| {
            let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let unbound = params_from_iter(std::iter::repeat_n(Null, q.parameter_count()));
            q.query_row(unbound, |r| r.get::<_, String>(3)).unwrap()
        })
        .collect();
    assert_eq!(
        first,
        [
            "SEARCH monitor_every USING PRIMARY KEY (monitor_id=? AND since=?)",
            "SEARCH status_daily USING PRIMARY KEY (monitor_id=? AND day=?)",
            "SEARCH status_component_daily USING PRIMARY KEY (component_id=? AND day=?)",
        ]
    );
}
