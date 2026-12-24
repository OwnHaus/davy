use super::*;
use crate::{event::ErrorEvent, retention::Days, store};
use serde_json::json;
use std::{cell::Cell, time::Duration};

/// 2025-11-22 12:30 UTC, a Saturday.
const NOW: Timestamp = 1_763_814_600_000;
/// Its midnight, and the midnight 97 days before, 2025-08-17.
const TODAY: Timestamp = 1_763_769_600_000;
const FROM: Timestamp = 1_755_388_800_000;
const D: Timestamp = DAY_MS;

struct Store {
    c: Connection,
    ids: Cell<u32>,
}

impl Store {
    fn new() -> Self {
        let mut c = Connection::open_in_memory().unwrap();
        store::init(&mut c).unwrap();
        store::create_project(&c, "shop").unwrap();
        Self {
            c,
            ids: Cell::new(0),
        }
    }

    /// An event of the issue "boom" at `at`, received then, in `release`.
    fn add(&self, at: Timestamp, release: Option<&str>) {
        self.add_to("boom", at, release);
    }

    /// An event of the issue `message` at `at`, received then, in `release`.
    fn add_to(&self, message: &str, at: Timestamp, release: Option<&str>) {
        self.ids.set(self.ids.get() + 1);
        let raw = json!({ "message": message, "event_id": format!("{:032x}", self.ids.get()) });
        let e = ErrorEvent {
            timestamp: at,
            received_at: at,
            release: release.map(str::to_owned),
            ..ErrorEvent::parse(raw).unwrap()
        };
        store::insert(&self.c, 1, &e).unwrap();
    }

    fn days(&self, from: Timestamp) -> Vec<IssueDay> {
        days(&self.c, 1, from).unwrap()
    }

    /// The rows of issue 1.
    fn rows(&self) -> Vec<(i64, String, i64)> {
        self.rows_of(1)
    }

    fn rows_of(&self, issue: i64) -> Vec<(i64, String, i64)> {
        let mut q = self
            .c
            .prepare("SELECT day, release, count FROM issue_days WHERE issue_id=?1 ORDER BY day, release")
            .unwrap();
        q.query_map([issue], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
}

/// The days that hold events, as (cell, count, release).
fn busy(days: &[IssueDay]) -> Vec<(usize, u32, Option<&str>)> {
    days.iter()
        .enumerate()
        .filter(|(_, d)| **d != IssueDay::default())
        .map(|(i, d)| (i, d.count, d.release.as_deref()))
        .collect()
}

#[test]
fn the_calendar_starts_at_the_midnight_97_days_before_today() {
    for (now, from) in [
        (NOW, FROM),
        (TODAY, FROM),
        (TODAY - 1, FROM - D),
        (TODAY + D - 1, FROM),
        (0, -97 * D),
        (-1, -98 * D),
    ] {
        assert_eq!(days_from(now), from, "now {now}");
    }
}

#[test]
fn a_day_counts_its_events_from_midnight_to_midnight_utc() {
    let s = Store::new();
    for at in [
        FROM - 1,
        FROM,
        FROM + D - 1,
        FROM + D,
        TODAY,
        TODAY + D - 1,
        TODAY + D,
    ] {
        s.add(at, None);
    }
    let days = s.days(FROM);
    assert_eq!(days.len(), 98);
    assert_eq!(busy(&days), [(0, 2, None), (1, 1, None), (97, 2, None)]);
    // The day before and the day after are stored, just not shown.
    assert_eq!(
        s.rows(),
        [
            (FROM - D, String::new(), 1),
            (FROM, String::new(), 2),
            (FROM + D, String::new(), 1),
            (TODAY, String::new(), 2),
            (TODAY + D, String::new(), 1),
        ]
    );
}

#[test]
fn an_issue_without_events_in_the_window_has_98_empty_days() {
    let s = Store::new();
    s.add(FROM - 5 * D, Some("v1"));
    assert_eq!(s.days(FROM), vec![IssueDay::default(); 98]);
    s.add(TODAY, Some("v1"));
    assert_eq!(days(&s.c, 2, FROM).unwrap(), vec![IssueDay::default(); 98]);
}

/// The releases of a day's events, in the order they arrive, then the
/// count and the release the day names.
type Case<'a> = (&'a [Option<&'a str>], u32, Option<&'a str>);

#[test]
fn a_day_names_the_release_with_the_most_events_the_first_in_byte_order_among_equals() {
    let cases: [Case; 9] = [
        (&[None], 1, None),
        (&[Some("v1")], 1, Some("v1")),
        (&[Some("v2"), Some("v1"), Some("v2")], 3, Some("v2")),
        (&[Some("v9"), Some("v10")], 2, Some("v10")),
        (&[Some("v10"), Some("v9")], 2, Some("v10")),
        (&[Some("b"), Some("B")], 2, Some("B")),
        (&[None, None, None, Some("v1")], 4, Some("v1")),
        (&[Some(""), Some("")], 2, None),
        (&[Some(""), None, Some("v3")], 3, Some("v3")),
    ];
    for (releases, count, top) in cases {
        let s = Store::new();
        for release in releases {
            s.add(TODAY + 60_000, *release);
        }
        let days = s.days(FROM);
        assert_eq!(busy(&days), [(97, count, top)], "{releases:?}");
    }
}

#[test]
fn a_day_counts_past_the_largest_count_without_wrapping() {
    let s = Store::new();
    s.add(TODAY, Some("v1"));
    s.c.execute_batch(&format!(
        "UPDATE issue_days SET count=4294967295; INSERT INTO issue_days VALUES(1, {TODAY}, 'v2', 3);"
    ))
    .unwrap();
    assert_eq!(busy(&s.days(FROM)), [(97, u32::MAX, Some("v1"))]);
}

#[test]
fn rows_outside_the_98_days_are_ignored_whatever_their_key() {
    let s = Store::new();
    s.add(TODAY, None);
    // A day not on a midnight never comes from the triggers; it counts in
    // the day it falls in, and the day after the last one only once the
    // window moves.
    s.c.execute_batch(&format!(
        "INSERT INTO issue_days VALUES(1, {}, 'v1', 4), (1, {}, 'v1', 5), (1, {}, 'v1', 6);",
        TODAY + D / 2,
        FROM + 98 * D,
        FROM - D / 2
    ))
    .unwrap();
    assert_eq!(busy(&s.days(FROM)), [(97, 5, Some("v1"))]);
    assert_eq!(
        busy(&s.days(FROM + D)),
        [(96, 5, Some("v1")), (97, 5, Some("v1"))]
    );
}

#[test]
fn deleted_events_leave_the_count_and_a_day_at_zero_leaves_the_table() {
    let s = Store::new();
    s.add(FROM + 10 * D, Some("v1"));
    s.add(FROM + 10 * D + 1, Some("v1"));
    s.add(FROM + 10 * D + 2, Some("v2"));
    s.add(FROM + 20 * D, None);
    s.add(TODAY, Some("v2"));
    // Another issue's event of the same day and release keeps its count.
    s.add_to("crash", FROM + 10 * D + 3, Some("v2"));
    s.c.execute(
        "DELETE FROM events WHERE issue_id=1 AND timestamp IN (?1, ?2)",
        [FROM + 10 * D + 2, FROM + 20 * D],
    )
    .unwrap();
    assert_eq!(s.rows_of(2), [(FROM + 10 * D, "v2".to_owned(), 1)]);
    assert_eq!(
        s.rows(),
        [
            (FROM + 10 * D, "v1".to_owned(), 2),
            (TODAY, "v2".to_owned(), 1)
        ]
    );
    assert_eq!(
        busy(&s.days(FROM)),
        [(10, 2, Some("v1")), (97, 1, Some("v2"))]
    );
}

#[test]
fn retention_takes_its_events_out_of_the_days() {
    let s = Store::new();
    s.add(FROM + D, Some("v1"));
    s.add(FROM + 2 * D, Some("v1"));
    s.add(FROM + 2 * D, Some("v2"));
    s.add(TODAY, Some("v2"));
    // 90 days at NOW keep what arrived from 12:30 on the eighth day.
    let days = Days::new(90).unwrap();
    crate::retention::errors::sweep(&s.c, NOW, days.into(), Duration::from_secs(60)).unwrap();
    assert_eq!(busy(&s.days(FROM)), [(97, 1, Some("v2"))]);
    assert_eq!(s.rows(), [(TODAY, "v2".to_owned(), 1)]);
    assert_eq!(
        kept_from(FROM, days.cutoff_ms(NOW)),
        Some(FROM + 7 * D + 45_000_000)
    );
    // The last event takes the issue and its days with it.
    let all = Days::new(1).unwrap();
    crate::retention::errors::sweep(&s.c, NOW + 2 * D, all.into(), Duration::from_secs(60))
        .unwrap();
    assert_eq!(s.rows(), []);
    let issues: i64 =
        s.c.query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
            .unwrap();
    assert_eq!(issues, 0);
}

#[test]
fn retention_inside_the_window_says_where_the_data_begins() {
    for (cutoff, kept) in [
        (FROM - D, None),
        (FROM - 1, None),
        (FROM, None),
        (FROM + 1, Some(FROM + 1)),
        (TODAY, Some(TODAY)),
    ] {
        assert_eq!(kept_from(FROM, cutoff), kept, "cutoff {cutoff}");
    }
}

#[test]
fn the_migration_counts_the_events_stored_before_it() {
    let s = Store::new();
    s.add(FROM, Some("v1"));
    s.add(FROM + 1, Some("v1"));
    s.add(FROM + 2, None);
    s.add(TODAY, Some(""));
    let before = s.rows();
    let mut c = s.c;
    c.execute_batch(&format!(
        "{} {} {UNDO} PRAGMA user_version=40;",
        crate::alert::tracker::undo_through_rules(),
        crate::compare::rollup::UNDO
    ))
    .unwrap();
    // Events before 1970 still fall in the day they are in.
    c.execute(
        "INSERT INTO events(project_id, issue_id, event_id, timestamp, received_at, level) VALUES (1, 1, 'old', -1, -1, 'error')",
        [],
    )
    .unwrap();
    store::init(&mut c).unwrap();
    let s = Store {
        c,
        ids: Cell::new(9),
    };
    let mut after = before.clone();
    after.insert(0, (-D, String::new(), 1));
    assert_eq!(s.rows(), after);
    assert_eq!(
        before,
        [
            (FROM, String::new(), 1),
            (FROM, "v1".to_owned(), 2),
            (TODAY, String::new(), 1)
        ]
    );
    // And the triggers are back, with the days before 1970 too.
    s.add(TODAY + 1, None);
    s.add(-D, None);
    s.add(-1, None);
    s.c.execute("DELETE FROM events WHERE event_id='old'", [])
        .unwrap();
    assert_eq!(
        s.rows(),
        [
            (-D, String::new(), 2),
            (FROM, String::new(), 1),
            (FROM, "v1".to_owned(), 2),
            (TODAY, String::new(), 2)
        ]
    );
}

#[test]
fn an_event_moved_to_another_issue_day_or_release_moves_its_count() {
    let s = Store::new();
    s.add(FROM, Some("v1"));
    s.add(FROM + 1, Some("v1"));
    s.add_to("crash", TODAY, None);
    s.c.execute_batch(&format!(
        "UPDATE events SET release='v2' WHERE timestamp={FROM};
         UPDATE events SET timestamp={TODAY} + 5 WHERE timestamp={FROM} + 1;
         UPDATE events SET issue_id=1 WHERE issue_id=2;
         UPDATE events SET payload=x'00', release=release;"
    ))
    .unwrap();
    assert_eq!(
        s.rows(),
        [
            (FROM, "v2".to_owned(), 1),
            (TODAY, String::new(), 1),
            (TODAY, "v1".to_owned(), 1)
        ]
    );
    assert_eq!(s.rows_of(2), []);
}

#[test]
fn retention_forgets_an_issue_whose_days_outlived_its_events() {
    let s = Store::new();
    s.add(FROM, Some("v1"));
    // A count no event backs, written past the triggers, must not keep the
    // issue alive.
    s.c.execute(
        "INSERT INTO issue_days VALUES(1, ?1, 'v9', 2)",
        [FROM + 3 * D],
    )
    .unwrap();
    let all = Days::new(1).unwrap();
    crate::retention::errors::sweep(&s.c, NOW, all.into(), Duration::from_secs(60)).unwrap();
    assert_eq!(s.rows(), []);
    let issues: i64 =
        s.c.query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
            .unwrap();
    assert_eq!(issues, 0);
}
