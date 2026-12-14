//! The CLI at its edges: a publish refused after its question, a
//! maintenance window in the past, a monitor removed under a page, and a
//! page whose host became the public host.

use super::*;
use crate::monitor::cli::{Monitor, MonitorArgs};
use std::io::{BufReader, Read};

/// A terminal on which `meanwhile` runs, as if in another shell, before
/// the person types `y`.
struct Meanwhile<F: FnOnce()> {
    meanwhile: Option<F>,
    typed: Cursor<&'static [u8]>,
}

impl<F: FnOnce()> Read for Meanwhile<F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(f) = self.meanwhile.take() {
            f();
        }
        self.typed.read(buf)
    }
}

/// Runs `args` with `y` typed after `meanwhile` ran.
fn yes_after(
    data: &Path,
    args: &[&str],
    meanwhile: impl FnOnce(),
) -> (Result<(), String>, String, String) {
    let mut terminal = BufReader::new(Meanwhile {
        meanwhile: Some(meanwhile),
        typed: Cursor::new(b"y\n"),
    });
    asked(data, args, Some(&mut terminal))
}

/// Publishes update 3 of incident 1, `monitoring`, with `more` flags.
fn rolled_back(data: &Path, more: &[&str]) {
    let mut args = vec![
        "update",
        "1",
        "--state",
        "monitoring",
        "--message",
        "Rolled back.",
    ];
    args.extend(more);
    args.push("--yes");
    let (r, out, _) = davy(data, &args, None);
    r.unwrap();
    assert_eq!(
        out,
        "published update 3 of incident 1 on status page acme\n"
    );
}

const ASKED: &str = "publish it? [y/N] ";
const NEWER: &str = "update 3, published 2026-12-07T13:00:00.001Z: monitoring\n  Rolled back.\n";

/// What draft 2 shows once update 3 made component 1 a major outage.
fn changed_preview(digest: &str) -> String {
    format!(
        "draft 2 of incident 1 on status page acme, by cli\ntitle: API errors\n\
         impact: minor\nstate: identified\ncomponent 1 API: major_outage\n\
         message:\n  A bad deploy.\n\
         update 3 of notice 1 was published after this draft\ndigest: {digest}\n"
    )
}

/// Ana runs `davy status publish 2` and reads the preview. Before she
/// answers, Bo publishes update 3, which changes the draft's component.
/// The refusal shows update 3 and the draft's new preview, and keeps it.
#[test]
fn a_draft_changed_during_the_question_shows_the_newer_update_and_the_new_preview() {
    let data = fixture("status-cli-changed");
    published_incident(&data);
    let draft = [
        "update",
        "1",
        "--state",
        "identified",
        "--message",
        "A bad deploy.",
        "--draft",
    ];
    davy(&data, &draft, None).0.unwrap();
    let old = digest(&data, 2);
    let (r, _, err) = yes_after(&data, &["publish", "2"], || {
        rolled_back(&data, &["--component", "1=major_outage"]);
    });
    assert_eq!(r.unwrap_err(), "the draft changed, read it again");
    let new = digest(&data, 2);
    assert_eq!(
        err,
        format!(
            "draft 2 of incident 1 on status page acme, by cli\ntitle: API errors\n\
             impact: minor\nstate: identified\ncomponent 1 API: degraded_performance\n\
             message:\n  A bad deploy.\ndigest: {old}\n{ASKED}{NEWER}{}",
            changed_preview(&new)
        )
    );
    std::fs::remove_dir_all(&data).unwrap();
}

/// `davy status update` stores a draft only to publish it. When the
/// draft changed during the question, the refusal discards it.
#[test]
fn a_publish_refused_after_the_question_discards_the_draft_it_stored() {
    let data = fixture("status-cli-refused");
    published_incident(&data);
    let args = [
        "update",
        "1",
        "--state",
        "identified",
        "--message",
        "A bad deploy.",
    ];
    let (r, _, err) = yes_after(&data, &args, || {
        rolled_back(&data, &["--component", "1=major_outage"]);
    });
    assert_eq!(
        r.unwrap_err(),
        "the draft changed, read it again; draft 2 is discarded"
    );
    let (_, after) = err.split_once(ASKED).unwrap();
    let (newer, preview) = after.split_at(NEWER.len());
    assert_eq!(newer, NEWER);
    let (preview, digest) = preview.rsplit_once("digest: ").unwrap();
    assert_eq!(
        format!("{preview}digest: {digest}"),
        changed_preview(digest.trim_end())
    );
    let drafts = "SELECT count(*) FROM status_updates WHERE published_at IS NULL";
    assert_eq!(count(&data, drafts), 0);
    let discards = "SELECT count(*) FROM ledger WHERE action='status_discard'";
    assert_eq!(count(&data, discards), 1);
    std::fs::remove_dir_all(&data).unwrap();
}

/// A draft only stale, as update 3 changed nothing it shows, is kept: the
/// refusal names it and --force, which publishes it once read.
#[test]
fn a_draft_gone_stale_during_the_question_is_kept_for_force() {
    let data = fixture("status-cli-gone-stale");
    published_incident(&data);
    let args = [
        "update",
        "1",
        "--state",
        "identified",
        "--message",
        "A bad deploy.",
    ];
    let (r, _, err) = yes_after(&data, &args, || rolled_back(&data, &[]));
    assert_eq!(
        r.unwrap_err(),
        "update 3 of notice 1 was published after draft 2, so read it first; davy status \
         publish --force publishes the draft anyway"
    );
    assert_eq!(err.split_once(ASKED).unwrap().1, NEWER);
    let drafts = "SELECT count(*) FROM status_updates WHERE published_at IS NULL";
    assert_eq!(count(&data, drafts), 1);
    let (r, out, _) = davy(&data, &["publish", "2", "--force"], Some("y\n"));
    r.unwrap();
    assert_eq!(
        out,
        "published update 2 of incident 1 on status page acme\n"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

/// `--from` and `--until` take a time, not a span, and a window takes the
/// state the clock gives it: one that ended is completed.
#[test]
fn a_maintenance_window_is_two_times_and_one_that_ended_is_completed() {
    let data = fixture("status-cli-window");
    let window = |from: &str, until: &str| {
        let args = [
            "maintenance",
            "acme",
            "--title",
            "Upgrade",
            "--from",
            from,
            "--until",
            until,
            "--component",
            "1",
            "--message",
            "Done.",
            "--draft",
        ];
        davy(&data, &args, None)
    };
    assert_eq!(
        window("2h", "2026-12-07T15:00:00Z").0.unwrap_err(),
        "--from is an RFC 3339 time such as 2026-12-08T10:00:00Z, not \"2h\""
    );
    assert_eq!(
        window("2026-12-07T11:00:00Z", "1h").0.unwrap_err(),
        "--until is an RFC 3339 time such as 2026-12-08T10:00:00Z, not \"1h\""
    );
    assert_eq!(
        window("2026-12-07T11:00:00", "2026-12-07T12:00:00Z")
            .0
            .unwrap_err(),
        "--from is an RFC 3339 time such as 2026-12-08T10:00:00Z, not \"2026-12-07T11:00:00\""
    );
    let state = |out: String| out.lines().nth(2).unwrap().to_owned();
    let (r, out, _) = window("2026-12-07T11:00:00Z", "2026-12-07T12:00:00Z");
    r.unwrap();
    assert_eq!(state(out), "state: completed");
    let (r, out, _) = window("2026-12-07T12:00:00Z", "2026-12-07T13:00:00Z");
    r.unwrap();
    assert_eq!(state(out), "state: completed");
    let (r, out, _) = window("2026-12-07T12:00:00Z", "2026-12-07T13:00:01Z");
    r.unwrap();
    assert_eq!(state(out), "state: in_progress");
    let (r, out, _) = window("2026-12-07T13:00:01Z", "2026-12-07T14:00:00Z");
    r.unwrap();
    assert_eq!(state(out), "state: scheduled");
    std::fs::remove_dir_all(&data).unwrap();
}

/// `davy monitor remove` names each page that loses the monitor's
/// component, and the component goes with the monitor.
#[test]
fn removing_a_monitor_names_the_pages_that_lose_its_component() {
    let data = fixture("status-cli-monitor-remove");
    let ok = |args: &[&str]| davy(&data, args, None).0.unwrap();
    ok(&["page", "add", "beta", "--title", "Beta"]);
    ok(&["component", "add", "beta", "1", "--name", "Shop"]);
    let remove = || {
        let mut out = Vec::new();
        let args = MonitorArgs {
            unstable_uptime: false,
            command: Monitor::Remove {
                id: 1,
                data: data.clone(),
            },
        };
        let r = crate::monitor::cli::run(&mut out, &mut Vec::new(), &mut std::io::empty(), args)
            .map_err(|e| e.to_string());
        (r, String::from_utf8(out).unwrap())
    };
    let (r, out) = remove();
    r.unwrap();
    assert_eq!(
        out,
        "status page acme lost the component of monitor 1, with its history\n\
         status page beta lost the component of monitor 1, with its history\n"
    );
    assert_eq!(count(&data, "SELECT count(*) FROM status_components"), 0);
    assert_eq!(count(&data, "SELECT min(version) FROM status_pages"), 2);
    assert_eq!(remove(), (Err("no monitor 1".to_owned()), String::new()));
    std::fs::remove_dir_all(&data).unwrap();
}

/// The public URL moved to the host page `acme` had. That host now serves
/// the web UI, so the page's links go under the public URL.
#[test]
fn a_page_whose_host_became_the_public_host_links_under_the_public_url() {
    let data = fixture("status-cli-host-moved");
    let ok = |args: &[&str]| {
        let (r, out, _) = davy(&data, args, None);
        r.unwrap();
        out
    };
    ok(&["page", "edit", "acme", "--host", "status.acme.com"]);
    let url = |out: String| {
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        json["page"]["url"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        url(ok(&["show", "acme", "--json"])),
        "https://status.acme.com/"
    );
    std::fs::write(
        data.join(SETTINGS_FILE),
        r#"{"public_url":"https://status.acme.com/","listen":"127.0.0.1:8000","mail_from":null}"#,
    )
    .unwrap();
    assert_eq!(
        url(ok(&["show", "acme", "--json"])),
        "https://status.acme.com/status/acme"
    );
    std::fs::remove_dir_all(&data).unwrap();
}
