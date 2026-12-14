//! `davy maintenance` at its edges: the defaults of `add`, a length or a
//! start too far ahead, a row that cannot be read under `edit` and `end`,
//! long lists of monitors and incidents, a long note in the ledger, and
//! rows written by hand.

use super::hold_tests::down;
use super::maintenance_cli_tests::{NIGHT, fixture, on, open, refused, three};
use super::maintenance_store_tests::{NOW, ledger, monitor};

#[test]
fn a_crontab_without_a_zone_runs_in_utc() {
    let data = fixture("maintenance-cli-utc");
    let args = [
        "add",
        "--project",
        "shop",
        "--cron",
        "0 3 * * *",
        "--for",
        "1h",
    ];
    assert_eq!(
        on(&data, NOW, &args),
        "1\t2026-12-12T03:00:00Z to 2026-12-12T04:00:00Z\n"
    );
    let line = on(&data, NOW, &["list"]);
    assert!(
        line.starts_with("1\tproject shop\tcron 0 3 * * * UTC for 1h\t"),
        "{line}"
    );
}

#[test]
fn a_length_past_what_a_time_holds_is_refused_as_too_long() {
    let data = fixture("maintenance-cli-huge");
    let args = ["add", "--project", "shop", "--for", "100000000000000d"];
    assert_eq!(refused(&data, &args), "a one-off window lasts at most 1w");
}

#[test]
fn a_window_with_no_run_ahead_prints_a_dash_for_its_next_span() {
    let data = fixture("maintenance-cli-no-next");
    let args = [
        "add",
        "--project",
        "shop",
        "--cron",
        "0 3 * * *",
        "--for",
        "1h",
    ];
    assert_eq!(on(&data, "9999-12-30T12:00:00Z", &args), "1\t-\n");
}

#[test]
fn a_start_more_than_two_years_ahead_is_refused() {
    let data = fixture("maintenance-cli-far");
    let from = |t: &'static str| ["add", "--project", "shop", "--from", t, "--for", "1h"];
    assert_eq!(
        on(&data, NOW, &from("2028-12-10T10:15:00Z")),
        "1\t2028-12-10T10:15:00Z to 2028-12-10T11:15:00Z\n"
    );
    let reason = "a window starts at most 730d ahead, not at 2028-12-10T10:15:01Z";
    assert_eq!(refused(&data, &from("2028-12-10T10:15:01Z")), reason);
    let last = ledger(&open(&data)).pop().unwrap();
    assert!(
        last.starts_with("maintenance_add|shop||error|") && last.ends_with(reason),
        "{last}"
    );
    let far = [
        "add",
        "--project",
        "shop",
        "--from",
        "2262-04-10T00:00:00Z",
        "--for",
        "7d",
    ];
    assert_eq!(
        refused(&data, &far),
        "a window starts at most 730d ahead, not at 2262-04-10T00:00:00Z"
    );
}

#[test]
fn edit_and_end_refuse_a_row_that_cannot_be_read_and_name_remove() {
    let data = fixture("maintenance-cli-edit-unreadable");
    three(&data);
    let c = open(&data);
    c.execute("UPDATE maintenance SET zone='Mars/Base' WHERE id=3", [])
        .unwrap();
    let reason = "window 3 cannot be read, so remove it with davy maintenance remove 3";
    for (args, action) in [
        (&["edit", "3", "--for", "2h"][..], "maintenance_edit"),
        (&["end", "3"][..], "maintenance_end"),
    ] {
        assert_eq!(refused(&data, args), reason, "{args:?}");
        assert_eq!(
            ledger(&c).pop().unwrap(),
            format!("{action}||window 3|error|window 3; {reason}")
        );
    }
}

#[test]
fn a_monitor_named_twice_is_listed_once() {
    let data = fixture("maintenance-cli-twice");
    let args = [
        "add",
        "--monitor",
        "2",
        "--monitor",
        "1",
        "--monitor",
        "2",
        "--for",
        "1h",
    ];
    on(&data, NOW, &args);
    let line = on(&data, NOW, &["list"]);
    assert!(line.starts_with("1\tmonitors 1, 2\t"), "{line}");
    let last = ledger(&open(&data)).pop().unwrap();
    assert!(last.ends_with(", monitors 1, 2"), "{last}");
}

#[test]
fn list_names_five_monitors_and_incidents_and_counts_the_rest() {
    let data = fixture("maintenance-cli-many");
    let c = open(&data);
    for name in ["C", "D", "E", "F", "G"] {
        monitor(&c, 1, name);
    }
    let mut args = vec!["add"];
    for id in ["1", "2", "3", "4", "5", "6", "7"] {
        args.extend(["--monitor", id]);
    }
    args.extend(["--for", "1h"]);
    on(&data, NOW, &args);
    for monitor in 1..=7 {
        down(&c, monitor, NOW);
    }
    let line = on(&data, NOW, &["list"]);
    let columns: Vec<&str> = line.trim_end().split('\t').collect();
    assert_eq!(columns[1], "monitors 1, 2, 3, 4, 5 and 2 more");
    assert_eq!(columns[5], "holds 1, 2, 3, 4, 5 and 2 more");
    let got: serde_json::Value =
        serde_json::from_str(&on(&data, NOW, &["list", "--json"])).unwrap();
    assert_eq!(got[0]["monitors"], serde_json::json!([1, 2, 3, 4, 5, 6, 7]));
    assert_eq!(got[0]["holds"], serde_json::json!([1, 2, 3, 4, 5, 6, 7]));
}

#[test]
fn list_names_held_incidents_by_id_and_skips_a_hold_of_no_window() {
    let data = fixture("maintenance-cli-held-order");
    on(
        &data,
        NOW,
        &["add", "--monitor", "1", "--monitor", "2", "--for", "1h"],
    );
    let c = open(&data);
    let held = |monitor: i64, by: Option<i64>, until: &str| {
        c.execute(
            "INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until)
             VALUES(?1,?2,'HTTP 503',?3,?4)",
            (
                monitor,
                super::checkin_store_tests::ms(NOW),
                by,
                super::checkin_store_tests::ms(until),
            ),
        )
        .unwrap();
    };
    held(1, Some(1), "2026-12-11T11:15:00Z");
    held(2, Some(1), "2026-12-11T10:30:00Z");
    held(1, None, "2026-12-11T11:00:00Z");
    let line = on(&data, NOW, &["list"]);
    assert_eq!(line.split('\t').nth(5), Some("holds 1, 2"), "{line}");
}

#[test]
fn list_prints_a_hand_written_slug_safely_and_a_missing_project_by_id() {
    let data = fixture("maintenance-cli-slug-row");
    let mut night = NIGHT.to_vec();
    night.push("db upgrade");
    on(&data, NOW, &night);
    let c = open(&data);
    c.execute("UPDATE projects SET slug='sh\top' WHERE id=1", [])
        .unwrap();
    let line = on(&data, NOW, &["list"]);
    assert!(line.starts_with("1\tproject sh\u{FFFD}op\t"), "{line:?}");
    c.execute_batch("PRAGMA foreign_keys=OFF; UPDATE maintenance SET project_id=99 WHERE id=1;")
        .unwrap();
    let line = on(&data, NOW, &["list"]);
    assert!(line.starts_with("1\tproject 99\t"), "{line:?}");
}

#[test]
fn the_ledger_quotes_a_long_note_cut_to_40_characters() {
    let data = fixture("maintenance-cli-long-note");
    let mut args = NIGHT.to_vec();
    args.push("move the primary database to the new host in rack 4");
    on(&data, NOW, &args);
    assert_eq!(
        ledger(&open(&data)).pop().unwrap(),
        "maintenance_add|shop|window 1|done|2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z, \
         project shop, note \"move the primary database to the new ho…\""
    );
}
