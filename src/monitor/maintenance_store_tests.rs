//! Migration 40, and adding, editing, ending and removing maintenance
//! windows in the store with their ledger rows, at literal times.

use super::checkin_store_tests::{memory, ms};
use super::maintenance::{MAX_WINDOWS, Scope, When, Window};
use super::maintenance_store::{self as windows, Change, NewWindow};
use super::schedule::{Crontab, Zone};
use super::{CheckUrl, Expect, NewMonitor, Target, http::HttpTarget, store};
use rusqlite::Connection;
use std::time::Duration;

pub(super) const NOW: &str = "2026-12-11T10:15:00Z";
pub(super) const HOUR: Duration = Duration::from_hours(1);

pub(super) fn rows(c: &Connection, sql: &str) -> Vec<String> {
    c.prepare(sql)
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

pub(super) fn number(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// The ledger, oldest first, as `action|project|target|outcome|summary`.
pub(super) fn ledger(c: &Connection) -> Vec<String> {
    rows(
        c,
        "SELECT action||'|'||coalesce(project,'')||'|'||coalesce(target,'')||'|'||outcome||'|'||summary
         FROM ledger ORDER BY id",
    )
}

/// An HTTP monitor `name` of `project`, and its id.
pub(super) fn monitor(c: &Connection, project: i64, name: &str) -> i64 {
    let target = Target::Http(HttpTarget::get(
        CheckUrl::parse("https://shop.example/health").unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    let m = NewMonitor::new(name, target, None).unwrap();
    store::add(c, project, &m, ms(NOW)).unwrap().id
}

pub(super) fn once(scope: Scope, from: &str, until: &str) -> NewWindow {
    NewWindow {
        scope,
        when: When::Once {
            from: ms(from),
            until: ms(until),
        },
        note: None,
    }
}

pub(super) fn every(scope: Scope, cron: &str, zone: &str, length: Duration) -> NewWindow {
    NewWindow {
        scope,
        when: When::Every {
            cron: Crontab::parse(cron).unwrap(),
            zone: Zone::parse(zone).unwrap(),
            length,
            cut_at: None,
        },
        note: None,
    }
}

fn when(c: &Connection, id: i64) -> When {
    windows::window(c, id).unwrap().unwrap().when
}

/// The ledger rows of the window of
/// [`a_one_off_window_is_added_edited_ended_and_removed_with_its_ledger_rows`].
fn one_off_rows(id: i64, api: i64, web: i64) -> Vec<String> {
    let span = "2026-12-13T02:00:00Z to";
    let monitors = format!("monitors {api}, {web}");
    vec![
        format!("maintenance_add|shop|window {id}|done|{span} 2026-12-13T04:00:00Z, {monitors}"),
        format!("maintenance_edit|shop|window {id}|done|{span} 2026-12-13T05:00:00Z, {monitors}"),
        format!("maintenance_edit|shop|window {id}|done|{span} 2026-12-13T06:00:00Z, {monitors}"),
        format!(
            "maintenance_end|shop|window {id}|error|{span} 2026-12-13T06:00:00Z, {monitors}; window {id} starts at 2026-12-13T02:00:00Z, so it is removed rather than ended"
        ),
        format!(
            "maintenance_end|shop|window {id}|done|ended at 2026-12-13T03:30:00Z, {span} 2026-12-13T06:00:00Z, {monitors}"
        ),
        format!(
            "maintenance_edit|shop|window {id}|error|{span} 2026-12-13T03:30:00Z, {monitors}; window {id} ended at 2026-12-13T03:30:00Z"
        ),
        format!("maintenance_remove|shop|window {id}|done|{span} 2026-12-13T03:30:00Z, {monitors}"),
        format!("maintenance_remove||window {id}|error|window {id}; no maintenance window {id}"),
    ]
}

#[test]
fn a_one_off_window_is_added_edited_ended_and_removed_with_its_ledger_rows() {
    let c = memory();
    let api = monitor(&c, 1, "api");
    let web = monitor(&c, 1, "web");
    let new = once(
        Scope::Monitors(vec![web, api, web]),
        "2026-12-13T02:00:00Z",
        "2026-12-13T04:00:00Z",
    );
    let id = windows::add(&c, ms(NOW), &new).unwrap().unwrap();
    assert_eq!(
        windows::window(&c, id).unwrap(),
        Some(Window {
            id,
            scope: Scope::Monitors(vec![api, web]),
            when: new.when.clone(),
            note: None,
            notice: None,
        })
    );
    let edit = |change, at| windows::edit(&c, ms(at), id, change).unwrap();
    assert_eq!(edit(Change::For(Duration::from_hours(3)), NOW), Ok(()));
    assert_eq!(
        when(&c, id),
        When::Once {
            from: ms("2026-12-13T02:00:00Z"),
            until: ms("2026-12-13T05:00:00Z"),
        }
    );
    assert_eq!(edit(Change::Until(ms("2026-12-13T06:00:00Z")), NOW), Ok(()));
    // Not begun, so it is removed rather than ended.
    assert_eq!(
        windows::end(&c, ms(NOW), id).unwrap(),
        Err(format!(
            "window {id} starts at 2026-12-13T02:00:00Z, so it is removed rather than ended"
        ))
    );
    assert_eq!(
        windows::end(&c, ms("2026-12-13T03:30:00Z"), id).unwrap(),
        Ok(())
    );
    assert_eq!(
        when(&c, id),
        When::Once {
            from: ms("2026-12-13T02:00:00Z"),
            until: ms("2026-12-13T03:30:00Z"),
        }
    );
    // An ended window stays ended.
    assert_eq!(
        edit(Change::For(HOUR), "2026-12-13T03:40:00Z"),
        Err(format!("window {id} ended at 2026-12-13T03:30:00Z"))
    );
    assert_eq!(windows::remove(&c, ms(NOW), id).unwrap(), Ok(()));
    assert_eq!(windows::window(&c, id).unwrap(), None);
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance_monitors"), 0);
    assert_eq!(
        windows::remove(&c, ms(NOW), id).unwrap(),
        Err(format!("no maintenance window {id}"))
    );
    assert_eq!(ledger(&c), one_off_rows(id, api, web));
    assert_eq!(
        rows(&c, "SELECT DISTINCT actor_kind||' '||actor FROM ledger"),
        ["cli davy CLI"]
    );
}

#[test]
fn a_window_davy_may_not_hold_is_refused_and_stores_nothing_but_its_row() {
    let c = memory();
    let api = monitor(&c, 1, "api");
    let (removing, _) = crate::store::create_project(&c, "old").unwrap();
    let gone = monitor(&c, removing, "gone");
    c.execute(
        "INSERT INTO removed_projects(id,slug,removed_at) VALUES(?1,'old',0)",
        [removing],
    )
    .unwrap();
    let day = |d| format!("2026-12-{d}T00:00:00Z");
    let shop = Scope::Project(1);
    let cases = [
        (once(Scope::Project(9), &day(12), &day(13)), "no project 9".to_owned()),
        (
            once(Scope::Project(removing), &day(12), &day(13)),
            format!("project {removing} is being removed"),
        ),
        (
            once(Scope::Monitors(vec![]), &day(12), &day(13)),
            "a window covers 1 to 100 monitors".to_owned(),
        ),
        (
            once(Scope::Monitors((1..=101).collect()), &day(12), &day(13)),
            "a window covers 1 to 100 monitors".to_owned(),
        ),
        (
            once(Scope::Monitors(vec![api, 99]), &day(12), &day(13)),
            "no monitor 99".to_owned(),
        ),
        (
            once(Scope::Monitors(vec![gone]), &day(12), &day(13)),
            format!("monitor {gone} belongs to a project being removed"),
        ),
        (
            once(shop.clone(), &day(13), &day(12)),
            "a window ends after it starts".to_owned(),
        ),
        (
            once(shop.clone(), "2026-12-11T09:00:00Z", NOW),
            "a window ends in the future, not at 2026-12-11T10:15:00Z".to_owned(),
        ),
        (
            once(shop.clone(), &day(12), "2026-12-19T00:00:00.001Z"),
            "a one-off window lasts at most 1w".to_owned(),
        ),
        (
            every(shop.clone(), "0 3 * * *", "UTC", Duration::from_secs(59)),
            "a run of a recurring window lasts 1m to 1d in whole seconds".to_owned(),
        ),
        (
            every(shop.clone(), "0 3 * * *", "UTC", Duration::from_millis(90_500)),
            "a run of a recurring window lasts 1m to 1d in whole seconds".to_owned(),
        ),
        (
            every(shop.clone(), "0 * * * *", "UTC", HOUR),
            "a run of 1h is not shorter than the gap between the runs at 2026-12-11T11:00:00Z and 2026-12-11T12:00:00Z".to_owned(),
        ),
    ];
    for (new, why) in cases {
        assert_eq!(windows::add(&c, ms(NOW), &new).unwrap(), Err(why));
    }
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance"), 0);
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance_monitors"), 0);
    assert_eq!(
        rows(
            &c,
            "SELECT summary FROM ledger WHERE id=(SELECT max(id) FROM ledger WHERE action='maintenance_add' AND outcome='error')"
        ),
        [
            "cron 0 * * * * UTC for 1h, project shop; a run of 1h is not shorter than the gap between the runs at 2026-12-11T11:00:00Z and 2026-12-11T12:00:00Z"
        ]
    );
    assert_eq!(
        number(&c, "SELECT count(*) FROM ledger WHERE outcome='error'"),
        12
    );
}

#[test]
fn a_window_at_the_bounds_is_added_and_a_recurring_one_edited_by_its_length_only() {
    let c = memory();
    let day = |d| format!("2026-12-{d}T00:00:00Z");
    let shop = Scope::Project(1);
    // The longest one-off window and a run just shorter than the gap pass.
    let week = once(shop.clone(), &day(12), &day(19));
    assert_eq!(windows::add(&c, ms(NOW), &week).unwrap(), Ok(1));
    let hourly = every(shop, "0 * * * *", "Europe/Prague", Duration::from_mins(59));
    assert_eq!(windows::add(&c, ms(NOW), &hourly).unwrap(), Ok(2));
    assert_eq!(
        windows::edit(&c, ms(NOW), 2, Change::For(HOUR)).unwrap(),
        Err("a run of 1h is not shorter than the gap between the runs at 2026-12-11T11:00:00Z and 2026-12-11T12:00:00Z".to_owned())
    );
    assert_eq!(
        windows::edit(&c, ms(NOW), 2, Change::Until(ms(&day(12)))).unwrap(),
        Err("window 2 is recurring, so it takes a length and no end".to_owned())
    );
    assert_eq!(
        number(&c, "SELECT length_s FROM maintenance WHERE id=2"),
        59 * 60
    );
}

#[test]
fn end_cuts_the_run_of_a_recurring_window_in_progress_and_keeps_the_next() {
    let c = memory();
    let new = every(Scope::Project(1), "0 3 * * *", "UTC", HOUR);
    let id = windows::add(&c, ms(NOW), &new).unwrap().unwrap();
    assert_eq!(
        windows::end(&c, ms("2026-12-12T02:59:00Z"), id).unwrap(),
        Err(format!("window {id} has no run in progress"))
    );
    let cut = ms("2026-12-12T03:20:00Z");
    assert_eq!(windows::end(&c, cut, id).unwrap(), Ok(()));
    let w = windows::window(&c, id).unwrap().unwrap();
    assert_eq!(
        w.when,
        When::Every {
            cron: Crontab::parse("0 3 * * *").unwrap(),
            zone: Zone::utc(),
            length: HOUR,
            cut_at: Some(cut),
        }
    );
    assert_eq!(w.run_at(cut), None);
    assert_eq!(
        w.next(cut),
        Some((ms("2026-12-13T03:00:00Z"), ms("2026-12-13T04:00:00Z")))
    );
    assert_eq!(
        windows::end(&c, ms("2026-12-12T03:30:00Z"), id).unwrap(),
        Err(format!("window {id} has no run in progress"))
    );
    assert_eq!(
        rows(
            &c,
            "SELECT outcome||'|'||summary FROM ledger WHERE action='maintenance_end' ORDER BY id"
        ),
        [
            format!(
                "error|cron 0 3 * * * UTC for 1h, project shop; window {id} has no run in progress"
            ),
            "done|ended at 2026-12-12T03:20:00Z, cron 0 3 * * * UTC for 1h, project shop"
                .to_owned(),
            format!(
                "error|cron 0 3 * * * UTC for 1h, project shop; window {id} has no run in progress"
            ),
        ]
    );
}

#[test]
fn two_connections_at_the_limit_add_one_window() {
    let data = crate::test_support::scratch("maintenance-limit");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let new = || {
        once(
            Scope::Project(1),
            "2026-12-12T00:00:00Z",
            "2026-12-13T00:00:00Z",
        )
    };
    for _ in 0..MAX_WINDOWS - 1 {
        windows::add(&c, ms(NOW), &new()).unwrap().unwrap();
    }
    let go = std::sync::Arc::new(std::sync::Barrier::new(2));
    let writers: Vec<_> = (0..2)
        .map(|_| {
            let (data, go) = (data.clone(), go.clone());
            std::thread::spawn(move || {
                let c = crate::store::open(&data).unwrap();
                go.wait();
                windows::add(&c, ms(NOW), &new()).unwrap()
            })
        })
        .collect();
    let mut results: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    results.sort_by_key(Result::is_err);
    assert_eq!(results[0], Ok(MAX_WINDOWS));
    assert_eq!(
        results[1],
        Err("a data directory holds at most 100 maintenance windows".to_owned())
    );
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance"), MAX_WINDOWS);
    assert_eq!(
        number(
            &c,
            "SELECT count(*) FROM ledger WHERE action='maintenance_add' AND outcome='error'"
        ),
        1
    );
    drop(c);
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn a_window_whose_last_monitor_is_removed_is_not_counted_and_swept() {
    let c = memory();
    let api = monitor(&c, 1, "api");
    let web = monitor(&c, 1, "web");
    let new = |ids| {
        once(
            Scope::Monitors(ids),
            "2026-12-12T00:00:00Z",
            "2026-12-13T00:00:00Z",
        )
    };
    let both = windows::add(&c, ms(NOW), &new(vec![api, web]))
        .unwrap()
        .unwrap();
    let only = windows::add(&c, ms(NOW), &new(vec![api])).unwrap().unwrap();
    for _ in 2..MAX_WINDOWS {
        windows::add(&c, ms(NOW), &new(vec![web])).unwrap().unwrap();
    }
    let refused = Err("a data directory holds at most 100 maintenance windows".to_owned());
    assert_eq!(windows::add(&c, ms(NOW), &new(vec![web])).unwrap(), refused);
    assert!(store::remove(&c, api).unwrap());
    // Window `only` lists no monitor now, so it holds nothing and leaves
    // room for one more before the sweep deletes it.
    assert_eq!(
        windows::window(&c, only).unwrap().unwrap().scope,
        Scope::Monitors(vec![])
    );
    assert_eq!(windows::counted(&c, ms(NOW)).unwrap(), MAX_WINDOWS - 1);
    assert_eq!(
        windows::window(&c, both).unwrap().unwrap().scope,
        Scope::Monitors(vec![web])
    );
    let last = windows::add(&c, ms(NOW), &new(vec![web])).unwrap().unwrap();
    store::sweep(&c, ms(NOW)).unwrap();
    assert_eq!(windows::window(&c, only).unwrap(), None);
    assert_eq!(windows::counted(&c, ms(NOW)).unwrap(), MAX_WINDOWS);
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance"), MAX_WINDOWS);
    // A one-off window is kept 30 days past its end, then swept.
    store::sweep(&c, ms("2027-01-12T00:00:00Z")).unwrap();
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance"), MAX_WINDOWS);
    store::sweep(&c, ms("2027-01-12T00:00:00.001Z")).unwrap();
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance"), 0);
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance_monitors"), 0);
    assert!(last > only);
}

#[test]
fn removing_a_project_deletes_its_windows_and_its_monitors_rows() {
    let c = memory();
    let shop_monitor = monitor(&c, 1, "api");
    let (api, _) = crate::store::create_project(&c, "api").unwrap();
    let (first, second) = (monitor(&c, api, "first"), monitor(&c, api, "second"));
    let span = |scope| once(scope, "2026-12-12T00:00:00Z", "2026-12-13T00:00:00Z");
    let recurring = every(Scope::Project(api), "0 3 * * SUN", "Europe/Prague", HOUR);
    for new in [
        span(Scope::Project(api)),
        recurring,
        span(Scope::Monitors(vec![first, second])),
        span(Scope::Monitors(vec![first, shop_monitor])),
        span(Scope::Project(1)),
    ] {
        windows::add(&c, ms(NOW), &new).unwrap().unwrap();
    }
    c.execute(
        "INSERT INTO removed_projects(id,slug,removed_at,logs_cut,traces_cut,metrics_cut) VALUES(?1,'api',0,1,1,1)",
        [api],
    )
    .unwrap();
    let at = ms(NOW);
    for _ in 0..10 {
        crate::removal::sweep(&c, at).unwrap();
        store::sweep(&c, at).unwrap();
        crate::removal::forget(&c, at).unwrap();
    }
    assert_eq!(
        number(&c, &format!("SELECT count(*) FROM projects WHERE id={api}")),
        0
    );
    assert_eq!(
        rows(
            &c,
            "SELECT scope||' '||coalesce(project_id,'') FROM maintenance ORDER BY id"
        ),
        ["monitors ", "project 1"]
    );
    assert_eq!(
        windows::window(&c, 4).unwrap().unwrap().scope,
        Scope::Monitors(vec![shop_monitor])
    );
}

#[test]
fn migration_40_adds_the_windows_and_the_hold_of_an_incident() {
    let c = memory();
    assert_eq!(number(&c, "PRAGMA user_version"), 48);
    let mut again = Connection::open_in_memory().unwrap();
    crate::store::init(&mut again).unwrap();
    again
        .execute_batch(&format!(
            "{} {} {} {} PRAGMA user_version=39;",
            crate::alert::tracker::undo_through_rules(),
            crate::compare::rollup::UNDO,
            crate::issues::days::UNDO,
            windows::UNDO
        ))
        .unwrap();
    assert_eq!(
        rows(
            &again,
            "SELECT name FROM sqlite_schema WHERE name LIKE 'maintenance%'"
        ),
        Vec::<String>::new()
    );
    crate::store::init(&mut again).unwrap();
    assert_eq!(number(&again, "PRAGMA user_version"), 48);
    assert_eq!(
        rows(
            &c,
            "SELECT name||' '||type FROM pragma_table_info('incidents')
             WHERE name IN ('held_by','held_until') ORDER BY cid"
        ),
        ["held_by INTEGER", "held_until INTEGER"]
    );
    assert_eq!(
        rows(
            &c,
            "SELECT sql FROM sqlite_schema WHERE name='incidents_held'"
        ),
        ["CREATE INDEX incidents_held ON incidents(held_until) WHERE held_until IS NOT NULL"]
    );
    // The CHECKs refuse a row that is neither one span nor a crontab, and a
    // scope that disagrees with its project.
    for (values, ok) in [
        ("'project',1,1,2,NULL,NULL,NULL", true),
        ("'project',1,NULL,NULL,'0 3 * * *','UTC',3600", true),
        ("'project',1,NULL,NULL,NULL,NULL,NULL", false),
        ("'project',1,2,2,NULL,NULL,NULL", false),
        ("'project',1,1,2,'0 3 * * *','UTC',3600", false),
        ("'project',1,NULL,NULL,'0 3 * * *','UTC',59", false),
        ("'project',1,NULL,NULL,'0 3 * * *','UTC',86401", false),
        ("'monitors',1,1,2,NULL,NULL,NULL", false),
        ("'project',NULL,1,2,NULL,NULL,NULL", false),
        ("'monitors',NULL,1,2,NULL,NULL,NULL", true),
        ("'other',NULL,1,2,NULL,NULL,NULL", false),
    ] {
        let insert = c.execute_batch(&format!(
            "INSERT INTO maintenance(scope,project_id,starts_at,ends_at,cron,zone,length_s,created_at)
             VALUES({values},0)"
        ));
        assert_eq!(insert.is_ok(), ok, "{values}");
    }
    // A row no window may have, written by hand, is an error, not a window.
    c.execute_batch("UPDATE maintenance SET cron='not a crontab' WHERE cron IS NOT NULL")
        .unwrap();
    let err = windows::window(&c, 2).unwrap_err().to_string();
    assert_eq!(err, "the stored maintenance window 2 cannot be read");
}
