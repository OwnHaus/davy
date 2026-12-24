use super::*;
use crate::{
    event::{ErrorEvent, Timestamp},
    retention::Days,
    store,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{cell::Cell, time::Duration};

/// 2025-11-22 12:30 UTC, and the start of its hour.
const NOW: Timestamp = 1_763_814_600_000;
const HOUR: Timestamp = 1_763_812_800_000;
const H: Timestamp = 3_600_000;
const D: Timestamp = 86_400_000;

/// A row of `event_hourly`: project, hour, release, environment, issue,
/// events and errors.
type Row = (i64, i64, String, String, i64, i64, i64);

struct Store {
    c: Connection,
    ids: Cell<u32>,
}

impl Store {
    /// A store with the projects `shop`, 1, and `api`, 2.
    fn new() -> Self {
        let mut c = Connection::open_in_memory().unwrap();
        store::init(&mut c).unwrap();
        for slug in ["shop", "api"] {
            store::create_project(&c, slug).unwrap();
        }
        Self {
            c,
            ids: Cell::new(0),
        }
    }

    /// Ingests the event `raw` of `project` at `at`, received then.
    fn add(&self, project: i64, at: Timestamp, mut raw: Value) {
        self.ids.set(self.ids.get() + 1);
        raw["event_id"] = json!(format!("{:032x}", self.ids.get()));
        let e = ErrorEvent {
            timestamp: at,
            received_at: at,
            ..ErrorEvent::parse(raw).unwrap()
        };
        store::insert(&self.c, project, &e).unwrap();
    }

    fn rows(&self) -> Vec<Row> {
        self.read("SELECT * FROM event_hourly ORDER BY 1, 2, 3, 4, 5")
    }

    /// What `event_hourly` should hold, counted over `events`.
    fn counted(&self) -> Vec<Row> {
        self.read(
            "SELECT project_id, timestamp - ((timestamp % 3600000) + 3600000) % 3600000,
                    coalesce(release, ''), coalesce(environment, ''), issue_id,
                    count(*), sum(level IN ('fatal', 'error'))
             FROM events GROUP BY 1, 2, 3, 4, 5 ORDER BY 1, 2, 3, 4, 5",
        )
    }

    fn read(&self, sql: &str) -> Vec<Row> {
        let mut q = self.c.prepare(sql).unwrap();
        q.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn number(&self, sql: &str) -> i64 {
        self.c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// The rows hold what `events` holds, and are `rows`.
    fn holds(&self, rows: &[Row]) {
        assert_eq!(self.rows(), self.counted());
        assert_eq!(self.rows(), rows);
    }
}

fn row(project: i64, hour: Timestamp, release: &str, environment: &str, issue: i64) -> Row {
    (
        project,
        hour,
        release.to_owned(),
        environment.to_owned(),
        issue,
        0,
        0,
    )
}

/// `row` with `events` and `errors`.
fn counts(r: Row, events: i64, errors: i64) -> Row {
    (r.0, r.1, r.2, r.3, r.4, events, errors)
}

/// Events of two releases and of none, an empty release and environment,
/// every level that counts as an error and two that do not, two issues of
/// `shop` and one of `api`.
fn seed(s: &Store) {
    let prod = |level: &str, release: &str| json!({"message": "boom", "level": level, "release": release, "environment": "prod"});
    s.add(1, NOW, prod("error", "v1"));
    s.add(1, NOW + 1, prod("fatal", "v1"));
    s.add(1, NOW + 2, prod("warning", "v2"));
    s.add(1, NOW + 3, json!({"message": "boom", "level": "error"}));
    s.add(
        1,
        NOW + 4,
        json!({"message": "boom", "level": "error", "release": "", "environment": ""}),
    );
    s.add(
        1,
        NOW + H,
        json!({"message": "crash", "level": "info", "release": "v1", "environment": "prod"}),
    );
    s.add(2, NOW, prod("error", "v1"));
}

/// What [`seed`] gives the table.
fn seeded() -> Vec<Row> {
    vec![
        counts(row(1, HOUR, "", "", 1), 2, 2),
        counts(row(1, HOUR, "v1", "prod", 1), 2, 2),
        counts(row(1, HOUR, "v2", "prod", 1), 1, 0),
        counts(row(1, HOUR + H, "v1", "prod", 2), 1, 0),
        counts(row(2, HOUR, "v1", "prod", 3), 1, 1),
    ]
}

#[test]
fn ingest_counts_each_event_by_hour_release_environment_and_issue() {
    let s = Store::new();
    seed(&s);
    s.holds(&seeded());
}

#[test]
fn the_migration_counts_the_events_stored_before_it() {
    let s = Store::new();
    seed(&s);
    let mut c = s.c;
    c.execute_batch(&format!(
        "{} {UNDO} PRAGMA user_version=41;",
        crate::alert::tracker::undo_through_rules()
    ))
    .unwrap();
    // An empty release and environment written as such, and an event
    // before 1970, which still falls in the hour it is in.
    c.execute_batch(&format!(
        "INSERT INTO events(project_id, issue_id, event_id, timestamp, received_at, level, release, environment)
           VALUES (1, 1, 'empty', {NOW} + 5, {NOW} + 5, 'warning', '', '');
         INSERT INTO events(project_id, issue_id, event_id, timestamp, received_at, level)
           VALUES (1, 1, 'old', -1, -1, 'error');"
    ))
    .unwrap();
    store::init(&mut c).unwrap();
    let s = Store {
        c,
        ids: Cell::new(9),
    };
    assert_eq!(s.number("PRAGMA user_version"), 45);
    let mut rows = seeded();
    rows[0] = counts(row(1, HOUR, "", "", 1), 3, 2);
    rows.insert(0, counts(row(1, -H, "", "", 1), 1, 1));
    s.holds(&rows);
    // And the triggers are back.
    s.add(2, NOW + 2 * H, json!({"message": "boom", "level": "fatal"}));
    s.c.execute("DELETE FROM events WHERE event_id='old'", [])
        .unwrap();
    rows.remove(0);
    rows.push(counts(row(2, HOUR + 2 * H, "", "", 3), 1, 1));
    s.holds(&rows);
}

#[test]
fn a_discarded_issue_counts_nothing() {
    let mut s = Store::new();
    let boom = json!({"message": "boom", "level": "error", "release": "v1"});
    s.add(1, NOW, boom.clone());
    crate::discard::set(&mut s.c, 1, false, NOW).unwrap();
    s.add(1, NOW + 1, boom.clone());
    s.add(1, NOW + H, boom);
    // The event stored before the mark stays, and counts.
    s.holds(&[counts(row(1, HOUR, "v1", "", 1), 1, 1)]);
    assert_eq!(s.number("SELECT count(*) FROM events"), 1);
}

#[test]
fn a_deleted_event_leaves_its_counts_and_a_row_at_zero_leaves_the_table() {
    let s = Store::new();
    seed(&s);
    s.c.execute_batch(&format!(
        "DELETE FROM events WHERE timestamp={NOW} + 1;
         DELETE FROM events WHERE timestamp={NOW} + 2;"
    ))
    .unwrap();
    let mut rows = seeded();
    rows[1] = counts(row(1, HOUR, "v1", "prod", 1), 1, 1);
    rows.remove(2);
    s.holds(&rows);
}

#[test]
fn an_event_moved_to_another_hour_release_environment_issue_or_level_moves_its_counts() {
    let s = Store::new();
    seed(&s);
    s.c.execute_batch(&format!(
        "UPDATE events SET release='v2' WHERE project_id=1 AND timestamp={NOW};
         UPDATE events SET environment=NULL, level='debug' WHERE timestamp={NOW} + 1;
         UPDATE events SET timestamp=timestamp + {H}, issue_id=2 WHERE timestamp={NOW} + 2;
         UPDATE events SET project_id=1, issue_id=1 WHERE project_id=2;"
    ))
    .unwrap();
    s.holds(&[
        counts(row(1, HOUR, "", "", 1), 2, 2),
        counts(row(1, HOUR, "v1", "", 1), 1, 0),
        counts(row(1, HOUR, "v1", "prod", 1), 1, 1),
        counts(row(1, HOUR, "v2", "prod", 1), 1, 1),
        counts(row(1, HOUR + H, "v1", "prod", 2), 1, 0),
        counts(row(1, HOUR + H, "v2", "prod", 2), 1, 0),
    ]);
}

#[test]
fn retention_takes_its_events_out_of_the_rollup() {
    let s = Store::new();
    seed(&s);
    let old = NOW - 100 * D;
    let boom = json!({"message": "boom", "level": "fatal", "release": "v1", "environment": "prod"});
    s.add(1, old, boom.clone());
    s.add(2, old + 1, boom);
    assert_eq!(s.rows().len(), 7);
    let days = Days::new(90).unwrap();
    crate::retention::errors::sweep(&s.c, NOW, days.into(), Duration::from_secs(60)).unwrap();
    s.holds(&seeded());
    // The last events take every row with them.
    let all = Days::new(1).unwrap();
    crate::retention::errors::sweep(&s.c, NOW + 2 * D, all.into(), Duration::from_secs(60))
        .unwrap();
    s.holds(&[]);
    assert_eq!(s.number("SELECT count(*) FROM issues"), 0);
}

#[test]
fn removing_a_project_takes_its_rows_and_leaves_the_others() {
    let s = Store::new();
    seed(&s);
    // A row the triggers did not write, which only the removal sweep finds.
    s.c.execute(
        "INSERT INTO event_hourly VALUES (1, 0, 'stray', '', 99, 1, 0)",
        [],
    )
    .unwrap();
    crate::removal::remove(&s.c, 1, "shop", NOW)
        .unwrap()
        .unwrap();
    let days = Days::new(90).unwrap();
    crate::retention::errors::sweep(&s.c, NOW, days.into(), Duration::from_secs(60)).unwrap();
    assert_eq!(
        s.rows(),
        [
            counts(row(1, 0, "stray", "", 99), 1, 0),
            counts(row(2, HOUR, "v1", "prod", 3), 1, 1),
        ]
    );
    crate::removal::sweep(&s.c, NOW).unwrap();
    s.holds(&[counts(row(2, HOUR, "v1", "prod", 3), 1, 1)]);
}
