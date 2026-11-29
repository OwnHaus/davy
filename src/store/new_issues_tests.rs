use super::*;
use crate::store::{self, latest::Latest};
use serde_json::json;

/// 2026-11-25T10:00:00Z in milliseconds, the start of an hour.
const HOUR: i64 = 1_795_600_800_000;
const DAY_MS: i64 = 86_400_000;

fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "shop").unwrap();
    store::create_project(&c, "blog").unwrap();
    c
}

/// An event of the error `message`, received at `received_ms`. The event
/// says it happened long before, so only the time of receipt can put it
/// in its hour.
fn error(n: u32, message: &str, received_ms: i64) -> ErrorEvent {
    let mut e = ErrorEvent::parse(json!({
        "event_id": format!("{n:032x}"),
        "message": message,
    }))
    .unwrap();
    e.received_at = received_ms;
    e.timestamp = 0;
    e
}

fn send(c: &Connection, project: i64, e: &ErrorEvent, issues: &mut NewIssues) {
    let mut latest = Latest::default();
    store::add(c, project, e, &mut latest, issues).unwrap();
    latest.keep(c).unwrap();
}

fn number(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn capped(c: &Connection, project: i64) -> i64 {
    c.query_row(
        "SELECT coalesce(sum(quantity),0) FROM client_reports WHERE project_id=?1 AND reason='davy_issue_cap' AND category='error' AND day=?2",
        params![project, HOUR.div_euclid(DAY_MS) * DAY_MS],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn past_the_cap_a_new_error_is_counted_and_an_existing_issue_still_takes_events() {
    let c = memory();
    let mut issues = NewIssues::new(2);
    send(&c, 1, &error(1, "first", HOUR), &mut issues);
    send(&c, 1, &error(2, "second", HOUR + 1), &mut issues);
    send(&c, 1, &error(3, "third", HOUR + 2), &mut issues);
    send(&c, 1, &error(4, "fourth", HOUR + 3), &mut issues);
    send(&c, 1, &error(5, "first", HOUR + 4), &mut issues);
    assert_eq!(
        number(&c, "SELECT count(*) FROM issues WHERE project_id=1"),
        2
    );
    assert_eq!(
        number(&c, "SELECT event_count FROM issues WHERE title='first'"),
        2
    );
    assert_eq!(number(&c, "SELECT count(*) FROM events"), 3);
    assert_eq!(capped(&c, 1), 2);
    // Another project opens issues of its own.
    send(&c, 2, &error(6, "third", HOUR + 5), &mut issues);
    assert_eq!(
        number(&c, "SELECT count(*) FROM issues WHERE project_id=2"),
        1
    );
    assert_eq!(capped(&c, 2), 0);
}

#[test]
fn the_next_hour_of_receipt_opens_issues_again() {
    let c = memory();
    let mut issues = NewIssues::new(1);
    send(&c, 1, &error(1, "first", HOUR), &mut issues);
    send(&c, 1, &error(2, "second", HOUR + 3_599_999), &mut issues);
    send(&c, 1, &error(3, "second", HOUR + 3_600_000), &mut issues);
    assert_eq!(number(&c, "SELECT count(*) FROM issues"), 2);
    assert_eq!(capped(&c, 1), 1);
}

#[test]
fn an_issue_retention_emptied_does_not_start_again_past_the_cap() {
    let c = memory();
    let mut issues = NewIssues::new(1);
    send(&c, 1, &error(1, "first", HOUR - 3_600_000), &mut issues);
    // What the sweep leaves while user feedback still points at the issue.
    c.execute_batch("DELETE FROM events; UPDATE issues SET event_count=0;")
        .unwrap();
    send(&c, 1, &error(2, "second", HOUR), &mut issues);
    send(&c, 1, &error(3, "first", HOUR + 1), &mut issues);
    assert_eq!(
        number(&c, "SELECT event_count FROM issues WHERE title='first'"),
        0
    );
    assert_eq!(capped(&c, 1), 1);
}

#[test]
fn a_duplicate_event_takes_no_room() {
    let c = memory();
    let mut issues = NewIssues::new(1);
    let first = error(1, "first", HOUR);
    send(&c, 1, &first, &mut issues);
    send(&c, 1, &first, &mut issues);
    assert!(!issues.room(1, HOUR + 1));
    assert!(issues.room(1, HOUR + 3_600_000));
    assert_eq!(capped(&c, 1), 0);
}
