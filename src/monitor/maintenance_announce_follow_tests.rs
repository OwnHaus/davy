//! `edit`, `end` and `remove` of an announced window, on the fixture of
//! `maintenance_announce_tests`: `remove` and its question, a notice
//! that already reads completed, a `--message` that is refused before
//! the window changes, a "no", and a question that fails or meets an
//! update published while it waits.

use super::checkin_store_tests::ms;
use super::maintenance_announce_edge_tests::during;
use super::maintenance_announce_tests::{NIGHT, announced, davy, night, notices, page, updates};
use super::maintenance_cli_tests::open;
use super::maintenance_store_tests::{ledger, number};
use crate::ledger::Who;
use crate::status::store::{self as status, NewUpdate};
use crate::status::{Change, NoticeState, Text};
use std::path::Path;

/// Publishes an update of notice 1 at `at`, as `davy status update 1`
/// does.
fn published(data: &Path, at: &str, state: NoticeState, body: &str) {
    let c = open(data);
    let u = NewUpdate {
        notice: 1,
        state,
        body: Text::parse(body).unwrap(),
        change: Change::default(),
    };
    let p = status::draft_update(&c, &Who::Cli, ms(at), &u)
        .unwrap()
        .unwrap();
    status::publish(&c, &Who::Cli, ms(at), p.draft, &p.digest, false)
        .unwrap()
        .unwrap();
}

fn windows(data: &Path) -> i64 {
    number(&open(data), "SELECT count(*) FROM maintenance")
}

fn ends_at(data: &Path) -> i64 {
    number(&open(data), "SELECT ends_at FROM maintenance WHERE id=1")
}

#[test]
fn remove_asks_to_publish_the_notice_as_called_off_before_its_start() {
    let data = page("announce-remove");
    let (result, _, _) = davy(&data, "2026-12-11T10:15:00Z", &night(&["--yes"]), None);
    result.unwrap();
    let at = "2026-12-12T09:00:00Z";
    let (result, out, _) = davy(&data, at, &["remove", "1"], None);
    assert_eq!(
        result.unwrap_err(),
        "window 1 is announced, so davy maintenance remove asks before it publishes, \
         and there is no terminal to ask on: add --yes to publish the update of its notice"
    );
    assert_eq!((out.as_str(), windows(&data)), ("", 1));
    let (result, out, err) = davy(&data, at, &["remove", "1"], Some("y\n"));
    result.unwrap();
    assert_eq!(
        out,
        "published update 2 of maintenance 1 on status page acme\n"
    );
    assert!(
        err.ends_with("publish it and remove window 1? [y/N] "),
        "{err}"
    );
    assert_eq!(windows(&data), 0);
    // Completed ahead of its start, the notice keeps no time at all.
    assert_eq!(notices(&data), [format!("1 {} {} true", NIGHT.0, NIGHT.0)]);
    assert_eq!(
        updates(&data),
        [
            "scheduled true The API is read-only.",
            "completed true This maintenance is cancelled.",
        ]
    );
    let rows = ledger(&open(&data));
    assert_eq!(
        rows[rows.len() - 3..],
        [
            "status_draft||notice 1|done|drafted an update",
            "status_publish||draft 2|done|published",
            &format!(
                "maintenance_remove|shop|window 1|done|{} to {}, project shop",
                NIGHT.0, NIGHT.1
            ),
        ]
    );
}

#[test]
fn remove_with_a_no_removes_the_window_and_names_what_tells_readers() {
    let data = announced("announce-remove-no");
    let at = "2026-12-11T10:45:00Z";
    let (result, out, err) = davy(&data, at, &["remove", "1"], Some("n\n"));
    result.unwrap();
    assert_eq!(out, "");
    assert!(
        err.ends_with(&format!(
            "publish it and remove window 1? [y/N] not published, and draft 2 is discarded, \
             so notice 1 still shows 2026-12-11T10:15:00Z to 2026-12-11T12:15:00Z; to tell its \
             readers, davy status update 1 --state completed --message \
             \"This maintenance is complete.\" --data {}\n",
            data.display()
        )),
        "{err}"
    );
    assert_eq!(windows(&data), 0);
    assert_eq!(updates(&data), ["in_progress true The API is read-only."]);
}

#[test]
fn remove_keeps_the_window_when_its_update_is_not_published() {
    let data = announced("announce-remove-kept");
    let at = "2026-12-11T10:45:00Z";
    let change = || {
        open(&data)
            .execute("UPDATE status_updates SET body='Changed.' WHERE id=2", [])
            .unwrap();
    };
    let args = ["remove", "1", "--message", "Done early."];
    let (result, out, _) = during(&data, at, &args, b"y\n", change);
    assert_eq!(
        result.unwrap_err(),
        "the draft changed, read it again; window 1 is kept and draft 2 is discarded"
    );
    assert_eq!((out.as_str(), windows(&data)), ("", 1));
    let (result, _, _) = during(&data, at, &args, b"\xff\n", || ());
    assert_eq!(
        result.unwrap_err(),
        "window 1 is kept and draft 3 is discarded: stream did not contain valid UTF-8"
    );
    assert_eq!(windows(&data), 1);
    assert_eq!(updates(&data), ["in_progress true The API is read-only."]);
    let (result, out, err) = davy(&data, at, &["remove", "1", "--yes"], None);
    result.unwrap();
    assert_eq!(
        (out.as_str(), err.as_str()),
        (
            "published update 4 of maintenance 1 on status page acme\n",
            ""
        )
    );
    assert_eq!(
        updates(&data),
        [
            "in_progress true The API is read-only.",
            "completed true This maintenance is complete.",
        ]
    );
}

#[test]
fn remove_at_the_start_of_a_window_completes_its_notice() {
    let data = page("announce-remove-start");
    let (result, _, _) = davy(&data, "2026-12-11T10:15:00Z", &night(&["--yes"]), None);
    result.unwrap();
    let (result, _, _) = davy(&data, NIGHT.0, &["remove", "1", "--yes"], None);
    result.unwrap();
    assert_eq!(
        updates(&data),
        [
            "scheduled true The API is read-only.",
            "completed true This maintenance is complete.",
        ]
    );
}

#[test]
fn a_notice_that_reads_completed_is_not_asked_about_again() {
    let data = announced("announce-over");
    published(
        &data,
        "2026-12-11T10:30:00Z",
        NoticeState::Completed,
        "Done early.",
    );
    // From the very millisecond it ended.
    let at = "2026-12-11T10:30:00Z";
    let over = "notice 1 reads completed since 2026-12-11T10:30:00Z";
    let args = ["edit", "1", "--for", "3h", "--message", "Later."];
    let (result, _, _) = davy(&data, at, &args, None);
    assert_eq!(
        result.unwrap_err(),
        format!("{over}, so --message has nothing to update")
    );
    assert_eq!(ends_at(&data), ms("2026-12-11T12:15:00Z"));
    let (result, out, err) = davy(&data, at, &["edit", "1", "--for", "3h"], None);
    result.unwrap();
    assert_eq!(
        (out.as_str(), err),
        (
            "1\t2026-12-11T10:15:00Z to 2026-12-11T13:15:00Z\n",
            format!("{over}, so nothing is published\n")
        )
    );
    let (result, out, err) = davy(&data, at, &["end", "1"], None);
    result.unwrap();
    assert_eq!(
        (out.as_str(), err),
        (
            "1\tended at 2026-12-11T10:30:00Z\n",
            format!("{over}, so nothing is published\n")
        )
    );
    let (result, out, err) = davy(&data, at, &["remove", "1"], None);
    result.unwrap();
    assert_eq!(
        (out.as_str(), err),
        ("", format!("{over}, so nothing is published\n"))
    );
    assert_eq!(windows(&data), 0);
    assert_eq!(
        updates(&data),
        [
            "in_progress true The API is read-only.",
            "completed true Done early.",
        ]
    );
}

#[test]
fn a_message_that_is_refused_leaves_the_window_as_it_was() {
    let data = announced("announce-bad-message");
    let at = "2026-12-11T10:45:00Z";
    let rows = ledger(&open(&data)).len();
    for args in [
        &["edit", "1", "--for", "3h", "--message", " ", "--yes"][..],
        &["end", "1", "--message", " ", "--yes"],
        &["remove", "1", "--message", " ", "--yes"],
    ] {
        let (result, out, _) = davy(&data, at, args, None);
        assert_eq!(
            result.unwrap_err(),
            "--message: the text holds 0 characters, not 1 to 2000",
            "{args:?}"
        );
        assert_eq!(out, "");
        assert_eq!(ends_at(&data), ms("2026-12-11T12:15:00Z"), "{args:?}");
        assert_eq!(ledger(&open(&data)).len(), rows, "{args:?}");
    }
}

#[test]
fn end_with_a_no_keeps_the_end_and_names_the_span_its_notice_lacks() {
    let data = announced("announce-end-no");
    let at = "2026-12-11T10:45:00Z";
    let (result, out, err) = davy(&data, at, &["end", "1"], Some("n\n"));
    result.unwrap();
    assert_eq!(out, format!("1\tended at {at}\n"));
    assert!(
        err.ends_with(
            "publish it? [y/N] not published, and draft 2 is discarded, so notice 1 does not \
             show 2026-12-11T10:15:00Z to 2026-12-11T10:45:00Z\n"
        ),
        "{err}"
    );
    assert_eq!(ends_at(&data), ms(at));
    assert_eq!(updates(&data), ["in_progress true The API is read-only."]);
}

#[test]
fn an_update_published_while_the_question_waits_keeps_the_stale_draft() {
    let data = announced("announce-stale");
    let at = "2026-12-11T10:30:00Z";
    let meanwhile = || published(&data, at, NoticeState::InProgress, "Still going.");
    let args = ["edit", "1", "--until", "2026-12-11T13:00:00Z"];
    let (result, _, err) = during(&data, at, &args, b"y\n", meanwhile);
    assert_eq!(
        result.unwrap_err(),
        "window 1 changed, but its notice 1 did not: update 3 of notice 1 was published \
         after draft 2, so read it first; davy status publish --force publishes the draft anyway"
    );
    assert!(err.contains("Still going."), "{err}");
    assert_eq!(
        updates(&data),
        [
            "in_progress true The API is read-only.",
            "in_progress true Still going.",
            "in_progress false This maintenance now ends at 2026-12-11T13:00:00Z.",
        ]
    );
}

#[test]
fn an_answer_that_cannot_be_read_discards_the_update_and_says_so() {
    let data = announced("announce-follow-unreadable");
    let at = "2026-12-11T10:30:00Z";
    let args = ["edit", "1", "--until", "2026-12-11T13:00:00Z"];
    let (result, out, _) = during(&data, at, &args, b"\xff\n", || ());
    assert_eq!(
        result.unwrap_err(),
        "window 1 changed, but its notice 1 did not: draft 2 is discarded: \
         stream did not contain valid UTF-8"
    );
    assert_eq!(out, "1\t2026-12-11T10:15:00Z to 2026-12-11T13:00:00Z\n");
    assert_eq!(updates(&data), ["in_progress true The API is read-only."]);
}
