//! The check `maintenance` on a data directory with the project `shop` and
//! its monitors 1 `API` and 2 `Web`, at literal times.

use super::*;
use crate::ledger::Who;
use crate::monitor::maintenance::{Scope, When};
use crate::monitor::maintenance_store::{self as store, NewWindow};
use crate::monitor::schedule::{Crontab, Zone};
use crate::monitor::{CheckUrl, Expect, NewMonitor, Target, http::HttpTarget};
use rusqlite::Connection;
use std::path::PathBuf;
use std::time::Duration;

fn ms(s: &str) -> Timestamp {
    s.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

const NOW: &str = "2026-12-11T10:15:00Z";

fn fixture(name: &str) -> (PathBuf, Connection) {
    let data = crate::test_support::scratch(name);
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    for name in ["API", "Web"] {
        let target = Target::Http(HttpTarget::get(
            CheckUrl::parse("https://shop.example/health").unwrap(),
            Expect::Status,
            Duration::from_secs(10),
        ));
        let m = NewMonitor::new(name, target, None).unwrap();
        crate::monitor::store::add(&c, 1, &m, ms(NOW)).unwrap();
    }
    (data, c)
}

fn add(c: &Connection, scope: Scope, when: When) -> i64 {
    let w = NewWindow {
        scope,
        when,
        note: None,
    };
    store::add(c, ms(NOW), &w).unwrap().unwrap()
}

fn once(from: &str, until: &str) -> When {
    When::Once {
        from: ms(from),
        until: ms(until),
    }
}

/// An incident of `monitor` opened at `at` in window 2, which holds it
/// to the window's end, as the writer stores one (`monitor::hold_tests`).
fn down(c: &Connection, monitor: i64, at: &str) {
    c.execute(
        "INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until)
         VALUES(?1,?2,'HTTP 503',2,?3)",
        (monitor, ms(at), ms("2026-12-11T10:45:00Z")),
    )
    .unwrap();
}

fn checked(data: &Path, at: &str) -> Check {
    maintenance(data, "/srv/davy", ms(at))
}

#[test]
fn no_data_directory_and_no_window_are_ok() {
    let data = crate::test_support::scratch("doctor-maintenance-none");
    assert_eq!(checked(&data, NOW), ok(NAME, "no window"));
    let (data, _c) = fixture("doctor-maintenance-empty");
    assert_eq!(checked(&data, NOW), ok(NAME, "no window"));
}

#[test]
fn an_active_window_warns_with_the_incidents_it_holds() {
    let (data, c) = fixture("doctor-maintenance-active");
    add(
        &c,
        Scope::Project(1),
        once("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"),
    );
    add(
        &c,
        Scope::Monitors(vec![1, 2]),
        once(NOW, "2026-12-11T10:45:00Z"),
    );
    let quiet =
        "window 2 (monitors 1, 2) is active until 2026-12-11T10:45:00Z and holds no incident";
    let fix = "to send what it holds now, davy maintenance end 2 --data /srv/davy";
    assert_eq!(checked(&data, NOW), not_ok(NAME, Status::Warn, quiet, fix));
    down(&c, 1, "2026-12-11T10:20:00Z");
    let one = "window 2 (monitors 1, 2) is active until 2026-12-11T10:45:00Z and holds incident 1";
    assert_eq!(checked(&data, "2026-12-11T10:20:00Z").detail, one);
    down(&c, 2, "2026-12-11T10:30:00Z");
    let check = checked(&data, "2026-12-11T10:30:00Z");
    assert_eq!(
        check.detail,
        "window 2 (monitors 1, 2) is active until 2026-12-11T10:45:00Z and holds incidents 1, 2"
    );
    // A hold that has passed is the sweep's to send, so it is not named.
    c.execute(
        "UPDATE incidents SET held_until=?1 WHERE id=1",
        [ms("2026-12-11T10:30:00Z")],
    )
    .unwrap();
    let check = checked(&data, "2026-12-11T10:30:00Z");
    assert!(
        check.detail.ends_with("holds incident 2"),
        "{}",
        check.detail
    );
    // Once it ends, the night is next.
    assert_eq!(
        checked(&data, "2026-12-11T10:45:00Z"),
        ok(
            NAME,
            "1 of 100 windows; the next is window 1 (project shop), \
             2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z"
        )
    );
}

#[test]
fn ok_names_the_count_and_the_window_that_runs_next() {
    let (data, c) = fixture("doctor-maintenance-next");
    add(
        &c,
        Scope::Project(1),
        once("2026-12-20T02:00:00Z", "2026-12-20T03:00:00Z"),
    );
    let sunday = When::Every {
        cron: Crontab::parse("0 3 * * SUN").unwrap(),
        zone: Zone::parse("Europe/Prague").unwrap(),
        length: Duration::from_hours(1),
        cut_at: None,
    };
    add(&c, Scope::Monitors(vec![2]), sunday);
    add(
        &c,
        Scope::Project(1),
        once("2026-12-27T02:00:00Z", "2026-12-27T03:00:00Z"),
    );
    assert_eq!(
        checked(&data, NOW),
        ok(
            NAME,
            "3 of 100 windows; the next is window 2 (monitors 2), \
             2026-12-13T02:00:00Z to 2026-12-13T03:00:00Z"
        )
    );
    // A window of listed monitors with none left is left out, also while
    // its span runs.
    assert!(crate::monitor::store::remove(&c, 2).unwrap());
    assert_eq!(
        checked(&data, "2026-12-13T02:30:00Z"),
        ok(
            NAME,
            "2 of 100 windows; the next is window 1 (project shop), \
             2026-12-20T02:00:00Z to 2026-12-20T03:00:00Z"
        )
    );
}

#[test]
fn a_row_that_cannot_be_read_warns_with_how_to_remove_it() {
    let (data, c) = fixture("doctor-maintenance-unreadable");
    add(
        &c,
        Scope::Project(1),
        once("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"),
    );
    add(&c, Scope::Project(1), once(NOW, "2026-12-11T11:00:00Z"));
    c.execute("UPDATE maintenance SET note='a\tb' WHERE id=1", [])
        .unwrap();
    assert_eq!(
        checked(&data, NOW),
        not_ok(
            NAME,
            Status::Warn,
            "window 1 cannot be read, so it holds no alert; window 2 (project shop) is active \
             until 2026-12-11T11:00:00Z and holds no incident",
            "to delete it, davy maintenance remove 1 --data /srv/davy; \
             to send what it holds now, davy maintenance end 2 --data /srv/davy"
        )
    );
}

#[test]
fn a_store_it_cannot_read_warns() {
    let data = crate::test_support::scratch("doctor-maintenance-broken");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join(crate::store::DB_FILE), b"not a database").unwrap();
    let check = checked(&data, NOW);
    assert_eq!(check.status, Status::Warn);
    assert!(
        check
            .detail
            .starts_with("the maintenance windows were not read: "),
        "{}",
        check.detail
    );
    assert_eq!(
        check.fix.as_deref(),
        Some("make /srv/davy readable by the user doctor runs as")
    );
}

#[test]
fn of_runs_that_start_together_the_one_that_ends_first_then_the_lowest_id_is_next() {
    let (data, c) = fixture("doctor-maintenance-tie");
    add(
        &c,
        Scope::Project(1),
        once("2026-12-20T02:00:00Z", "2026-12-20T04:00:00Z"),
    );
    for _ in 0..2 {
        add(
            &c,
            Scope::Project(1),
            once("2026-12-20T02:00:00Z", "2026-12-20T03:00:00Z"),
        );
    }
    assert_eq!(
        checked(&data, NOW),
        ok(
            NAME,
            "3 of 100 windows; the next is window 2 (project shop), \
             2026-12-20T02:00:00Z to 2026-12-20T03:00:00Z"
        )
    );
}

#[test]
fn windows_with_no_run_ahead_are_ok_and_counted() {
    let (data, c) = fixture("doctor-maintenance-no-run");
    let daily = When::Every {
        cron: Crontab::parse("0 3 * * *").unwrap(),
        zone: Zone::utc(),
        length: Duration::from_hours(1),
        cut_at: None,
    };
    add(&c, Scope::Project(1), daily);
    assert_eq!(
        checked(&data, "9999-12-30T12:00:00Z"),
        ok(NAME, "1 of 100 windows; none has a run ahead")
    );
}

#[test]
fn an_active_window_names_five_monitors_and_incidents_and_counts_the_rest() {
    let (data, c) = fixture("doctor-maintenance-many");
    for name in ["C", "D", "E", "F", "G"] {
        let target = Target::Http(HttpTarget::get(
            CheckUrl::parse("https://shop.example/health").unwrap(),
            Expect::Status,
            Duration::from_secs(10),
        ));
        let m = NewMonitor::new(name, target, None).unwrap();
        crate::monitor::store::add(&c, 1, &m, ms(NOW)).unwrap();
    }
    add(
        &c,
        Scope::Monitors((1..=7).collect()),
        once(NOW, "2026-12-11T10:45:00Z"),
    );
    for monitor in 1..=7 {
        c.execute(
            "INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until)
             VALUES(?1,?2,'HTTP 503',1,?3)",
            (monitor, ms(NOW), ms("2026-12-11T10:45:00Z")),
        )
        .unwrap();
    }
    assert_eq!(
        checked(&data, NOW).detail,
        "window 1 (monitors 1, 2, 3, 4, 5 and 2 more) is active until 2026-12-11T10:45:00Z \
         and holds incidents 1, 2, 3, 4, 5 and 2 more"
    );
}

#[tokio::test]
async fn doctor_prints_the_maintenance_check() {
    let (data, c) = fixture("doctor-maintenance-line");
    drop(c);
    let d = data.to_str().unwrap();
    let (_, printed) = crate::test_support::doctor(&["--data", d]).await;
    assert!(
        printed.contains("\nok    maintenance   no window\n"),
        "{printed}"
    );
    // Each detail and each fix starts in column 21, after the longest name.
    let token = format!("{d}/token is missing\n");
    let fix = format!("--data {d} --public-url URL\n");
    assert!(
        printed.contains(&format!(
            "\nfail  token         {token}                    fix: davy setup {fix}"
        )),
        "{printed}"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

/// The page `acme`, whose component 1 shows monitor 1.
fn acme(c: &Connection) {
    use crate::status::{Slug, Text, store as status};
    let page = status::NewPage {
        slug: Slug::parse("acme").unwrap(),
        title: Text::parse("Acme").unwrap(),
        host: None,
    };
    status::add_page(c, ms(NOW), "davy.example.com", &page)
        .unwrap()
        .unwrap();
    component(c, 1);
}

/// A component of page `acme` that shows monitor `monitor`.
fn component(c: &Connection, monitor: i64) {
    use crate::status::{Slug, Text, store as status};
    let component = status::NewComponent {
        page: Slug::parse("acme").unwrap(),
        monitor,
        name: Text::parse("Part").unwrap(),
        group: None,
        description: None,
        position: None,
        with_history: false,
    };
    status::add_component(c, ms(NOW), &component)
        .unwrap()
        .unwrap();
}

fn notice() -> crate::monitor::maintenance_announce::Announce {
    use crate::status::{Slug, Text};
    crate::monitor::maintenance_announce::Announce {
        page: Slug::parse("acme").unwrap(),
        title: Text::parse("Database upgrade").unwrap(),
        body: Text::parse("The API is read-only.").unwrap(),
        yes: true,
    }
}

/// Window 1 of `scope` at `when`, linked by hand to the draft of its
/// notice 1 on page `acme`, which `add --announce` never leaves.
fn drafted(c: &Connection, scope: Scope, when: When) {
    acme(c);
    let w = NewWindow {
        scope,
        when,
        note: None,
    };
    crate::monitor::maintenance_announce::draft_for(c, ms(NOW), &w, &notice())
        .unwrap()
        .unwrap();
    store::add(c, ms(NOW), &w).unwrap().unwrap();
    c.execute("UPDATE maintenance SET notice_id=1 WHERE id=1", [])
        .unwrap();
}

/// Window 1 of `scope` at `when`, announced with its notice 1 published,
/// as `add --announce acme --yes` does.
fn announced_as(c: &Connection, scope: Scope, when: When) {
    acme(c);
    let w = NewWindow {
        scope,
        when,
        note: None,
    };
    let io = (&mut Vec::new(), &mut Vec::new());
    let id = crate::monitor::maintenance_announce::add(io, None, c, ms(NOW), &w, &notice());
    assert_eq!(id.unwrap(), 1);
}

/// Window 1 of `shop` at `when`, announced with its notice 1 published.
fn announced(c: &Connection, when: When) {
    announced_as(c, Scope::Project(1), when);
}

/// What `davy status update 1 --state completed --yes` stores at `at`.
fn completed(c: &Connection, at: &str) {
    use crate::status::{NoticeState, Text, store as status};
    let u = status::NewUpdate {
        notice: 1,
        state: NoticeState::Completed,
        body: Text::parse("Done early.").unwrap(),
        change: crate::status::Change::default(),
    };
    let p = status::draft_update(c, &Who::Cli, ms(at), &u)
        .unwrap()
        .unwrap();
    status::publish(c, &Who::Cli, ms(at), p.draft, &p.digest, false)
        .unwrap()
        .unwrap();
}

#[test]
fn a_window_whose_notice_was_moved_through_davy_status_is_named() {
    let (data, c) = fixture("doctor-maintenance-moved");
    announced(&c, once("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"));
    assert_eq!(
        checked(&data, NOW),
        ok(
            NAME,
            "1 of 100 windows; the next is window 1 (project shop), \
             2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z"
        )
    );
    // Completed ahead of its start, the notice shows no time at all.
    completed(&c, NOW);
    assert_eq!(
        checked(&data, NOW),
        not_ok(
            NAME,
            Status::Warn,
            "window 1 (project shop) runs 2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z, \
             but its notice 1 shows 2026-12-13T02:00:00Z to 2026-12-13T02:00:00Z",
            "to publish the window's span on its notice, davy maintenance edit 1 \
             --until 2026-12-13T04:00:00Z --data /srv/davy"
        )
    );
}

#[test]
fn an_active_window_completed_early_on_its_page_can_only_end() {
    let (data, c) = fixture("doctor-maintenance-early");
    announced(&c, once(NOW, "2026-12-11T12:15:00Z"));
    let at = "2026-12-11T10:30:00Z";
    completed(&c, at);
    // A notice that reads completed takes no update, so the components it
    // names are not checked.
    component(&c, 2);
    let end = "davy maintenance end 1 --data /srv/davy";
    assert_eq!(
        checked(&data, at),
        not_ok(
            NAME,
            Status::Warn,
            "window 1 (project shop) runs 2026-12-11T10:15:00Z to 2026-12-11T12:15:00Z, \
             but its notice 1 reads completed since 2026-12-11T10:30:00Z; \
             window 1 (project shop) is active until 2026-12-11T12:15:00Z and holds no incident",
            format!(
                "to end the window as its notice says, {end}; to send what it holds now, {end}"
            )
        )
    );
}

#[test]
fn a_window_moved_past_its_completed_notice_can_only_be_removed() {
    let (data, c) = fixture("doctor-maintenance-past");
    announced(&c, once("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"));
    // Moved where the question was answered no.
    c.execute(
        "UPDATE maintenance SET starts_at=?1, ends_at=?2 WHERE id=1",
        (ms("2026-12-14T02:00:00Z"), ms("2026-12-14T04:00:00Z")),
    )
    .unwrap();
    assert_eq!(
        checked(&data, "2026-12-13T05:00:00Z"),
        not_ok(
            NAME,
            Status::Warn,
            "window 1 (project shop) runs 2026-12-14T02:00:00Z to 2026-12-14T04:00:00Z, \
             but its notice 1 reads completed since 2026-12-13T04:00:00Z",
            "to remove the window as its notice says, \
             davy maintenance remove 1 --data /srv/davy"
        )
    );
}

#[test]
fn a_notice_that_names_other_components_than_the_window_covers_is_named() {
    let (data, c) = fixture("doctor-maintenance-components");
    announced(&c, once("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"));
    component(&c, 2);
    assert_eq!(
        checked(&data, NOW),
        not_ok(
            NAME,
            Status::Warn,
            "window 1 (project shop) covers components 1, 2 of its notice's page, \
             but its notice 1 names component 1",
            "to name them on its notice, davy status update 1 --state scheduled \
             --component 1 --component 2 --message \"The affected components changed.\" \
             --data /srv/davy"
        )
    );
    // From the start of the notice's maintenance, the update keeps it
    // running.
    let at = "2026-12-13T02:00:00Z";
    let got = checked(&data, at);
    assert!(
        got.fix
            .as_deref()
            .unwrap()
            .starts_with("to name them on its notice, davy status update 1 --state in_progress "),
        "{got:?}"
    );
    // Once it is over, nothing is left to name.
    assert_eq!(
        checked(&data, "2026-12-13T04:00:00Z"),
        ok(NAME, "no window")
    );
}

#[test]
fn a_notice_of_components_the_window_no_longer_covers_is_ended() {
    let (data, c) = fixture("doctor-maintenance-uncovers");
    announced(&c, once("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"));
    crate::store::create_project(&c, "blog").unwrap();
    c.execute("UPDATE monitors SET project_id=2 WHERE id=1", [])
        .unwrap();
    assert_eq!(
        checked(&data, NOW),
        not_ok(
            NAME,
            Status::Warn,
            "window 1 (project shop) covers no component of its notice's page, \
             but its notice 1 names component 1",
            "to end its notice, davy status update 1 --state completed \
             --message \"This maintenance is complete.\" --data /srv/davy"
        )
    );
}

#[test]
fn an_ended_window_warns_while_its_notice_still_shows_it() {
    let (data, c) = fixture("doctor-maintenance-ended");
    announced(&c, once(NOW, "2026-12-11T12:15:00Z"));
    // Ended where the question was answered no.
    store::end(&c, ms("2026-12-11T10:45:00Z"), 1)
        .unwrap()
        .unwrap();
    let fix = "to tell readers it is over, davy status update 1 --state completed \
               --message \"This maintenance is complete.\" --data /srv/davy";
    assert_eq!(
        checked(&data, "2026-12-11T11:00:00Z"),
        not_ok(
            NAME,
            Status::Warn,
            "window 1 (project shop) ended at 2026-12-11T10:45:00Z, \
             but its notice 1 shows 2026-12-11T10:15:00Z to 2026-12-11T12:15:00Z",
            fix
        )
    );
    assert_eq!(
        checked(&data, "2026-12-11T12:14:59.999Z").status,
        Status::Warn
    );
    // Once the notice's own end passed, nothing is left to tell.
    assert_eq!(
        checked(&data, "2026-12-11T12:15:00Z"),
        ok(NAME, "no window")
    );
}

#[test]
fn a_draft_notice_and_a_window_that_covers_nothing_are_not_named() {
    let (data, c) = fixture("doctor-maintenance-unseen");
    drafted(
        &c,
        Scope::Project(1),
        once("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"),
    );
    // Moved apart from its draft, which no reader sees.
    c.execute(
        "UPDATE maintenance SET ends_at=?1 WHERE id=1",
        [ms("2026-12-13T05:00:00Z")],
    )
    .unwrap();
    assert_eq!(
        checked(&data, NOW),
        ok(
            NAME,
            "1 of 100 windows; the next is window 1 (project shop), \
             2026-12-13T02:00:00Z to 2026-12-13T05:00:00Z"
        )
    );

    let (data, c) = fixture("doctor-maintenance-uncovered");
    announced_as(
        &c,
        Scope::Monitors(vec![1]),
        once("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"),
    );
    completed(&c, NOW);
    assert!(crate::monitor::store::remove(&c, 1).unwrap());
    assert_eq!(checked(&data, NOW), ok(NAME, "no window"));
}
