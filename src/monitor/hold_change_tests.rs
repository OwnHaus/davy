//! What a held alert does when its window or its monitor changes: a
//! recurring run ended, a window removed, a row that cannot be read, and a
//! monitor moved to another project, at literal times.

use super::CheckUrl;
use super::checkin_store_tests::ms;
use super::edit::{Edit, edit};
use super::hold_tests::{down, held, night, shop, sweep, window};
use super::maintenance::Scope;
use super::maintenance_store as windows;
use super::maintenance_store_tests::{HOUR, every, once, rows};
use crate::alert::{self, Destination};
use crate::self_report::{self, Sink};
use rusqlite::Connection;

/// Adds project `blog`, 2, with a webhook channel, 2.
fn blog(c: &Connection) {
    crate::store::create_project(c, "blog").unwrap();
    let hook = Destination::Webhook(CheckUrl::parse("https://hooks.example/blog").unwrap());
    alert::store::add(c, Some(2), &hook, false, 0).unwrap();
}

/// Moves monitor `id` to project 2 at `at`.
fn to_blog(c: &Connection, id: i64, at: &str) {
    let to = Edit {
        project: Some(2),
        ..Edit::default()
    };
    edit(c, id, &to, ms(at)).unwrap();
}

/// Each queued row as `channel type`, oldest first.
fn queued(c: &Connection) -> Vec<String> {
    rows(
        c,
        "SELECT channel_id||' '||type FROM notifications ORDER BY id",
    )
}

/// The warnings of component `monitor` that opening an incident of `api`
/// at `at` reports.
fn warned(c: &Connection, api: i64, at: &str) -> Vec<String> {
    let _lock = self_report::install_lock();
    let (sink, lines) = Sink::unlimited(64);
    let _installed = self_report::install(&sink);
    down(c, api, at);
    lines
        .try_iter()
        .filter(|l| l.component == "monitor" && l.message.contains("maintenance window"))
        .map(|l| l.message)
        .collect()
}

#[test]
fn ending_the_run_of_a_recurring_window_releases_what_it_holds_at_the_next_sweep() {
    let (c, api) = shop();
    let id = window(&c, &every(Scope::Project(1), "0 2 * * *", "UTC", HOUR));
    down(&c, api, "2026-12-13T02:10:00Z");
    assert_eq!(
        windows::end(&c, ms("2026-12-13T02:30:00Z"), id).unwrap(),
        Ok(())
    );
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T02:30:00Z"))));
}

#[test]
fn removing_a_window_of_listed_monitors_releases_what_it_holds() {
    let (c, api) = shop();
    let (from, until) = ("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z");
    let id = window(&c, &once(Scope::Monitors(vec![api]), from, until));
    down(&c, api, "2026-12-13T02:10:00Z");
    let now = ms("2026-12-13T02:30:00Z");
    assert_eq!(windows::remove(&c, now, id).unwrap(), Ok(()));
    assert_eq!(held(&c), (Some(1), Some(now)));
}

#[test]
fn removing_a_window_whose_row_cannot_be_read_releases_what_it_held() {
    let (c, api) = shop();
    let id = night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    c.execute("UPDATE maintenance SET note=char(9)", [])
        .unwrap();
    let now = ms("2026-12-13T02:30:00Z");
    assert_eq!(windows::remove(&c, now, id).unwrap(), Ok(()));
    assert_eq!(held(&c), (Some(1), Some(now)));
}

#[test]
fn a_window_row_of_the_wrong_type_holds_nothing_is_reported_and_can_be_removed() {
    let (c, api) = shop();
    let id = night(&c);
    c.execute("UPDATE maintenance SET ends_at='x'", []).unwrap();
    assert_eq!(
        warned(&c, api, "2026-12-13T02:10:00Z"),
        ["the stored maintenance window 1 cannot be read, so it holds no alert"]
    );
    assert_eq!(held(&c), (None, None));
    assert_eq!(queued(&c), ["1 monitor.down"]);
    let unreadable = "the stored maintenance window 1 cannot be read";
    assert_eq!(windows::window(&c, id).unwrap_err().to_string(), unreadable);
    let now = ms("2026-12-13T02:30:00Z");
    assert_eq!(windows::remove(&c, now, id).unwrap(), Ok(()));
    assert_eq!(windows::window(&c, id).unwrap(), None);
}

#[test]
fn a_one_off_window_of_the_project_that_has_ended_is_not_read_as_an_incident_opens() {
    let (c, api) = shop();
    let (from, until) = ("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z");
    window(&c, &once(Scope::Project(1), from, until));
    // A note no window may have, so reading the row would warn.
    c.execute("UPDATE maintenance SET note=char(9)", [])
        .unwrap();
    assert_eq!(warned(&c, api, until), Vec::<String>::new());
    assert_eq!(queued(&c), ["1 monitor.down"]);
}

#[test]
fn a_one_off_window_listing_the_monitor_that_has_ended_is_not_read_as_an_incident_opens() {
    let (c, api) = shop();
    let (from, until) = ("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z");
    window(&c, &once(Scope::Monitors(vec![api]), from, until));
    c.execute("UPDATE maintenance SET note=char(9)", [])
        .unwrap();
    assert_eq!(warned(&c, api, until), Vec::<String>::new());
    assert_eq!(queued(&c), ["1 monitor.down"]);
}

#[test]
fn a_monitor_moved_while_a_window_of_listed_monitors_holds_it_stays_held() {
    let (c, api) = shop();
    blog(&c);
    let (from, until) = ("2026-12-13T02:00:00Z", "2026-12-13T05:00:00Z");
    window(&c, &once(Scope::Monitors(vec![api]), from, until));
    down(&c, api, "2026-12-13T02:10:00Z");
    to_blog(&c, api, "2026-12-13T02:30:00Z");
    assert_eq!(held(&c), (Some(1), Some(ms(until))));
    assert_eq!(queued(&c), Vec::<String>::new());
}

#[test]
fn a_monitor_moved_into_a_project_in_maintenance_is_held_by_its_window() {
    let (c, api) = shop();
    blog(&c);
    night(&c);
    let (from, until) = ("2026-12-13T02:00:00Z", "2026-12-13T06:00:00Z");
    window(&c, &once(Scope::Project(2), from, until));
    down(&c, api, "2026-12-13T02:10:00Z");
    to_blog(&c, api, "2026-12-13T02:30:00Z");
    assert_eq!(held(&c), (Some(2), Some(ms(until))));
}

#[test]
fn a_monitor_moved_after_its_hold_ended_keeps_it_for_the_sweep() {
    let (c, api) = shop();
    blog(&c);
    night(&c);
    let (from, until) = ("2026-12-13T02:00:00Z", "2026-12-13T06:00:00Z");
    window(&c, &once(Scope::Project(2), from, until));
    down(&c, api, "2026-12-13T02:10:00Z");
    to_blog(&c, api, "2026-12-13T04:30:00Z");
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T04:00:00Z"))));
}

#[test]
fn a_released_incident_is_carried_to_the_project_its_monitor_moves_to() {
    let (c, api) = shop();
    blog(&c);
    night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    sweep(&c, "2026-12-13T04:00:00Z");
    to_blog(&c, api, "2026-12-13T04:30:00Z");
    assert_eq!(queued(&c), ["1 monitor.down", "2 monitor.down"]);
}

#[test]
fn removing_the_old_project_of_a_moved_monitor_leaves_its_release() {
    let (c, api) = shop();
    blog(&c);
    night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    to_blog(&c, api, "2026-12-13T02:30:00Z");
    c.execute(
        "INSERT INTO removed_projects(id,slug,removed_at) VALUES (1,'shop',?1)",
        [ms("2026-12-13T02:30:00Z")],
    )
    .unwrap();
    crate::removal::sweep(&c, ms("2026-12-13T02:30:05Z")).unwrap();
    assert_eq!(
        rows(&c, "SELECT id||'' FROM maintenance"),
        Vec::<String>::new()
    );
    sweep(&c, "2026-12-13T02:30:10Z");
    assert_eq!(queued(&c), ["2 monitor.down"]);
}
