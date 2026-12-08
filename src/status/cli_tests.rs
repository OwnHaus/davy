use super::*;
use crate::{
    install::SETTINGS_FILE,
    monitor::{CheckUrl, Expect, NewMonitor, Target, store as monitors},
};
use clap::Parser;
use std::{io::Cursor, time::Duration};

/// 2026-12-07T13:00:00Z.
const NOW: i64 = 1_796_648_400_000;

#[derive(Parser)]
struct Davy {
    #[command(subcommand)]
    command: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    Status(Status),
}

/// A data directory set up for https://davy.example.com/, with the
/// project `shop`, its HTTP monitor 1 and the page `acme`, which shows
/// monitor 1 as component 1, `API`.
fn fixture(name: &str) -> PathBuf {
    let data = crate::test_support::scratch(name);
    let c = crate::store::open(&data).unwrap();
    std::fs::write(
        data.join(SETTINGS_FILE),
        r#"{"public_url":"https://davy.example.com/","listen":"127.0.0.1:8000","mail_from":null}"#,
    )
    .unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let target = Target::Http {
        url: CheckUrl::parse("https://shop.example/health").unwrap(),
        expect: Expect::Status,
        timeout: Duration::from_secs(10),
    };
    let m = NewMonitor::new("shop health", target, Some(Duration::from_mins(1))).unwrap();
    assert_eq!(monitors::add(&c, 1, &m, NOW - 3_600_000).unwrap().id, 1);
    let ok = |args: &[&str]| davy(&data, args, None).0.unwrap();
    ok(&["page", "add", "acme", "--title", "Acme"]);
    ok(&["component", "add", "acme", "1", "--name", "API"]);
    data
}

/// Runs `davy status --unstable-status ARGS --data DATA`, with `answer`
/// typed on a terminal or no terminal, and gives the result, stdout and
/// stderr.
fn davy(data: &Path, args: &[&str], answer: Option<&str>) -> (Result<(), String>, String, String) {
    let mut typed = answer.map(|a| Cursor::new(a.as_bytes().to_vec()));
    asked(data, args, typed.as_mut().map(|t| t as &mut dyn BufRead))
}

/// As [`davy`], with `answer` read on the terminal.
fn asked(
    data: &Path,
    args: &[&str],
    answer: Option<&mut dyn BufRead>,
) -> (Result<(), String>, String, String) {
    let data = data.to_str().unwrap();
    let mut line = vec!["davy", "status", "--unstable-status"];
    line.extend(args);
    line.extend(["--data", data]);
    let Top::Status(status) = Davy::try_parse_from(line).unwrap().command;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = run(&mut out, &mut err, answer, status, NOW).map_err(|e| e.to_string());
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    (result, text(out), text(err))
}

fn count(data: &Path, sql: &str) -> i64 {
    let c = crate::store::open(data).unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn rows(data: &Path, sql: &str) -> (i64, i64) {
    let c = crate::store::open(data).unwrap();
    c.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
}

/// Opens incident "API errors" on `acme` and publishes it without asking.
fn published_incident(data: &Path) {
    let (r, out, _) = davy(
        data,
        &[
            "incident",
            "acme",
            "--title",
            "API errors",
            "--impact",
            "minor",
            "--component",
            "1",
            "--message",
            "Looking.",
            "--yes",
        ],
        None,
    );
    r.unwrap();
    assert_eq!(
        out,
        "published update 1 of incident 1 on status page acme\n"
    );
}

/// The digest of draft `draft`, as `davy status drafts --json` prints it.
fn digest(data: &Path, draft: i64) -> String {
    let (r, out, _) = davy(data, &["drafts", "--json"], None);
    r.unwrap();
    let all: serde_json::Value = serde_json::from_str(&out).unwrap();
    let mine = all
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["draft"] == draft)
        .unwrap();
    mine["digest"].as_str().unwrap().to_owned()
}

#[test]
fn without_the_flag_davy_status_refuses() {
    let argv = ["davy", "status", "page", "list", "--data", "/nowhere"];
    let Top::Status(status) = Davy::try_parse_from(argv).unwrap().command;
    let err = run(&mut Vec::new(), &mut Vec::new(), None, status, NOW).unwrap_err();
    assert_eq!(
        err.to_string(),
        "davy status is not finished, so it is off in this release"
    );
}

#[test]
fn each_publishing_command_refuses_without_a_terminal_and_without_yes() {
    let data = fixture("status-cli-no-terminal");
    published_incident(&data);
    let no_terminal = |command: &str| {
        format!(
            "davy status {command} asks before it publishes, and there is no terminal to ask \
             on: add --yes to publish, or --draft to store a draft"
        )
    };
    let refused = |args: &[&str]| davy(&data, args, None).0.unwrap_err();
    let incident = [
        "incident",
        "acme",
        "--title",
        "Slow",
        "--impact",
        "minor",
        "--component",
        "1",
        "--message",
        "Slow.",
    ];
    assert_eq!(refused(&incident), no_terminal("incident"));
    let update = [
        "update",
        "1",
        "--state",
        "identified",
        "--message",
        "A bad deploy.",
    ];
    assert_eq!(refused(&update), no_terminal("update"));
    let maintenance = [
        "maintenance",
        "acme",
        "--title",
        "Upgrade",
        "--from",
        "2026-12-08T10:00:00Z",
        "--until",
        "2026-12-08T11:00:00Z",
        "--component",
        "1",
        "--message",
        "Ten minutes.",
    ];
    assert_eq!(refused(&maintenance), no_terminal("maintenance"));
    // Nothing was drafted: a refusal comes before any write.
    let drafts = "SELECT count(*) FROM status_updates WHERE published_at IS NULL";
    assert_eq!(count(&data, drafts), 0);
    let mut drafted = incident.to_vec();
    drafted.push("--draft");
    davy(&data, &drafted, None).0.unwrap();
    assert_eq!(
        refused(&["publish", "2"]),
        "davy status publish asks before it publishes, and there is no terminal to ask on: \
         add --yes with --digest D, the digest of the preview you read"
    );
    assert_eq!(count(&data, drafts), 1);
    let rows = "SELECT count(*) FROM ledger WHERE action='status_publish'";
    assert_eq!(count(&data, rows), 1);
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn publish_yes_refuses_without_a_digest() {
    let data = fixture("status-cli-digest");
    let (r, out, _) = davy(
        &data,
        &[
            "incident",
            "acme",
            "--title",
            "API errors",
            "--impact",
            "major",
            "--component",
            "1",
            "--message",
            "Looking.",
            "--draft",
        ],
        None,
    );
    r.unwrap();
    let d = digest(&data, 1);
    assert_eq!(
        out,
        format!(
            "draft 1 of incident 1 on status page acme, by cli\ntitle: API errors\n\
             impact: major\nstate: investigating\ncomponent 1 API: partial_outage\n\
             message:\n  Looking.\ndigest: {d}\npublish it with: davy status publish 1 --digest {d}\n"
        )
    );
    assert_eq!(
        davy(&data, &["publish", "1", "--yes"], None).0.unwrap_err(),
        "davy status publish --yes needs --digest D, the digest of the preview you read, so \
         a publish without a question still publishes only read text"
    );
    let (r, _, err) = davy(&data, &["publish", "1", "--yes", "--digest", "0000"], None);
    assert_eq!(r.unwrap_err(), "the draft changed, read it again");
    assert!(err.ends_with(&format!("digest: {d}\n")), "{err}");
    let (r, out, _) = davy(&data, &["publish", "1", "--yes", "--digest", &d], None);
    r.unwrap();
    assert_eq!(
        out,
        "published update 1 of incident 1 on status page acme\n"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn started_is_refused_past_29_days() {
    let data = fixture("status-cli-started");
    let incident = |started: &str| {
        davy(
            &data,
            &[
                "incident",
                "acme",
                "--title",
                "API errors",
                "--impact",
                "minor",
                "--component",
                "1",
                "--message",
                "Looking.",
                "--started",
                started,
                "--yes",
            ],
            None,
        )
        .0
    };
    assert_eq!(
        incident("30d").unwrap_err(),
        "an incident's start is at most 29 days back"
    );
    assert_eq!(
        incident("2026-11-08T12:59:59Z").unwrap_err(),
        "an incident's start is at most 29 days back"
    );
    incident("2026-11-08T13:00:00Z").unwrap();
    let started = "SELECT starts_at FROM status_notices WHERE id=1";
    assert_eq!(count(&data, started), NOW - 29 * 86_400_000);
    // The refusals left their row in the ledger, as refused writes do: one
    // row, as the ledger folds the same row again into its count.
    let refused = "SELECT count(*), sum(repeats) FROM ledger \
                   WHERE action='status_draft' AND outcome='error'";
    assert_eq!(rows(&data, refused), (1, 2));
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn the_public_host_is_refused_from_the_stored_settings() {
    let data = fixture("status-cli-public-host");
    let refused = "--host: davy.example.com is the host of the public URL, which serves the \
                   web UI and MCP";
    let add = [
        "page",
        "add",
        "beta",
        "--title",
        "Beta",
        "--host",
        "davy.example.com",
    ];
    assert_eq!(davy(&data, &add, None).0.unwrap_err(), refused);
    let edit = ["page", "edit", "acme", "--host", "DAVY.example.com"];
    assert_eq!(davy(&data, &edit, None).0.unwrap_err(), refused);
    let (r, out, _) = davy(
        &data,
        &["page", "edit", "acme", "--host", "status.acme.com"],
        None,
    );
    r.unwrap();
    assert_eq!(out, "status page acme changed\n");
    // Without stored settings there is no public host to refuse, so a
    // page is refused rather than added unchecked.
    std::fs::remove_file(data.join(SETTINGS_FILE)).unwrap();
    let plain = ["page", "add", "beta", "--title", "Beta"];
    let why = davy(&data, &plain, None).0.unwrap_err();
    assert!(why.starts_with("cannot read "), "{why}");
    assert_eq!(count(&data, "SELECT count(*) FROM status_pages"), 1);
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn a_terminal_answer_publishes_or_discards_what_it_showed() {
    let data = fixture("status-cli-terminal");
    let args = [
        "incident",
        "acme",
        "--title",
        "API errors",
        "--impact",
        "critical",
        "--component",
        "1=degraded_performance",
        "--message",
        "Looking.\nMore soon.",
    ];
    let (r, _, err) = davy(&data, &args, Some("n\n"));
    assert_eq!(r.unwrap_err(), "not published, and draft 1 is discarded");
    assert!(err.starts_with(
        "draft 1 of incident 1 on status page acme, by cli\ntitle: API errors\n\
         impact: critical\nstate: investigating\ncomponent 1 API: degraded_performance\n\
         message:\n  Looking.\n  More soon.\ndigest: "
    ));
    assert!(err.ends_with("publish it? [y/N] "), "{err}");
    assert_eq!(count(&data, "SELECT count(*) FROM status_notices"), 0);
    let (r, out, _) = davy(&data, &args, Some("yes\n"));
    r.unwrap();
    assert_eq!(
        out,
        "published update 2 of incident 2 on status page acme\n"
    );
    let rows = "SELECT group_concat(action, ' ') FROM (SELECT action FROM ledger \
                WHERE action LIKE 'status_%' ORDER BY id)";
    let c = crate::store::open(&data).unwrap();
    let actions: String = c.query_row(rows, [], |r| r.get(0)).unwrap();
    assert_eq!(
        actions,
        "status_page_add status_component_add status_draft status_discard status_draft \
         status_publish"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn a_stale_draft_shows_the_newer_update_and_force_publishes_it() {
    let data = fixture("status-cli-stale");
    published_incident(&data);
    let update = |state: &str, message: &str, more: &str| {
        let args = ["update", "1", "--state", state, "--message", message, more];
        davy(&data, &args, None)
    };
    update("identified", "A bad deploy.", "--draft").0.unwrap();
    let (r, out, _) = update("monitoring", "Rolled back.", "--yes");
    r.unwrap();
    assert_eq!(
        out,
        "published update 3 of incident 1 on status page acme\n"
    );
    let d = digest(&data, 2);
    let (r, _, err) = davy(&data, &["publish", "2", "--yes", "--digest", &d], None);
    assert_eq!(
        r.unwrap_err(),
        "update 3 of notice 1 was published after draft 2, so read it first; davy status \
         publish --force publishes the draft anyway"
    );
    assert_eq!(
        err,
        "update 3, published 2026-12-07T13:00:00.001Z: monitoring\n  Rolled back.\n"
    );
    let (r, out, _) = davy(
        &data,
        &["publish", "2", "--yes", "--digest", &d, "--force"],
        None,
    );
    r.unwrap();
    assert_eq!(
        out,
        "published update 2 of incident 1 on status page acme\n"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn maintenance_and_updates_take_their_kinds_effects_and_states() {
    let data = fixture("status-cli-maintenance");
    let (r, out, _) = davy(
        &data,
        &[
            "maintenance",
            "acme",
            "--title",
            "Upgrade",
            "--from",
            "2026-12-08T10:00:00Z",
            "--until",
            "2026-12-08T11:00:00Z",
            "--component",
            "1",
            "--message",
            "Ten minutes.",
            "--draft",
        ],
        None,
    );
    r.unwrap();
    assert!(out.starts_with(
        "draft 1 of maintenance 1 on status page acme, by cli\ntitle: Upgrade\n\
         state: scheduled\nwindow: 2026-12-08T10:00:00Z to 2026-12-08T11:00:00Z\n\
         component 1 API: under_maintenance\n"
    ));
    let bad = [
        "update",
        "9",
        "--state",
        "identified",
        "--message",
        "x",
        "--yes",
    ];
    assert_eq!(davy(&data, &bad, None).0.unwrap_err(), "no notice 9");
    let effect = [
        "incident",
        "acme",
        "--title",
        "x",
        "--impact",
        "minor",
        "--component",
        "1=down",
        "--message",
        "x",
        "--yes",
    ];
    assert_eq!(
        davy(&data, &effect, None).0.unwrap_err(),
        "--component 1=down: an effect is degraded_performance, partial_outage, major_outage \
         or under_maintenance"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn pages_and_components_are_listed_changed_and_shown() {
    let data = fixture("status-cli-pages");
    let ok = |args: &[&str]| {
        let (r, out, _) = davy(&data, args, None);
        r.unwrap();
        out
    };
    assert_eq!(
        ok(&[
            "page",
            "add",
            "beta",
            "--title",
            "Beta",
            "--host",
            "status.beta.com"
        ]),
        "status page beta added, id 2, at https://status.beta.com/\n"
    );
    assert_eq!(
        ok(&["page", "list", "--json"]),
        r#"[{"id":1,"slug":"acme","title":"Acme","components":1},{"id":2,"slug":"beta","title":"Beta","host":"status.beta.com","components":0}]"#
            .to_owned()
            + "\n"
    );
    assert_eq!(
        ok(&[
            "component",
            "add",
            "beta",
            "1",
            "--name",
            "Shop",
            "--group",
            "Core",
            "--with-history"
        ]),
        "component 2 added to status page beta\n"
    );
    assert_eq!(
        ok(&["component", "edit", "2", "--name", "Store", "--no-group"]),
        "component 2 changed\n"
    );
    assert_eq!(
        ok(&["show", "acme"]),
        "Acme: No data yet, updated 2026-12-07T13:00:00Z\n\
         component 1 API: no_data, no uptime yet\n"
    );
    let json: serde_json::Value = serde_json::from_str(&ok(&["show", "acme", "--json"])).unwrap();
    assert_eq!(json["page"]["url"], "https://davy.example.com/status/acme");
    let json: serde_json::Value = serde_json::from_str(&ok(&["show", "beta", "--json"])).unwrap();
    assert_eq!(json["page"]["url"], "https://status.beta.com/");
    assert_eq!(json["components"][0]["name"], "Store");
    assert_eq!(json["components"][0].get("group"), None);
    assert_eq!(
        ok(&["page", "edit", "beta", "--no-host"]),
        "status page beta changed\n"
    );
    assert_eq!(ok(&["component", "remove", "2"]), "component 2 removed\n");
    assert_eq!(
        ok(&["page", "remove", "beta"]),
        "status page beta removed\n"
    );
    assert_eq!(
        ok(&["page", "list"]),
        "1 acme \"Acme\" on the public URL, 1 components\n"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[path = "cli_edge_tests.rs"]
mod edge;
