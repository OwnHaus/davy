//! Maintenance windows in the store at the edges of their bounds and
//! limits, at literal times.

use super::checkin_store_tests::{memory, ms};
use super::maintenance::{MAX_WINDOWS, Note, Scope, When};
use super::maintenance_store::{self as windows, Change, NewWindow};
use super::maintenance_store_tests::{HOUR, NOW, every, ledger, monitor, number, once, rows};
use std::time::Duration;

#[test]
fn a_window_whose_row_cannot_be_read_is_removed_by_its_id() {
    let c = memory();
    let new = every(Scope::Project(1), "0 3 * * *", "UTC", HOUR);
    let id = windows::add(&c, ms(NOW), &new).unwrap().unwrap();
    c.execute("UPDATE maintenance SET zone='Nowhere/Else'", [])
        .unwrap();
    let unreadable = format!("the stored maintenance window {id} cannot be read");
    assert_eq!(windows::window(&c, id).unwrap_err().to_string(), unreadable);
    assert_eq!(windows::remove(&c, ms(NOW), id).unwrap(), Ok(()));
    assert_eq!(windows::window(&c, id).unwrap(), None);
    assert_eq!(
        ledger(&c).last().unwrap(),
        &format!("maintenance_remove||window {id}|done|window {id}")
    );
}

#[test]
fn a_span_from_the_earliest_time_is_refused_as_too_long() {
    let c = memory();
    let new = NewWindow {
        scope: Scope::Project(1),
        when: When::Once {
            from: i64::MIN,
            until: ms("2026-12-12T00:00:00Z"),
        },
        note: None,
    };
    assert_eq!(
        windows::add(&c, ms(NOW), &new).unwrap(),
        Err("a one-off window lasts at most 1w".to_owned())
    );
}

#[test]
fn a_one_off_window_that_ended_does_not_count_against_the_limit() {
    let c = memory();
    let new = || {
        once(
            Scope::Project(1),
            "2026-12-12T00:00:00Z",
            "2026-12-13T00:00:00Z",
        )
    };
    for _ in 0..MAX_WINDOWS {
        windows::add(&c, ms(NOW), &new()).unwrap().unwrap();
    }
    let refused = Err("a data directory holds at most 100 maintenance windows".to_owned());
    let later = |from, until| once(Scope::Project(1), from, until);
    let next_day = later("2026-12-13T00:00:00Z", "2026-12-14T00:00:00Z");
    assert_eq!(
        windows::add(&c, ms("2026-12-12T23:59:59.999Z"), &next_day).unwrap(),
        refused
    );
    // At their end the 100 windows hold nothing, and stay until the sweep.
    let at = ms("2026-12-13T00:00:00Z");
    assert_eq!(windows::counted(&c, at).unwrap(), 0);
    assert_eq!(
        windows::add(&c, at, &next_day).unwrap(),
        Ok(MAX_WINDOWS + 1)
    );
    assert_eq!(windows::counted(&c, at).unwrap(), 1);
    // A recurring window never ends, so it counts.
    let recurring = every(Scope::Project(1), "0 3 * * *", "UTC", HOUR);
    windows::add(&c, at, &recurring).unwrap().unwrap();
    assert_eq!(windows::counted(&c, ms("2027-06-01T00:00:00Z")).unwrap(), 1);
}

#[test]
fn a_note_is_stored_and_read_back() {
    let c = memory();
    let new = NewWindow {
        note: Some(Note::parse("db upgrade").unwrap()),
        ..once(
            Scope::Project(1),
            "2026-12-12T00:00:00Z",
            "2026-12-13T00:00:00Z",
        )
    };
    let id = windows::add(&c, ms(NOW), &new).unwrap().unwrap();
    let note = windows::window(&c, id).unwrap().unwrap().note;
    assert_eq!(note.as_ref().map(Note::as_str), Some("db upgrade"));
}

#[test]
fn a_one_off_window_is_neither_ended_at_its_start_nor_edited_or_ended_at_its_end() {
    let c = memory();
    let (from, until) = ("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z");
    let id = windows::add(&c, ms(NOW), &once(Scope::Project(1), from, until))
        .unwrap()
        .unwrap();
    // An end at the start would leave no span, so the window is removed.
    let not_begun = format!("window {id} starts at {from}, so it is removed rather than ended");
    assert_eq!(windows::end(&c, ms(from), id).unwrap(), Err(not_begun));
    let ended = format!("window {id} ended at {until}");
    assert_eq!(
        windows::edit(&c, ms(until), id, Change::For(Duration::from_hours(3))).unwrap(),
        Err(ended.clone())
    );
    assert_eq!(windows::end(&c, ms(until), id).unwrap(), Err(ended));
    assert_eq!(number(&c, "SELECT ends_at FROM maintenance"), ms(until));
    // A refused end does not read as an end.
    let span = format!("{from} to {until}, project shop");
    assert_eq!(
        rows(
            &c,
            "SELECT outcome||'|'||summary FROM ledger WHERE action='maintenance_end' ORDER BY id"
        ),
        [
            format!(
                "error|{span}; window {id} starts at {from}, so it is removed rather than ended"
            ),
            format!("error|{span}; window {id} ended at {until}"),
        ]
    );
}

#[test]
fn one_sweep_deletes_at_most_100_windows_of_each_kind() {
    let c = memory();
    for _ in 0..150 {
        c.execute_batch(
            "INSERT INTO maintenance(scope,project_id,starts_at,ends_at,created_at) VALUES('project',1,1,2,0);
             INSERT INTO maintenance(scope,cron,zone,length_s,created_at) VALUES('monitors','0 3 * * *','UTC',3600,0);",
        )
        .unwrap();
    }
    windows::sweep(&c, ms(NOW)).unwrap();
    assert_eq!(
        rows(
            &c,
            "SELECT scope||' '||count(*) FROM maintenance GROUP BY scope ORDER BY scope"
        ),
        ["monitors 50", "project 50"]
    );
}

#[test]
fn a_ledger_row_names_5_monitors_and_the_project_they_all_belong_to() {
    let c = memory();
    let ids: Vec<i64> = (1..=7).map(|i| monitor(&c, 1, &format!("m{i}"))).collect();
    let (other, _) = crate::store::create_project(&c, "other").unwrap();
    let elsewhere = monitor(&c, other, "elsewhere");
    let span = |scope| once(scope, "2026-12-12T00:00:00Z", "2026-12-13T00:00:00Z");
    windows::add(&c, ms(NOW), &span(Scope::Monitors(ids.clone())))
        .unwrap()
        .unwrap();
    windows::add(&c, ms(NOW), &span(Scope::Monitors(vec![ids[0], elsewhere])))
        .unwrap()
        .unwrap();
    let when = "2026-12-12T00:00:00Z to 2026-12-13T00:00:00Z";
    let named: Vec<String> = ids[..5].iter().map(i64::to_string).collect();
    assert_eq!(
        ledger(&c),
        [
            format!(
                "maintenance_add|shop|window 1|done|{when}, monitors {} and 2 more",
                named.join(", ")
            ),
            format!(
                "maintenance_add||window 2|done|{when}, monitors {}, {elsewhere}",
                ids[0]
            ),
        ]
    );
}

#[test]
fn a_window_covers_up_to_100_monitors() {
    let c = memory();
    let ids: Vec<i64> = (0..101).map(|i| monitor(&c, 1, &format!("m{i}"))).collect();
    let span = |ids: &[i64]| {
        once(
            Scope::Monitors(ids.to_vec()),
            "2026-12-12T00:00:00Z",
            "2026-12-13T00:00:00Z",
        )
    };
    assert_eq!(
        windows::add(&c, ms(NOW), &span(&ids)).unwrap(),
        Err("a window covers 1 to 100 monitors".to_owned())
    );
    assert_eq!(
        windows::add(&c, ms(NOW), &span(&ids[..100])).unwrap(),
        Ok(1)
    );
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance_monitors"), 100);
}

#[test]
fn a_ledger_row_is_stamped_with_the_time_of_the_change() {
    let c = memory();
    let new = once(
        Scope::Project(1),
        "2030-06-02T00:00:00Z",
        "2030-06-03T00:00:00Z",
    );
    let at = ms("2030-06-01T00:00:00Z");
    windows::add(&c, at, &new).unwrap().unwrap();
    windows::remove(&c, at, 7).unwrap().unwrap_err();
    assert_eq!(
        rows(&c, "SELECT CAST(at AS TEXT) FROM ledger"),
        [at.to_string(), at.to_string()]
    );
}

#[test]
fn a_run_lasts_at_most_24_hours() {
    let c = memory();
    let weekly = |length| every(Scope::Project(1), "0 3 * * SUN", "Europe/Prague", length);
    assert_eq!(
        windows::add(
            &c,
            ms(NOW),
            &weekly(Duration::from_hours(24) + Duration::from_secs(1))
        )
        .unwrap(),
        Err("a run of a recurring window lasts 1m to 1d in whole seconds".to_owned())
    );
    assert_eq!(
        windows::add(&c, ms(NOW), &weekly(Duration::from_hours(24))).unwrap(),
        Ok(1)
    );
}
