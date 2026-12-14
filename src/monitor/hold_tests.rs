//! Holding the `monitor.down` of an incident that opens in a maintenance
//! window and releasing it in the sweep, at literal times.

use super::checkin_store_tests::{memory, ms};
use super::edit::{Edit, edit};
use super::hold::{DUE, MOVED};
use super::maintenance::Scope;
use super::maintenance_store::{self as windows, Change, NewWindow};
use super::maintenance_store_tests::{HOUR, NOW, every, monitor, number, once, rows};
use super::{CheckUrl, Outcome, Reason, store};
use crate::alert::{self, Destination};
use rusqlite::{Connection, params_from_iter, types::Null};
use std::time::Duration;

/// Project 1 with a webhook channel, and its HTTP monitor `API`.
pub(super) fn shop() -> (Connection, i64) {
    let c = memory();
    let hook = Destination::Webhook(CheckUrl::parse("https://hooks.example/x").unwrap());
    alert::store::add(&c, Some(1), &hook, false, 0).unwrap();
    let api = monitor(&c, 1, "API");
    (c, api)
}

/// Adds `w` at [`NOW`] and returns its id.
pub(super) fn window(c: &Connection, w: &NewWindow) -> i64 {
    windows::add(c, ms(NOW), w).unwrap().unwrap()
}

/// The one-off window from 02:00 to 04:00 on 13 December over project 1.
pub(super) fn night(c: &Connection) -> i64 {
    let w = once(
        Scope::Project(1),
        "2026-12-13T02:00:00Z",
        "2026-12-13T04:00:00Z",
    );
    window(c, &w)
}

/// Fails the check of `monitor` a minute before `at` and at `at`, so its
/// incident opens at `at`.
pub(super) fn down(c: &Connection, monitor: i64, at: &str) {
    for t in [ms(at) - 60_000, ms(at)] {
        let failed = Outcome::Down(Reason::Status(503));
        assert!(store::record(c, monitor, t, failed, Some(503), Some(40)).unwrap());
    }
}

pub(super) fn up(c: &Connection, monitor: i64, at: &str) {
    assert!(store::record(c, monitor, ms(at), Outcome::Up, Some(200), Some(40)).unwrap());
}

pub(super) fn sweep(c: &Connection, at: &str) {
    store::sweep(c, ms(at)).unwrap();
}

/// The type of every queued notice, oldest first.
pub(super) fn types(c: &Connection) -> Vec<String> {
    rows(c, "SELECT type FROM notifications ORDER BY id")
}

/// The payload of every queued notice, oldest first.
pub(super) fn sent(c: &Connection) -> Vec<String> {
    rows(c, "SELECT payload FROM notifications ORDER BY id")
}

/// `held_by` and `held_until` of incident 1.
pub(super) fn held(c: &Connection) -> (Option<i64>, Option<i64>) {
    c.query_row(
        "SELECT held_by,held_until FROM incidents WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// The webhook body of the `monitor.down` of incident 1 of `API`, released
/// by window `by` at `at`.
pub(super) fn released(id: i64, at: &str, by: i64, started_at: &str) -> String {
    format!(
        r#"{{"id":{id},"type":"monitor.down","project":"shop","at":"{at}","monitor":{{"id":1,"name":"API"}},"incident":{{"id":1,"reason":"HTTP 503","held_by":{by},"started_at":"{started_at}"}}}}"#
    )
}

#[test]
fn an_incident_that_opens_in_a_window_is_held_until_its_end() {
    let (c, api) = shop();
    night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    assert_eq!(sent(&c), Vec::<String>::new());
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T04:00:00Z"))));
}

#[test]
fn an_incident_closed_while_held_sends_nothing_ever() {
    let (c, api) = shop();
    night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    up(&c, api, "2026-12-13T03:59:59.999Z");
    sweep(&c, "2026-12-13T04:00:00Z");
    assert_eq!(sent(&c), Vec::<String>::new());
    assert_eq!(held(&c), (Some(1), None));
}

#[test]
fn a_held_alert_goes_out_once_at_the_first_sweep_after_the_window_ends() {
    let (c, api) = shop();
    night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    sweep(&c, "2026-12-13T03:59:59.999Z");
    assert_eq!(sent(&c), Vec::<String>::new());
    sweep(&c, "2026-12-13T04:00:00Z");
    sweep(&c, "2026-12-13T04:00:10Z");
    let down = released(1, "2026-12-13T04:00:00Z", 1, "2026-12-13T02:10:00Z");
    assert_eq!(sent(&c), [down]);
    assert_eq!(held(&c), (Some(1), None));
    up(&c, api, "2026-12-13T04:30:00Z");
    assert_eq!(
        sent(&c)[1],
        r#"{"id":2,"type":"monitor.up","project":"shop","at":"2026-12-13T04:30:00Z","monitor":{"id":1,"name":"API"},"incident":{"id":1,"reason":"HTTP 503"}}"#
    );
}

#[test]
fn an_incident_closed_after_its_hold_ended_but_before_the_sweep_sends_down_then_up() {
    let (c, api) = shop();
    night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    up(&c, api, "2026-12-13T04:00:00Z");
    sweep(&c, "2026-12-13T04:00:05Z");
    assert_eq!(
        sent(&c),
        [
            released(1, "2026-12-13T04:00:00Z", 1, "2026-12-13T02:10:00Z"),
            r#"{"id":2,"type":"monitor.up","project":"shop","at":"2026-12-13T04:00:00Z","monitor":{"id":1,"name":"API"},"incident":{"id":1,"reason":"HTTP 503"}}"#.to_owned(),
        ]
    );
    assert_eq!(held(&c), (Some(1), None));
}

#[test]
fn an_incident_opened_before_the_window_still_gets_its_monitor_up() {
    let (c, api) = shop();
    night(&c);
    down(&c, api, "2026-12-13T01:59:59.999Z");
    up(&c, api, "2026-12-13T02:30:00Z");
    assert_eq!(types(&c), ["monitor.down", "monitor.up"]);
    assert_eq!(held(&c), (None, None));
}

#[test]
fn a_sweep_after_the_next_run_began_still_releases() {
    let (c, api) = shop();
    window(&c, &every(Scope::Project(1), "0 2 * * *", "UTC", HOUR));
    down(&c, api, "2026-12-13T02:10:00Z");
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T03:00:00Z"))));
    sweep(&c, "2026-12-14T02:30:00Z");
    let down = released(1, "2026-12-14T02:30:00Z", 1, "2026-12-13T02:10:00Z");
    assert_eq!(sent(&c), [down]);
}

#[test]
fn two_overlapping_windows_hold_to_the_later_end() {
    let (c, api) = shop();
    night(&c);
    let later = once(
        Scope::Monitors(vec![api]),
        "2026-12-13T03:00:00Z",
        "2026-12-13T05:00:00Z",
    );
    window(&c, &later);
    down(&c, api, "2026-12-13T03:10:00Z");
    assert_eq!(held(&c), (Some(2), Some(ms("2026-12-13T05:00:00Z"))));
    sweep(&c, "2026-12-13T04:00:00Z");
    assert_eq!(sent(&c), Vec::<String>::new());
    sweep(&c, "2026-12-13T05:00:00Z");
    let down = released(1, "2026-12-13T05:00:00Z", 2, "2026-12-13T03:10:00Z");
    assert_eq!(sent(&c), [down]);
}

#[test]
fn a_recurring_run_that_overlaps_the_next_on_a_dst_night_holds_to_the_later_end() {
    // 01:00 CET and 03:00 CEST on 28 March 2027 are an hour apart, so the
    // 90-minute runs from 00:00Z and 01:00Z are one hold until 02:30Z.
    let (c, api) = shop();
    let length = Duration::from_mins(90);
    window(
        &c,
        &every(Scope::Project(1), "0 1,3 * * *", "Europe/Prague", length),
    );
    down(&c, api, "2027-03-28T00:20:00Z");
    assert_eq!(held(&c), (Some(1), Some(ms("2027-03-28T02:30:00Z"))));
    sweep(&c, "2027-03-28T01:30:00Z");
    assert_eq!(sent(&c), Vec::<String>::new());
    sweep(&c, "2027-03-28T02:30:00Z");
    let down = released(1, "2027-03-28T02:30:00Z", 1, "2027-03-28T00:20:00Z");
    assert_eq!(sent(&c), [down]);
}

#[test]
fn removing_a_window_releases_what_it_holds_at_the_next_sweep() {
    let (c, api) = shop();
    let id = night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    assert_eq!(
        windows::remove(&c, ms("2026-12-13T02:30:00Z"), id).unwrap(),
        Ok(())
    );
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T02:30:00Z"))));
    sweep(&c, "2026-12-13T02:30:10Z");
    let down = released(1, "2026-12-13T02:30:10Z", 1, "2026-12-13T02:10:00Z");
    assert_eq!(sent(&c), [down]);
}

#[test]
fn ending_a_window_releases_what_it_holds_at_the_next_sweep() {
    let (c, api) = shop();
    let id = night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    assert_eq!(
        windows::end(&c, ms("2026-12-13T02:30:00Z"), id).unwrap(),
        Ok(())
    );
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T02:30:00Z"))));
    sweep(&c, "2026-12-13T02:30:00Z");
    assert_eq!(types(&c), ["monitor.down"]);
}

#[test]
fn editing_a_one_off_window_moves_its_hold_to_the_new_end() {
    let (c, api) = shop();
    let id = night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    let later = Change::Until(ms("2026-12-13T05:00:00Z"));
    assert_eq!(
        windows::edit(&c, ms("2026-12-13T02:30:00Z"), id, later).unwrap(),
        Ok(())
    );
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T05:00:00Z"))));
    let shorter = Change::For(Duration::from_mins(45));
    assert_eq!(
        windows::edit(&c, ms("2026-12-13T02:30:00Z"), id, shorter).unwrap(),
        Ok(())
    );
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T02:45:00Z"))));
}

#[test]
fn editing_a_recurring_window_holds_to_the_end_of_the_run_in_progress_or_now() {
    let (c, api) = shop();
    let id = window(&c, &every(Scope::Project(1), "0 2 * * *", "UTC", HOUR));
    down(&c, api, "2026-12-13T02:10:00Z");
    let now = ms("2026-12-13T02:30:00Z");
    let longer = Change::For(Duration::from_hours(2));
    assert_eq!(windows::edit(&c, now, id, longer).unwrap(), Ok(()));
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T04:00:00Z"))));
    let over = Change::For(Duration::from_mins(20));
    assert_eq!(windows::edit(&c, now, id, over).unwrap(), Ok(()));
    assert_eq!(held(&c), (Some(1), Some(now)));
}

#[test]
fn an_edit_leaves_a_hold_that_already_ended_to_the_sweep() {
    let (c, api) = shop();
    let id = window(&c, &every(Scope::Project(1), "0 2 * * *", "UTC", HOUR));
    down(&c, api, "2026-12-13T02:10:00Z");
    // At 03:00 the hold has ended, though the longer run is still active.
    let longer = Change::For(Duration::from_hours(2));
    assert_eq!(
        windows::edit(&c, ms("2026-12-13T03:00:00Z"), id, longer).unwrap(),
        Ok(())
    );
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T03:00:00Z"))));
    let longer = Change::For(Duration::from_hours(3));
    assert_eq!(
        windows::edit(&c, ms("2026-12-14T02:30:00Z"), id, longer).unwrap(),
        Ok(())
    );
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T03:00:00Z"))));
}

#[test]
fn a_change_to_one_window_leaves_the_holds_of_another() {
    let (c, api) = shop();
    let id = night(&c);
    let other = monitor(&c, 1, "Web");
    let w = once(
        Scope::Monitors(vec![other]),
        "2026-12-13T02:00:00Z",
        "2026-12-13T05:00:00Z",
    );
    window(&c, &w);
    down(&c, api, "2026-12-13T02:10:00Z");
    down(&c, other, "2026-12-13T02:10:00Z");
    assert_eq!(
        windows::end(&c, ms("2026-12-13T02:30:00Z"), id).unwrap(),
        Ok(())
    );
    assert_eq!(
        number(&c, "SELECT held_until FROM incidents WHERE id=2"),
        ms("2026-12-13T05:00:00Z")
    );
}

#[test]
fn a_window_over_other_monitors_or_another_project_holds_nothing() {
    let (c, api) = shop();
    crate::store::create_project(&c, "blog").unwrap();
    let web = monitor(&c, 1, "Web");
    let (from, until) = ("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z");
    window(&c, &once(Scope::Monitors(vec![web]), from, until));
    window(&c, &once(Scope::Project(2), from, until));
    down(&c, api, "2026-12-13T02:10:00Z");
    assert_eq!(types(&c), ["monitor.down"]);
    assert_eq!(held(&c), (None, None));
}

#[test]
fn a_monitor_moved_out_of_the_window_s_project_is_released_to_its_new_project_at_the_next_sweep() {
    let (c, api) = shop();
    crate::store::create_project(&c, "blog").unwrap();
    let hook = Destination::Webhook(CheckUrl::parse("https://hooks.example/blog").unwrap());
    alert::store::add(&c, Some(2), &hook, false, 0).unwrap();
    night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    let to_blog = Edit {
        project: Some(2),
        ..Edit::default()
    };
    edit(&c, api, &to_blog, ms("2026-12-13T02:30:00Z")).unwrap();
    assert_eq!(sent(&c), Vec::<String>::new());
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T02:30:00Z"))));
    sweep(&c, "2026-12-13T02:30:10Z");
    assert_eq!(
        rows(&c, "SELECT channel_id||' '||payload FROM notifications"),
        [
            r#"2 {"id":1,"type":"monitor.down","project":"blog","at":"2026-12-13T02:30:10Z","monitor":{"id":1,"name":"API"},"incident":{"id":1,"reason":"HTTP 503","held_by":1,"started_at":"2026-12-13T02:10:00Z"}}"#
        ]
    );
}

#[test]
fn a_released_monitor_down_has_fixed_webhook_and_slack_bodies() {
    let (c, api) = shop();
    let slack = Destination::Slack(CheckUrl::parse("https://hooks.example/slack").unwrap());
    alert::store::add(&c, Some(1), &slack, false, 0).unwrap();
    night(&c);
    down(&c, api, "2026-12-13T02:14:00Z");
    sweep(&c, "2026-12-13T04:00:00Z");
    assert_eq!(
        sent(&c),
        [
            released(1, "2026-12-13T04:00:00Z", 1, "2026-12-13T02:14:00Z"),
            r#"{"text":"[shop] API is down: HTTP 503 (since 02:14 UTC, held by maintenance 1)","unfurl_links":false,"unfurl_media":false}"#.to_owned(),
        ]
    );
}

#[test]
fn a_sweep_releases_at_most_1000_holds_oldest_first() {
    // No channel, so no outbox limits what one sweep releases.
    let c = memory();
    let api = monitor(&c, 1, "API");
    c.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1001)
         INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until)
         SELECT {api},i,'HTTP 503',1,2002-i FROM n"
    ))
    .unwrap();
    store::sweep(&c, 5_000).unwrap();
    assert_eq!(
        rows(
            &c,
            "SELECT id||' '||held_until FROM incidents WHERE held_until IS NOT NULL"
        ),
        ["1 2001"]
    );
    store::sweep(&c, 5_000).unwrap();
    assert_eq!(
        number(
            &c,
            "SELECT count(*) FROM incidents WHERE held_until IS NOT NULL"
        ),
        0
    );
}

#[test]
fn the_release_and_a_moved_hold_find_their_incidents_through_the_hold_index() {
    let c = memory();
    for sql in [DUE, MOVED] {
        let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let unbound = params_from_iter(std::iter::repeat_n(Null, q.parameter_count()));
        let plan: Vec<String> = q
            .query_map(unbound, |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|l| l.contains("incidents_held")),
            "{plan:?} in {sql}"
        );
        assert!(
            !plan.iter().any(|l| l.starts_with("SCAN")),
            "{plan:?} in {sql}"
        );
    }
}
