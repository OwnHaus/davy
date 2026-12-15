//! `davy maintenance add --announce` at its edges, on the fixture of
//! `maintenance_announce_tests`: what is left when the question is cut
//! off, fails or meets a change made while it waits, the components a
//! notice names, and `--yes`, which shows nothing.

use super::checkin_store_tests::ms;
use super::maintenance_announce_tests::{NIGHT, davy, night, notices, page};
use super::maintenance_cli_tests::{open, typed};
use super::maintenance_store_tests::{NOW, ledger, monitor, number, rows};
use crate::status::store::{self as status, NewComponent, NewPage};
use crate::status::{Slug, Text};
use std::io::{BufRead, Cursor, Read};
use std::path::{Path, PathBuf};

/// A terminal on which `then` happens while the question waits, before
/// `typed` is read: another process, or a person pressing Ctrl-C.
pub(super) struct Meanwhile<F: FnOnce()> {
    then: Option<F>,
    typed: Cursor<Vec<u8>>,
}

impl<F: FnOnce()> Meanwhile<F> {
    fn wait(&mut self) {
        if let Some(then) = self.then.take() {
            then();
        }
    }
}

impl<F: FnOnce()> Read for Meanwhile<F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.wait();
        self.typed.read(buf)
    }
}

impl<F: FnOnce()> BufRead for Meanwhile<F> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.wait();
        self.typed.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        self.typed.consume(n);
    }
}

/// `davy maintenance ARGS` at `at`, where `then`
/// happens while the question waits and `answer` is typed after it.
pub(super) fn during(
    data: &Path,
    at: &str,
    args: &[&str],
    answer: &[u8],
    then: impl FnOnce(),
) -> (Result<(), String>, String, String) {
    let mut terminal = Meanwhile {
        then: Some(then),
        typed: Cursor::new(answer.to_vec()),
    };
    let mut out = Vec::new();
    let (result, err) = typed(data, at, args, Some(&mut terminal), &mut out);
    (result, String::from_utf8(out).unwrap(), err)
}

/// The action of each ledger row, oldest first.
fn actions(data: &Path) -> Vec<String> {
    ledger(&open(data))
        .iter()
        .map(|l| l.split('|').next().unwrap().to_owned())
        .collect()
}

fn windows(data: &Path) -> i64 {
    number(&open(data), "SELECT count(*) FROM maintenance")
}

#[test]
fn ctrl_c_at_the_question_leaves_the_draft_and_no_window() {
    let data = page("announce-interrupted");
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        during(&data, NOW, &night(&[]), b"y\n", || panic!("Ctrl-C"))
    }));
    assert!(run.is_err());
    // The window comes only with a published notice, so nothing holds
    // alerts while readers were told nothing.
    assert_eq!(windows(&data), 0);
    assert_eq!(notices(&data), [format!("1 {} {} false", NIGHT.0, NIGHT.1)]);
    assert_eq!(actions(&data), ["status_draft"]);
}

#[test]
fn a_draft_discarded_meanwhile_is_named_as_not_discarded_by_the_command() {
    let data = page("announce-discarded-meanwhile");
    let gone = || {
        let c = open(&data);
        status::discard(&c, &crate::ledger::Who::Cli, 1)
            .unwrap()
            .unwrap();
    };
    let (result, _, _) = during(&data, NOW, &night(&[]), b"n\n", gone);
    assert_eq!(
        result.unwrap_err(),
        "not published, so no window is added and draft 1 is not discarded (no draft 1)"
    );
    assert_eq!((windows(&data), notices(&data)), (0, Vec::<String>::new()));
    assert_eq!(actions(&data), ["status_draft", "status_discard"]);
}

#[test]
fn an_answer_that_cannot_be_read_discards_the_draft_and_adds_no_window() {
    let data = page("announce-unreadable");
    let (result, out, err) = during(&data, NOW, &night(&[]), b"\xff\n", || ());
    assert_eq!(
        result.unwrap_err(),
        "no window is added and draft 1 is discarded: stream did not contain valid UTF-8"
    );
    assert_eq!(out, "");
    assert!(
        err.contains("draft 1 of maintenance 1 on status page acme"),
        "{err}"
    );
    assert_eq!((windows(&data), notices(&data)), (0, Vec::<String>::new()));
    assert_eq!(actions(&data), ["status_draft", "status_discard"]);
}

#[test]
fn a_discard_that_fails_names_the_kept_draft_and_the_first_error() {
    let data = page("announce-discard-fails");
    open(&data)
        .execute_batch(
            "CREATE TRIGGER held BEFORE DELETE ON status_updates
             BEGIN SELECT RAISE(ABORT,'held'); END",
        )
        .unwrap();
    let (result, _, _) = during(&data, NOW, &night(&[]), b"\xff\n", || ());
    assert_eq!(
        result.unwrap_err(),
        "no window is added and draft 1 is kept, as its discard failed \
         (the database refused the change: held): stream did not contain valid UTF-8"
    );
    let (result, _, _) = during(&data, NOW, &night(&[]), b"n\n", || ());
    assert_eq!(
        result.unwrap_err(),
        "not published, so no window is added and draft 2 is kept, as its discard failed \
         (the database refused the change: held)"
    );
    assert_eq!(windows(&data), 0);
    assert_eq!(notices(&data).len(), 2);
}

#[test]
fn a_window_that_fails_to_be_written_takes_back_its_publish() {
    let data = page("announce-insert-fails");
    open(&data)
        .execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON maintenance
             BEGIN SELECT RAISE(ABORT,'full'); END",
        )
        .unwrap();
    let (result, out, _) = during(&data, NOW, &night(&[]), b"y\n", || ());
    assert_eq!(
        result.unwrap_err(),
        "no window is added and draft 1 is discarded: the database refused the change: full"
    );
    assert_eq!(out, "");
    assert_eq!((windows(&data), notices(&data)), (0, Vec::<String>::new()));
    assert_eq!(actions(&data), ["status_draft", "status_discard"]);
}

#[test]
fn a_draft_changed_while_the_question_waits_is_not_published() {
    let data = page("announce-changed");
    let change = || {
        open(&data)
            .execute("UPDATE status_updates SET body='Changed.' WHERE id=1", [])
            .unwrap();
    };
    let (result, out, _) = during(&data, NOW, &night(&[]), b"y\n", change);
    assert_eq!(
        result.unwrap_err(),
        "the draft changed, read it again; no window is added and draft 1 is discarded"
    );
    assert_eq!(out, "");
    assert_eq!((windows(&data), notices(&data)), (0, Vec::<String>::new()));
    assert_eq!(
        ledger(&open(&data))[1..],
        [
            "status_publish||draft 1|error|published; the draft changed, read it again",
            &format!(
                "maintenance_add|shop||error|{} to {}, project shop; \
                 the draft changed, read it again",
                NIGHT.0, NIGHT.1
            ),
            "status_discard||draft 1|done|discarded",
        ]
    );
}

#[test]
fn windows_added_while_the_question_waits_count_against_the_limit() {
    let data = page("announce-full");
    let fill = || {
        let c = open(&data);
        for _ in 0..100 {
            c.execute(
                "INSERT INTO maintenance(scope,project_id,starts_at,ends_at,created_at)
                 VALUES('project',1,?1,?2,?1)",
                (ms(NOW), ms(NIGHT.1)),
            )
            .unwrap();
        }
    };
    let (result, _, _) = during(&data, NOW, &night(&[]), b"y\n", fill);
    assert_eq!(
        result.unwrap_err(),
        "a data directory holds at most 100 maintenance windows; \
         no window is added and draft 1 is discarded"
    );
    assert_eq!(
        (windows(&data), notices(&data)),
        (100, Vec::<String>::new())
    );
    assert_eq!(
        actions(&data),
        ["status_draft", "maintenance_add", "status_discard"]
    );
}

#[test]
fn yes_publishes_without_showing_the_preview() {
    let data = page("announce-quiet");
    let (result, out, err) = davy(&data, NOW, &night(&["--yes"]), None);
    result.unwrap();
    assert_eq!(err, "");
    assert_eq!(
        out,
        format!(
            "published update 1 of maintenance 1 on status page acme\n1\t{} to {}\n",
            NIGHT.0, NIGHT.1
        )
    );
}

/// The page `acme` of [`page`], with component 2 of monitor 3 `Feed` of
/// `blog` and component 3 of monitor 2, and the page `beta`, whose
/// component 4 shows monitor 1.
fn wide(name: &str) -> PathBuf {
    let data = page(name);
    let c = open(&data);
    assert_eq!(monitor(&c, 2, "Feed"), 3);
    let beta = NewPage {
        slug: Slug::parse("beta").unwrap(),
        title: Text::parse("Beta").unwrap(),
        host: None,
    };
    assert_eq!(
        status::add_page(&c, ms(NOW), "davy.example.com", &beta).unwrap(),
        Ok(2)
    );
    for (page, monitor, id) in [("acme", 3, 2), ("acme", 2, 3), ("beta", 1, 4)] {
        let n = NewComponent {
            page: Slug::parse(page).unwrap(),
            monitor,
            name: Text::parse("Part").unwrap(),
            group: None,
            description: None,
            position: None,
            with_history: false,
        };
        assert_eq!(status::add_component(&c, ms(NOW), &n).unwrap(), Ok(id));
    }
    data
}

#[test]
fn a_notice_names_the_components_of_its_page_whose_monitors_the_window_covers() {
    let data = wide("announce-components");
    let cases: [(&[&str], &str); 3] = [
        (&["--project", "shop"], "1,3"),
        (&["--monitor", "1"], "1"),
        (&["--monitor", "2"], "3"),
    ];
    for (i, (scope, named)) in cases.into_iter().enumerate() {
        let mut args = vec!["add"];
        args.extend(scope);
        args.extend([
            "--for",
            "1h",
            "--announce",
            "acme",
            "--title",
            "Upgrade",
            "--message",
            "Down for a bit.",
            "--yes",
        ]);
        let (result, _, _) = davy(&data, NOW, &args, None);
        result.unwrap();
        let notice = i + 1;
        let got = rows(
            &open(&data),
            &format!(
                "SELECT group_concat(component_id) FROM (SELECT component_id
                 FROM status_notice_components WHERE notice_id={notice} ORDER BY component_id)"
            ),
        );
        assert_eq!(got, [named], "{scope:?}");
    }
}

#[test]
fn said_words_what_sqlite_refused_and_keeps_every_other_cause() {
    use super::maintenance_announce::said;
    use anyhow::Context as _;
    let c = rusqlite::Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE t(x INTEGER NOT NULL UNIQUE); INSERT INTO t VALUES(1)")
        .unwrap();
    let raised = c
        .execute_batch("CREATE TRIGGER no BEFORE INSERT ON t BEGIN SELECT RAISE(ABORT,'no'); END")
        .and_then(|()| c.execute("INSERT INTO t VALUES(2)", []));
    let e = anyhow::Error::from(raised.unwrap_err()).context("adding");
    assert_eq!(said(&e), "adding: the database refused the change: no");
    let bare = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
        None,
    );
    assert_eq!(
        said(&anyhow::Error::from(bare)),
        "the database refused the change"
    );
    let plain = Err::<(), _>(std::io::Error::other("closed")).context("writing");
    assert_eq!(said(&plain.unwrap_err()), "writing: closed");
}

/// The error SQLite gives with `code` and message `why`, under `adding`.
fn failed(code: std::ffi::c_int, why: Option<&str>) -> String {
    use anyhow::Context as _;
    let e = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), why.map(Into::into));
    let e = Err::<(), _>(e).context("adding").unwrap_err();
    super::maintenance_announce::said(&e)
}

#[test]
fn said_tells_a_busy_or_full_database_from_a_refused_change() {
    use rusqlite::ffi::{SQLITE_BUSY, SQLITE_FULL, SQLITE_LOCKED};
    let busy = "adding: the database is busy with another write, run the command again";
    assert_eq!(failed(SQLITE_BUSY, Some("database is locked")), busy);
    assert_eq!(failed(SQLITE_BUSY, None), busy);
    assert_eq!(
        failed(SQLITE_LOCKED, Some("database table is locked")),
        busy
    );
    let full = "adding: the disk of the database is full, free space and run the command again";
    assert_eq!(failed(SQLITE_FULL, Some("database or disk is full")), full);
    assert_eq!(failed(SQLITE_FULL, None), full);
}

#[test]
fn said_names_what_failed_when_sqlite_gives_no_message() {
    use rusqlite::ffi::{SQLITE_CONSTRAINT, SQLITE_IOERR, SQLITE_MISUSE, SQLITE_READONLY};
    assert_eq!(
        failed(SQLITE_READONLY, None),
        "adding: the database cannot be written"
    );
    assert_eq!(
        failed(
            SQLITE_READONLY,
            Some("attempt to write a readonly database")
        ),
        "adding: the database cannot be written: attempt to write a readonly database"
    );
    assert_eq!(
        failed(SQLITE_IOERR, None),
        "adding: the disk failed to read or write the database"
    );
    assert_eq!(
        failed(SQLITE_CONSTRAINT, Some("held")),
        "adding: the database refused the change: held"
    );
    assert_eq!(failed(SQLITE_MISUSE, None), "adding: the database failed");
    assert_eq!(
        failed(SQLITE_MISUSE, Some("bad parameter")),
        "adding: the database failed: bad parameter"
    );
}
