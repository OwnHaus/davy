//! The check `maintenance` on a data directory with the project `shop` and
//! its monitors 1 `API` and 2 `Web`, at literal times.

use super::*;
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
    let fix =
        "to send what it holds now, davy maintenance end 2 --data /srv/davy --unstable-uptime";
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
            "to delete it, davy maintenance remove 1 --data /srv/davy --unstable-uptime; \
             to send what it holds now, davy maintenance end 2 --data /srv/davy --unstable-uptime"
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
async fn doctor_checks_maintenance_only_with_unstable_uptime() {
    let (data, c) = fixture("doctor-maintenance-gate");
    drop(c);
    let d = data.to_str().unwrap();
    let (_, without) = crate::test_support::doctor(&["--data", d]).await;
    let (_, with) = crate::test_support::doctor(&["--data", d, "--unstable-uptime"]).await;
    assert!(!without.contains(" maintenance "), "{without}");
    assert!(with.contains("\nok    maintenance no window\n"), "{with}");
    std::fs::remove_dir_all(&data).unwrap();
}
