//! `davy maintenance` on an announced window, run as a person runs it at
//! literal times: the project `shop` with its monitors 1 `API` and 2
//! `Web`, and the status page `acme`, which shows only monitor 1, as
//! component 1. Each question, its answers, `--yes`, and each refusal
//! with what it wrote.

use super::checkin_store_tests::ms;
use super::maintenance::Scope;
use super::maintenance_announce::{self as announce, Announce};
use super::maintenance_cli_tests::{asked, fixture, open, rejected, written};
use super::maintenance_store::NewWindow;
use super::maintenance_store_tests::{NOW, every, ledger, number, once};
use crate::status::store::{self as status, NewComponent, NewPage};
use crate::status::{Slug, Text};
use std::path::{Path, PathBuf};

pub(super) const NIGHT: (&str, &str) = ("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z");

/// The fixture of `maintenance_cli_tests` with the page `acme`.
pub(super) fn page(name: &str) -> PathBuf {
    let data = fixture(name);
    let c = open(&data);
    let p = NewPage {
        slug: Slug::parse("acme").unwrap(),
        title: Text::parse("Acme").unwrap(),
        host: None,
    };
    let now = ms(NOW);
    assert_eq!(
        status::add_page(&c, now, "davy.example.com", &p).unwrap(),
        Ok(1)
    );
    let n = NewComponent {
        page: p.slug,
        monitor: 1,
        name: Text::parse("API").unwrap(),
        group: None,
        description: None,
        position: None,
        with_history: false,
    };
    assert_eq!(status::add_component(&c, now, &n).unwrap(), Ok(1));
    data
}

/// `davy maintenance ARGS --unstable-uptime` at `at`, with `answer` typed
/// on its terminal, or none.
pub(super) fn davy(
    data: &Path,
    at: &str,
    args: &[&str],
    answer: Option<&str>,
) -> (Result<(), String>, String, String) {
    let mut args = args.to_vec();
    args.push("--unstable-uptime");
    asked(data, at, &args, answer)
}

/// The args that add the night window of `shop` and announce it on `acme`.
pub(super) fn night(more: &[&'static str]) -> Vec<&'static str> {
    let mut args = vec![
        "add",
        "--project",
        "shop",
        "--from",
        NIGHT.0,
        "--until",
        NIGHT.1,
        "--announce",
        "acme",
        "--title",
        "Database upgrade",
        "--message",
        "The API is read-only.",
    ];
    args.extend(more);
    args
}

/// Each notice: id, start, end, published, as RFC 3339 times.
pub(super) fn notices(data: &Path) -> Vec<String> {
    let c = open(data);
    let mut q = c
        .prepare(
            "SELECT id,starts_at,ends_at,published_at IS NOT NULL FROM status_notices ORDER BY id",
        )
        .unwrap();
    q.query_map([], |r| {
        let at = |i| r.get::<_, i64>(i).map(crate::time::rfc3339_ms);
        Ok(format!(
            "{} {} {} {}",
            r.get::<_, i64>(0)?,
            at(1)?,
            at(2)?,
            r.get::<_, bool>(3)?
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// Each update of notice 1, published ones first: its state, whether it
/// is published, and its text.
pub(super) fn updates(data: &Path) -> Vec<String> {
    let c = open(data);
    status::updates(&c, 1)
        .unwrap()
        .iter()
        .map(|u| {
            let published = u.published_at.is_some();
            format!("{} {published} {}", u.state.as_str(), u.body.as_str())
        })
        .collect()
}

/// Adds window 1 of `shop` from [`NOW`] for 2h, announced on `acme` with
/// its notice 1 published.
pub(super) fn announced(name: &str) -> PathBuf {
    let data = page(name);
    let args = [
        "add",
        "--project",
        "shop",
        "--for",
        "2h",
        "--announce",
        "acme",
        "--title",
        "Database upgrade",
        "--message",
        "The API is read-only.",
        "--yes",
    ];
    let (result, _, _) = davy(&data, NOW, &args, None);
    result.unwrap();
    assert_eq!(
        notices(&data),
        ["1 2026-12-11T10:15:00Z 2026-12-11T12:15:00Z true"]
    );
    data
}

#[test]
fn add_announce_publishes_its_notice_after_the_question() {
    let data = page("announce-yes");
    let (result, out, err) = davy(&data, NOW, &night(&[]), Some("y\n"));
    result.unwrap();
    assert_eq!(
        out,
        format!(
            "published update 1 of maintenance 1 on status page acme\n1\t{} to {}\n",
            NIGHT.0, NIGHT.1
        )
    );
    assert!(
        err.ends_with("publish it and add the window? [y/N] "),
        "{err}"
    );
    assert!(err.contains("Database upgrade"), "{err}");
    assert_eq!(notices(&data), [format!("1 {} {} true", NIGHT.0, NIGHT.1)]);
    let shows: String = open(&data)
        .query_row(
            "SELECT n.kind||' '||n.impact||' '||nc.component_id||' '||nc.effect
             FROM status_notices n JOIN status_notice_components nc ON nc.notice_id=n.id",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(shows, "maintenance none 1 under_maintenance");
    assert_eq!(
        number(&open(&data), "SELECT notice_id FROM maintenance WHERE id=1"),
        1
    );
    assert_eq!(
        ledger(&open(&data)),
        [
            // The window's row is written as its transaction commits, after
            // the publish it holds.
            "status_draft||status page acme|done|drafted the maintenance \"Database upgrade\""
                .to_owned(),
            "status_publish||draft 1|done|published".to_owned(),
            format!(
                "maintenance_add|shop|window 1|done|{} to {}, project shop",
                NIGHT.0, NIGHT.1
            ),
        ]
    );
}

#[test]
fn add_announce_with_a_no_adds_no_window_and_discards_its_draft() {
    let data = page("announce-no");
    let (result, out, _) = davy(&data, NOW, &night(&[]), Some("n\n"));
    assert_eq!(
        result.unwrap_err(),
        "not published, so no window is added and draft 1 is discarded"
    );
    assert_eq!(out, "");
    assert_eq!(notices(&data), Vec::<String>::new());
    assert_eq!(number(&open(&data), "SELECT count(*) FROM maintenance"), 0);
    let actions: Vec<String> = ledger(&open(&data))
        .iter()
        .map(|l| l.split('|').next().unwrap().to_owned())
        .collect();
    assert_eq!(actions, ["status_draft", "status_discard"]);
}

/// The args that add a window of monitor `monitor` from [`NOW`] for 2h
/// and announce it on `page` as `title`, with `more` after them.
fn soon(
    monitor: &'static str,
    page: &'static str,
    title: &'static str,
    more: &[&'static str],
) -> Vec<&'static str> {
    let mut args = vec![
        "add",
        "--monitor",
        monitor,
        "--for",
        "2h",
        "--announce",
        page,
        "--title",
        title,
        "--message",
        "Down for a bit.",
    ];
    args.extend(more);
    args
}

/// A refused `add --announce` and the only ledger row it leaves.
struct Refusal {
    args: Vec<&'static str>,
    answer: Option<&'static str>,
    why: &'static str,
    row: Option<&'static str>,
}

#[test]
fn add_announce_refusals_write_nothing_but_their_ledger_row() {
    let cases = [
        Refusal {
            args: night(&[]),
            answer: None,
            why: "davy maintenance add --announce asks before it publishes, \
                  and there is no terminal to ask on: add --yes to publish",
            row: None,
        },
        Refusal {
            args: soon("2", "acme", "Web", &["--yes"]),
            answer: None,
            why: "the window covers no component of status page acme",
            row: Some(
                "maintenance_add|shop||error|2026-12-11T10:15:00Z to 2026-12-11T12:15:00Z, \
                 monitors 2; the window covers no component of status page acme",
            ),
        },
        Refusal {
            args: soon("1", "nope", "API", &[]),
            answer: Some("y\n"),
            why: "no status page nope",
            row: Some(
                "maintenance_add|shop||error|2026-12-11T10:15:00Z to 2026-12-11T12:15:00Z, \
                 monitors 1; no status page nope",
            ),
        },
        Refusal {
            args: soon("1", "acme", " ", &["--yes"]),
            answer: None,
            why: "--title: the text holds 0 characters, not 1 to 120",
            row: None,
        },
    ];
    for (i, case) in cases.into_iter().enumerate() {
        let data = page(&format!("announce-refused-{i}"));
        let (result, out, _) = davy(&data, NOW, &case.args, case.answer);
        assert_eq!(result.unwrap_err(), case.why);
        assert_eq!(out, "", "{}", case.why);
        let c = open(&data);
        let count = |table| number(&c, &format!("SELECT count(*) FROM {table}"));
        assert_eq!(
            (count("maintenance"), count("status_notices")),
            (0, 0),
            "{}",
            case.why
        );
        assert_eq!(ledger(&c), Vec::from_iter(case.row), "{}", case.why);
    }
}

#[test]
fn clap_takes_announce_only_with_a_title_and_a_message_and_once() {
    use clap::error::ErrorKind;
    let base = ["add", "--project", "shop", "--for", "1h"];
    let cases: [(&[&str], ErrorKind); 4] = [
        (
            &["--announce", "acme", "--title", "T"],
            ErrorKind::MissingRequiredArgument,
        ),
        (&["--title", "T"], ErrorKind::MissingRequiredArgument),
        (&["--yes"], ErrorKind::MissingRequiredArgument),
        (
            &[
                "--cron",
                "0 3 * * SUN",
                "--announce",
                "acme",
                "--title",
                "T",
                "--message",
                "M",
            ],
            ErrorKind::ArgumentConflict,
        ),
    ];
    for (more, kind) in cases {
        let mut args = base.to_vec();
        args.extend(more);
        assert_eq!(rejected(&args).kind(), kind, "{more:?}");
    }
}

#[test]
fn end_asks_to_publish_the_notice_as_completed() {
    let data = announced("announce-end");
    let at = "2026-12-11T10:45:00Z";
    let (result, out, _) = davy(&data, at, &["end", "1"], None);
    assert_eq!(
        result.unwrap_err(),
        "window 1 is announced, so davy maintenance end asks before it publishes, \
         and there is no terminal to ask on: add --yes to publish the update of its notice"
    );
    assert_eq!(out, "");
    assert_eq!(
        number(&open(&data), "SELECT ends_at FROM maintenance WHERE id=1"),
        ms("2026-12-11T12:15:00Z")
    );
    let (result, out, err) = davy(&data, at, &["end", "1"], Some("y\n"));
    result.unwrap();
    assert_eq!(
        out,
        format!("1\tended at {at}\npublished update 2 of maintenance 1 on status page acme\n")
    );
    assert!(err.ends_with("publish it? [y/N] "), "{err}");
    assert_eq!(
        notices(&data),
        [format!("1 2026-12-11T10:15:00Z {at} true")]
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
fn edit_publishes_the_new_end_and_a_no_leaves_the_spans_apart() {
    let data = announced("announce-edit");
    let at = "2026-12-11T10:30:00Z";
    let args = ["edit", "1", "--until", "2026-12-11T13:00:00Z", "--yes"];
    let (result, out, _) = davy(&data, at, &args, None);
    result.unwrap();
    assert_eq!(
        out,
        "1\t2026-12-11T10:15:00Z to 2026-12-11T13:00:00Z\n\
         published update 2 of maintenance 1 on status page acme\n"
    );
    let shown = "2026-12-11T10:15:00Z to 2026-12-11T13:00:00Z";
    assert_eq!(
        notices(&data),
        ["1 2026-12-11T10:15:00Z 2026-12-11T13:00:00Z true"]
    );
    let args = [
        "edit",
        "1",
        "--until",
        "2026-12-11T14:00:00Z",
        "--message",
        "Later.",
    ];
    let (result, out, err) = davy(&data, at, &args, Some("n\n"));
    result.unwrap();
    assert_eq!(out, "1\t2026-12-11T10:15:00Z to 2026-12-11T14:00:00Z\n");
    assert!(
        err.ends_with(
            "publish it? [y/N] not published, and draft 3 is discarded, so notice 1 does not \
             show 2026-12-11T10:15:00Z to 2026-12-11T14:00:00Z\n"
        ),
        "{err}"
    );
    assert_eq!(
        updates(&data),
        [
            "in_progress true The API is read-only.",
            "in_progress true This maintenance now ends at 2026-12-11T13:00:00Z.",
        ]
    );
    let (result, listed, _) = davy(&data, at, &["list"], None);
    result.unwrap();
    assert_eq!(
        listed,
        format!(
            "1\tproject shop\t2026-12-11T10:15:00Z to 2026-12-11T14:00:00Z\tactive\t\
             2026-12-11T10:15:00Z to 2026-12-11T14:00:00Z\t-\tnotice 1 shows {shown}\t-\n"
        )
    );
    let (result, json, _) = davy(&data, at, &["list", "--json"], None);
    result.unwrap();
    let got: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        (&got[0]["notice"], &got[0]["notice_span"]),
        (
            &serde_json::json!(1),
            &serde_json::json!({"from": "2026-12-11T10:15:00Z", "until": "2026-12-11T13:00:00Z"})
        )
    );
}

#[test]
fn message_needs_a_published_notice_and_a_refused_draft_names_both() {
    let data = page("announce-message");
    let (result, _, _) = davy(
        &data,
        NOW,
        &["add", "--project", "shop", "--for", "2h"],
        None,
    );
    result.unwrap();
    let args = ["edit", "1", "--for", "3h", "--message", "Later."];
    let (result, _, _) = davy(&data, NOW, &args, None);
    assert_eq!(
        result.unwrap_err(),
        "window 1 has no published notice, so --message has nothing to update"
    );
    assert_eq!(ledger(&open(&data)).len(), 1);
    // A window that is not announced asks nothing, --yes or not.
    let (result, out, _) = davy(&data, NOW, &["edit", "1", "--for", "3h", "--yes"], None);
    result.unwrap();
    assert_eq!(out, "1\t2026-12-11T10:15:00Z to 2026-12-11T13:15:00Z\n");
    // A missing window is the store's to refuse, with its ledger row.
    let (result, _, _) = davy(&data, NOW, &["end", "9", "--message", "Done."], None);
    assert_eq!(result.unwrap_err(), "no maintenance window 9");

    let data = announced("announce-refused-update");
    let c = open(&data);
    c.execute("UPDATE status_notices SET kind='incident' WHERE id=1", [])
        .unwrap();
    let (result, out, _) = davy(&data, "2026-12-11T10:45:00Z", &["end", "1", "--yes"], None);
    assert_eq!(
        result.unwrap_err(),
        "window 1 changed, but its notice 1 did not: an incident cannot be completed"
    );
    assert_eq!(out, "1\tended at 2026-12-11T10:45:00Z\n");
}

/// What `add --announce acme` drafts for `w` at [`NOW`] before it asks,
/// with no window added yet.
pub(super) fn drafted(data: &Path, w: &NewWindow) -> Result<status::Preview, String> {
    let a = Announce {
        page: Slug::parse("acme").unwrap(),
        title: Text::parse("Database upgrade").unwrap(),
        body: Text::parse("The API is read-only.").unwrap(),
        yes: false,
    };
    announce::draft_for(&open(data), ms(NOW), w, &a).unwrap()
}

#[test]
fn a_recurring_window_cannot_announce_and_writes_only_its_ledger_row() {
    let data = page("announce-recurring");
    let sunday = every(
        Scope::Project(1),
        "0 2 * * 0",
        "UTC",
        std::time::Duration::from_secs(7200),
    );
    assert_eq!(
        drafted(&data, &sunday).map(|_| ()),
        Err(
            "a recurring window cannot announce, as a status maintenance notice is one span"
                .to_owned()
        )
    );
    let c = open(&data);
    assert_eq!(number(&c, "SELECT count(*) FROM maintenance"), 0);
    assert_eq!(number(&c, "SELECT count(*) FROM status_notices"), 0);
    assert_eq!(
        ledger(&c),
        [
            "maintenance_add|shop||error|cron 0 2 * * 0 UTC for 2h, project shop; \
          a recurring window cannot announce, as a status maintenance notice is one span"
        ]
    );
}

#[test]
fn a_window_whose_notice_is_a_draft_asks_nothing_on_edit_and_lists_it_as_a_draft() {
    let data = page("announce-draft");
    let w = once(Scope::Project(1), NOW, "2026-12-11T12:15:00Z");
    assert_eq!(drafted(&data, &w).map(|p| (p.draft, p.notice)), Ok((1, 1)));
    // Only a draft is left where the question was never answered.
    assert_eq!(number(&open(&data), "SELECT count(*) FROM maintenance"), 0);
    // add --announce links a window to its notice only as it publishes,
    // so a window with a draft notice is one written by hand.
    let (result, _, _) = davy(
        &data,
        NOW,
        &["add", "--project", "shop", "--for", "3h"],
        None,
    );
    result.unwrap();
    open(&data)
        .execute("UPDATE maintenance SET notice_id=1 WHERE id=1", [])
        .unwrap();
    let (result, listed, _) = davy(&data, NOW, &["list"], None);
    result.unwrap();
    assert_eq!(
        listed,
        "1\tproject shop\t2026-12-11T10:15:00Z to 2026-12-11T13:15:00Z\tactive\t\
         2026-12-11T10:15:00Z to 2026-12-11T13:15:00Z\t-\tdraft notice 1 shows \
         2026-12-11T10:15:00Z to 2026-12-11T12:15:00Z\t-\n"
    );
    let (result, json, _) = davy(&data, NOW, &["list", "--json"], None);
    result.unwrap();
    let got: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        (&got[0]["notice"], &got[0]["notice_published"]),
        (&serde_json::json!(1), &serde_json::json!(false))
    );
    // No reader sees a draft, so there is nothing to ask to update.
    let (result, out, err) = davy(&data, NOW, &["edit", "1", "--for", "2h"], None);
    result.unwrap();
    assert_eq!(
        (out.as_str(), err.as_str()),
        ("1\t2026-12-11T10:15:00Z to 2026-12-11T12:15:00Z\n", "")
    );
    let (result, listed, _) = davy(&data, NOW, &["list"], None);
    result.unwrap();
    assert!(listed.ends_with("\t-\tdraft notice 1\t-\n"), "{listed}");
    assert_eq!(
        notices(&data),
        ["1 2026-12-11T10:15:00Z 2026-12-11T12:15:00Z false"]
    );
}

/// A stdout that is closed, as a pipe whose reader went away.
struct Closed;

impl std::io::Write for Closed {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn add_announce_keeps_the_window_of_a_notice_out_before_stdout_failed() {
    let data = page("announce-closed");
    let mut args = night(&["--yes"]);
    args.push("--unstable-uptime");
    let (result, _) = written(&data, NOW, &args, None, &mut Closed);
    assert_eq!(result.unwrap_err(), "broken pipe");
    assert_eq!(notices(&data), [format!("1 {} {} true", NIGHT.0, NIGHT.1)]);
    assert_eq!(
        number(&open(&data), "SELECT notice_id FROM maintenance WHERE id=1"),
        1
    );
}
