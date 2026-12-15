//! `davy maintenance` run as a person runs it, at literal times, on a data
//! directory with the project `shop` and its monitors `API` and `Web`:
//! each command and its output, the list in text and JSON, each refusal
//! with or without its ledger row, and the gate `--unstable-uptime`.

use super::checkin_store_tests::ms;
use super::hold_tests::down;
use super::maintenance_cli::{MaintenanceArgs, run};
use super::maintenance_store_tests::{NOW, ledger, monitor, number};
use clap::{Parser, error::ErrorKind};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Parser)]
struct Davy {
    #[command(subcommand)]
    command: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    Maintenance(MaintenanceArgs),
}

/// A data directory with the project `shop`, its monitors 1 `API` and 2
/// `Web`, and the project `blog`.
pub(super) fn fixture(name: &str) -> PathBuf {
    let data = crate::test_support::scratch(name);
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    crate::store::create_project(&c, "blog").unwrap();
    assert_eq!(monitor(&c, 1, "API"), 1);
    assert_eq!(monitor(&c, 1, "Web"), 2);
    data
}

pub(super) fn open(data: &Path) -> Connection {
    crate::store::open(data).unwrap()
}

/// Runs `davy maintenance ARGS --data DATA` at `at` with no terminal, and
/// gives its result and stdout.
pub(super) fn davy(data: &Path, at: &str, args: &[&str]) -> (Result<(), String>, String) {
    let (result, out, _) = asked(data, at, args, None);
    (result, out)
}

/// Runs `davy maintenance ARGS --data DATA` at `at`, with `answer` typed
/// on its terminal, or none, and gives its result, stdout and stderr.
pub(super) fn asked(
    data: &Path,
    at: &str,
    args: &[&str],
    answer: Option<&str>,
) -> (Result<(), String>, String, String) {
    let mut out = Vec::new();
    let (result, err) = written(data, at, args, answer, &mut out);
    (result, String::from_utf8(out).unwrap(), err)
}

/// [`asked`] with stdout on `out`, and its result and stderr.
pub(super) fn written(
    data: &Path,
    at: &str,
    args: &[&str],
    answer: Option<&str>,
    out: &mut impl std::io::Write,
) -> (Result<(), String>, String) {
    let mut terminal = answer.map(|a| std::io::Cursor::new(a.as_bytes().to_vec()));
    let answer = terminal.as_mut().map(|t| t as &mut dyn std::io::BufRead);
    typed(data, at, args, answer, out)
}

/// [`written`] with `answer` as its terminal, or none.
pub(super) fn typed(
    data: &Path,
    at: &str,
    args: &[&str],
    answer: Option<&mut dyn std::io::BufRead>,
    out: &mut impl std::io::Write,
) -> (Result<(), String>, String) {
    let mut line = vec!["davy", "maintenance"];
    line.extend(args);
    line.extend(["--data", data.to_str().unwrap()]);
    let Top::Maintenance(args) = Davy::try_parse_from(line).unwrap().command;
    let mut err = Vec::new();
    let result = run(out, &mut err, answer, args, ms(at)).map_err(|e| format!("{e:#}"));
    (result, String::from_utf8(err).unwrap())
}

/// The stdout of `davy maintenance ARGS --unstable-uptime` at `at`, which
/// must succeed.
pub(super) fn on(data: &Path, at: &str, args: &[&str]) -> String {
    let mut args = args.to_vec();
    args.push("--unstable-uptime");
    let (result, out) = davy(data, at, &args);
    result.unwrap();
    out
}

/// The error of `davy maintenance ARGS --unstable-uptime` at [`NOW`], with
/// nothing on stdout.
pub(super) fn refused(data: &Path, args: &[&str]) -> String {
    let mut args = args.to_vec();
    args.push("--unstable-uptime");
    let (result, out) = davy(data, NOW, &args);
    assert_eq!(out, "");
    result.unwrap_err()
}

/// The error clap gives for `davy maintenance ARGS`.
pub(super) fn rejected(args: &[&str]) -> clap::Error {
    let mut line = vec!["davy", "maintenance", "--unstable-uptime"];
    line.extend(args);
    line.extend(["--data", "/nowhere"]);
    Davy::try_parse_from(line).err().unwrap()
}

pub(super) const NIGHT: [&str; 8] = [
    "add",
    "--project",
    "shop",
    "--from",
    "2026-12-13T02:00:00Z",
    "--until",
    "2026-12-13T04:00:00Z",
    "--note",
];

/// Adds window 1 over project `shop` on the night of 13 December, window 2
/// over both monitors from [`NOW`] for 30 minutes, which holds the
/// incident of `API` that opens then, and window 3 every Sunday at 03:00
/// in Prague for an hour.
pub(super) fn three(data: &Path) {
    let mut night = NIGHT.to_vec();
    night.push("db upgrade");
    let first = on(data, NOW, &night);
    assert_eq!(first, "1\t2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z\n");
    let second = on(
        data,
        NOW,
        &["add", "--monitor", "2", "--monitor", "1", "--for", "30m"],
    );
    assert_eq!(second, "2\t2026-12-11T10:15:00Z to 2026-12-11T10:45:00Z\n");
    let sunday = [
        "add",
        "--project",
        "shop",
        "--cron",
        "0 3 * * SUN",
        "--zone",
        "Europe/Prague",
        "--for",
        "1h",
    ];
    let third = on(data, NOW, &sunday);
    assert_eq!(third, "3\t2026-12-13T02:00:00Z to 2026-12-13T03:00:00Z\n");
    down(&open(data), 1, NOW);
}

#[test]
fn add_prints_each_window_and_list_shows_them_lowest_id_first() {
    let data = fixture("maintenance-cli-list");
    three(&data);
    let night = "2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z";
    let now = "2026-12-11T10:15:00Z to 2026-12-11T10:45:00Z";
    let sunday = "2026-12-13T02:00:00Z to 2026-12-13T03:00:00Z";
    assert_eq!(
        on(&data, NOW, &["list"]),
        format!(
            "1\tproject shop\t{night}\tscheduled\t{night}\t-\t-\tdb upgrade\n\
             2\tmonitors 1, 2\t{now}\tactive\t{now}\tholds 1\t-\t-\n\
             3\tproject shop\tcron 0 3 * * SUN Europe/Prague for 1h\tscheduled\t{sunday}\t-\t-\t-\n"
        )
    );
    let ledger = ledger(&open(&data));
    assert_eq!(
        ledger,
        [
            format!("maintenance_add|shop|window 1|done|{night}, project shop, note \"db upgrade\""),
            format!("maintenance_add|shop|window 2|done|{now}, monitors 1, 2"),
            "maintenance_add|shop|window 3|done|cron 0 3 * * SUN Europe/Prague for 1h, project shop"
                .to_owned(),
        ]
    );
}

#[test]
fn list_json_gives_each_field_with_null_where_a_window_has_none() {
    let data = fixture("maintenance-cli-json");
    three(&data);
    let out = on(&data, NOW, &["list", "--json"]);
    assert!(
        out.ends_with("]\n") && !out.trim_end().contains('\n'),
        "{out}"
    );
    let got: Value = serde_json::from_str(&out).unwrap();
    let once = |id, scope, project: Value, monitors: Value, span: (&str, &str), active, note| {
        json!({"id": id, "scope": scope, "project": project, "monitors": monitors,
               "from": span.0, "until": span.1, "cron": null, "zone": null, "length_s": null,
               "cut_at": null, "active": active, "next": {"from": span.0, "until": span.1},
               "holds": if active { json!([1]) } else { json!([]) }, "notice": null,
               "notice_span": null, "notice_published": null, "note": note})
    };
    let night = ("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z");
    let now = ("2026-12-11T10:15:00Z", "2026-12-11T10:45:00Z");
    assert_eq!(
        got,
        json!([
            once(1, "project", json!("shop"), Value::Null, night, false, json!("db upgrade")),
            once(2, "monitors", Value::Null, json!([1, 2]), now, true, Value::Null),
            {"id": 3, "scope": "project", "project": "shop", "monitors": null, "from": null,
             "until": null, "cron": "0 3 * * SUN", "zone": "Europe/Prague", "length_s": 3600,
             "cut_at": null, "active": false,
             "next": {"from": "2026-12-13T02:00:00Z", "until": "2026-12-13T03:00:00Z"},
             "holds": [], "notice": null, "notice_span": null, "notice_published": null,
             "note": null},
        ])
    );
    let empty = fixture("maintenance-cli-json-empty");
    assert_eq!(on(&empty, NOW, &["list", "--json"]), "[]\n");
    assert_eq!(on(&empty, NOW, &["list"]), "");
}

#[test]
fn edit_prints_what_add_prints_and_end_and_remove_release_the_hold() {
    let data = fixture("maintenance-cli-change");
    three(&data);
    let edited = on(
        &data,
        NOW,
        &["edit", "1", "--until", "2026-12-13T05:00:00Z"],
    );
    assert_eq!(edited, "1\t2026-12-13T02:00:00Z to 2026-12-13T05:00:00Z\n");
    let edited = on(&data, NOW, &["edit", "1", "--for", "1h"]);
    assert_eq!(edited, "1\t2026-12-13T02:00:00Z to 2026-12-13T03:00:00Z\n");
    let edited = on(&data, NOW, &["edit", "3", "--for", "90m"]);
    assert_eq!(edited, "3\t2026-12-13T02:00:00Z to 2026-12-13T03:30:00Z\n");
    let later = "2026-12-11T10:25:00Z";
    let ended = on(&data, later, &["end", "2"]);
    assert_eq!(ended, "2\tended at 2026-12-11T10:25:00Z\n");
    let c = open(&data);
    assert_eq!(
        number(&c, "SELECT held_until FROM incidents WHERE id=1"),
        ms(later)
    );
    let span = "2026-12-11T10:15:00Z to 2026-12-11T10:25:00Z";
    let listed = on(&data, later, &["list"]);
    let second = listed.lines().nth(1).unwrap();
    assert_eq!(
        second,
        format!("2\tmonitors 1, 2\t{span}\tended\t-\t-\t-\t-")
    );
    assert_eq!(on(&data, NOW, &["remove", "3"]), "");
    let listed = on(&data, NOW, &["list"]);
    let ids: Vec<&str> = listed.lines().map(|l| &l[..1]).collect();
    assert_eq!(ids, ["1", "2"]);
    let actions: Vec<String> = ledger(&c)
        .iter()
        .skip(3)
        .map(|r| r.split('|').take(4).collect::<Vec<_>>().join("|"))
        .collect();
    assert_eq!(
        actions,
        [
            "maintenance_edit|shop|window 1|done",
            "maintenance_edit|shop|window 1|done",
            "maintenance_edit|shop|window 3|done",
            "maintenance_end|shop|window 2|done",
            "maintenance_remove|shop|window 3|done",
        ]
    );
}

#[test]
fn a_refusal_of_the_store_fails_with_its_reason_after_its_ledger_row() {
    let data = fixture("maintenance-cli-refused");
    three(&data);
    let cases: [(&[&str], &str); 7] = [
        (
            &[
                "add",
                "--project",
                "shop",
                "--from",
                "2026-12-13T04:00:00Z",
                "--until",
                "2026-12-13T02:00:00Z",
            ],
            "a window ends after it starts",
        ),
        (&["add", "--monitor", "9", "--for", "1h"], "no monitor 9"),
        (
            &[
                "add",
                "--project",
                "shop",
                "--cron",
                "0 * * * *",
                "--for",
                "1h",
            ],
            "a run of 1h is not shorter than the gap between the runs at 2026-12-11T11:00:00Z and 2026-12-11T12:00:00Z",
        ),
        (&["edit", "9", "--for", "1h"], "no maintenance window 9"),
        (
            &["edit", "3", "--until", "2026-12-13T05:00:00Z"],
            "window 3 is recurring, so it takes a length and no end",
        ),
        (
            &["end", "1"],
            "window 1 starts at 2026-12-13T02:00:00Z, so it is removed rather than ended",
        ),
        (&["remove", "9"], "no maintenance window 9"),
    ];
    let c = open(&data);
    for (args, reason) in cases {
        assert_eq!(refused(&data, args), reason, "{args:?}");
        let last = ledger(&c).pop().unwrap();
        assert!(
            last.contains("|error|") && last.ends_with(reason),
            "{args:?}: {last}"
        );
    }
    assert_eq!(ledger(&c).len(), 3 + cases.len());
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance"), 3);
}

#[test]
fn a_slug_of_no_project_is_refused_without_a_ledger_row() {
    let data = fixture("maintenance-cli-slug");
    let reason = refused(&data, &["add", "--project", "nope", "--for", "1h"]);
    assert_eq!(reason, "unknown project \"nope\"");
    let c = open(&data);
    assert_eq!(number(&c, "SELECT count(*) FROM ledger"), 0);
    // The blog has no monitor, and a window of it still holds its later
    // ones.
    assert_eq!(
        on(&data, NOW, &["add", "--project", "blog", "--for", "1h"]),
        "1\t2026-12-11T10:15:00Z to 2026-12-11T11:15:00Z\n"
    );
}

#[test]
fn a_flag_that_does_not_parse_is_refused_before_the_store_is_asked() {
    let cases: [(&[&str], &str); 5] = [
        (
            &["add", "--project", "shop", "--from", "2h", "--for", "1h"],
            "--from is an RFC 3339 time such as 2026-12-08T10:00:00Z, not \"2h\"",
        ),
        (
            &["edit", "1", "--until", "tomorrow"],
            "--until is an RFC 3339 time such as 2026-12-08T10:00:00Z, not \"tomorrow\"",
        ),
        (
            &[
                "add",
                "--project",
                "shop",
                "--cron",
                "0 0 31 2 *",
                "--for",
                "1h",
            ],
            "expected five crontab fields that can match",
        ),
        (
            &[
                "add",
                "--project",
                "shop",
                "--cron",
                "0 3 * * *",
                "--zone",
                "Mars/Base",
                "--for",
                "1h",
            ],
            "expected an IANA time zone such as Europe/Prague, got \"Mars/Base\"",
        ),
        (
            &["add", "--project", "shop", "--for", "an hour"],
            "expected 30m, 2h or 1d, got \"an hour\"",
        ),
    ];
    for (args, text) in cases {
        let e = rejected(args);
        assert_eq!(e.kind(), ErrorKind::ValueValidation, "{args:?}");
        assert!(e.to_string().contains(text), "{args:?}: {e}");
    }
    let long = "x".repeat(201);
    let e = rejected(&["add", "--project", "shop", "--for", "1h", "--note", &long]);
    assert_eq!(e.kind(), ErrorKind::ValueValidation);
}

#[test]
fn the_flags_that_go_together_are_checked_by_clap() {
    use ErrorKind::{ArgumentConflict, MissingRequiredArgument};
    let t = "2026-12-13T02:00:00Z";
    let cases: [(&[&str], ErrorKind); 10] = [
        (&["add", "--for", "1h"], MissingRequiredArgument),
        (
            &[
                "add",
                "--project",
                "shop",
                "--cron",
                "0 3 * * *",
                "--until",
                t,
            ],
            ArgumentConflict,
        ),
        (
            &["add", "--project", "shop", "--monitor", "1", "--for", "1h"],
            ArgumentConflict,
        ),
        (&["add", "--project", "shop"], MissingRequiredArgument),
        (
            &["add", "--project", "shop", "--until", t],
            MissingRequiredArgument,
        ),
        (
            &["add", "--project", "shop", "--zone", "UTC", "--for", "1h"],
            MissingRequiredArgument,
        ),
        (
            &[
                "add",
                "--project",
                "shop",
                "--from",
                t,
                "--until",
                t,
                "--for",
                "1h",
            ],
            ArgumentConflict,
        ),
        (
            &[
                "add",
                "--project",
                "shop",
                "--from",
                t,
                "--cron",
                "0 3 * * *",
                "--for",
                "1h",
            ],
            ArgumentConflict,
        ),
        (&["edit", "1"], MissingRequiredArgument),
        (
            &["edit", "1", "--until", t, "--for", "1h"],
            ArgumentConflict,
        ),
    ];
    for (args, kind) in cases {
        assert_eq!(rejected(args).kind(), kind, "{args:?}");
    }
    let mut line = vec![
        "davy",
        "maintenance",
        "--unstable-uptime",
        "add",
        "--project",
        "shop",
    ];
    line.extend(["--cron", "0 3 * * *", "--for", "1h", "--data", "d"]);
    assert!(Davy::try_parse_from(line).is_ok());
}

#[test]
fn without_the_flag_each_command_refuses_and_writes_nothing() {
    let data = fixture("maintenance-cli-gate");
    let commands: [&[&str]; 5] = [
        &["add", "--project", "shop", "--for", "1h"],
        &["list"],
        &["edit", "1", "--for", "1h"],
        &["end", "1"],
        &["remove", "1"],
    ];
    for args in commands {
        let (result, out) = davy(&data, NOW, args);
        let e = result.unwrap_err();
        assert_eq!(
            e,
            "davy maintenance is not finished, so it is off in this release"
        );
        assert_eq!(out, "");
    }
    let c = open(&data);
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance"), 0);
    assert_eq!(number(&c, "SELECT count(*) FROM ledger"), 0);
}

#[test]
fn a_row_that_cannot_be_read_lists_as_unreadable_and_is_removed() {
    let data = fixture("maintenance-cli-unreadable");
    three(&data);
    let c = open(&data);
    c.execute("UPDATE maintenance SET cron='not a crontab' WHERE id=3", [])
        .unwrap();
    let listed = on(&data, NOW, &["list"]);
    assert_eq!(listed.lines().nth(2), Some("3\tunreadable"));
    let got: Value = serde_json::from_str(&on(&data, NOW, &["list", "--json"])).unwrap();
    assert_eq!(got[2], json!({"id": 3, "unreadable": true}));
    assert_eq!(got.as_array().unwrap().len(), 3);
    assert_eq!(on(&data, NOW, &["remove", "3"]), "");
    let last = ledger(&c).pop().unwrap();
    assert_eq!(last, "maintenance_remove||window 3|done|window 3");
    assert_eq!(on(&data, NOW, &["list"]).lines().count(), 2);
}

#[test]
fn a_window_whose_monitors_are_gone_lists_with_none_left() {
    let data = fixture("maintenance-cli-gone");
    on(&data, NOW, &["add", "--monitor", "2", "--for", "1h"]);
    let c = open(&data);
    assert!(super::store::remove(&c, 2).unwrap());
    // It holds nothing, so it is neither active nor has a next span, as
    // doctor leaves it out.
    assert_eq!(
        on(&data, NOW, &["list"]),
        "1\tno monitor left\t2026-12-11T10:15:00Z to 2026-12-11T11:15:00Z\t-\t-\t-\t-\t-\n"
    );
    let got: Value = serde_json::from_str(&on(&data, NOW, &["list", "--json"])).unwrap();
    assert_eq!(
        (&got[0]["monitors"], &got[0]["active"], &got[0]["next"]),
        (&json!([]), &json!(false), &Value::Null)
    );
}

#[test]
fn a_window_from_a_time_for_a_length_ends_that_length_after_its_start() {
    let data = fixture("maintenance-cli-from-for");
    let args = [
        "add",
        "--project",
        "shop",
        "--from",
        "2026-12-13T02:00:00Z",
        "--for",
        "2h",
    ];
    assert_eq!(
        on(&data, NOW, &args),
        "1\t2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z\n"
    );
}

#[test]
fn list_shows_the_notice_of_a_window_and_where_a_run_was_cut() {
    let data = fixture("maintenance-cli-notice-cut");
    three(&data);
    open(&data)
        .execute_batch(
            "INSERT INTO status_pages(id,slug,title,feed_tag,created_at,changed_at)
             VALUES (1,'acme','Acme','acme.com,2026-12-07',0,0);
             INSERT INTO status_notices(id,page_id,kind,title,impact,starts_at,ends_at,
               published_at,created_at)
             VALUES (5,1,'maintenance','Database upgrade','none',1797127200000,1797134400000,0,0);
             UPDATE maintenance SET notice_id=5 WHERE id=1;",
        )
        .unwrap();
    let cut = "2026-12-13T02:30:00Z";
    assert_eq!(
        on(&data, cut, &["end", "3"]),
        format!("3\tended at {cut}\n")
    );
    let night = "2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z";
    let listed = on(&data, cut, &["list"]);
    assert_eq!(
        listed.lines().next(),
        Some(
            format!("1\tproject shop\t{night}\tactive\t{night}\t-\tnotice 5\tdb upgrade").as_str()
        )
    );
    let got: Value = serde_json::from_str(&on(&data, cut, &["list", "--json"])).unwrap();
    assert_eq!(
        (
            &got[0]["notice"],
            &got[0]["notice_published"],
            &got[0]["cut_at"]
        ),
        (&json!(5), &json!(true), &Value::Null)
    );
    assert_eq!(
        (&got[2]["notice"], &got[2]["cut_at"]),
        (&Value::Null, &json!(cut))
    );
}
