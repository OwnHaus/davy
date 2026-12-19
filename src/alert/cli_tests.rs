//! `davy channel add` of the kinds that come with alert rules: off without
//! `--unstable-rules`, every refusal before a key is read, and a PagerDuty
//! key in no output, no stored row and no error of a send that failed.

use super::{
    cli::{self, Channel},
    deliver::Transports,
    fake::{self, pagerduty::PATH},
    pagerduty_tests::flush,
    tests::public_url,
};
use crate::{net, store as db, test_support::scratch};
use clap::Parser;
use std::path::{Path, PathBuf};

const KEY: &str = "0123456789abcdefABCDEF0123456789";
/// 2100-01-01, after the test was queued at the time of the run, so the
/// test reads no clock to send it.
const LATER: i64 = 4_102_444_800_000;
const DAY: i64 = 86_400_000;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    channel: Channel,
}

/// A data directory with `shop`, and the file of a key in it.
fn data(name: &str) -> (PathBuf, PathBuf) {
    let data = scratch(name);
    let c = db::open(&data).unwrap();
    db::create_project(&c, "shop").unwrap();
    let key = data.join("pagerduty.key");
    std::fs::write(&key, format!("{KEY}\n")).unwrap();
    private(&key);
    (data, key)
}

/// Makes the file at `path` readable by its owner alone.
fn private(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// What `davy channel WORDS --data DATA` printed, or its error.
fn channel(data: &Path, words: &str) -> Result<String, String> {
    let mut argv = vec!["channel".to_owned()];
    argv.extend(words.split(' ').map(str::to_owned));
    argv.extend(["--data".to_owned(), data.display().to_string()]);
    let parsed = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    cli::run(&mut out, parsed.channel).map_err(|e| format!("{e:#}"))?;
    Ok(String::from_utf8(out).unwrap())
}

#[test]
fn the_kinds_that_come_with_rules_are_off_without_unstable_rules() {
    let (data, key) = data("channel-off");
    let off = |kind: &str| {
        Err(format!(
            "a {kind} channel comes with alert rules, which are not finished, so it is off in this release"
        ))
    };
    let added = channel(
        &data,
        &format!("add pagerduty --key-file {} --project shop", key.display()),
    );
    assert_eq!(added, off("pagerduty"));
    let added = channel(&data, "add teams https://teams.example/x --project shop");
    assert_eq!(added, off("teams"));
    assert_eq!(channel(&data, "list"), Ok(String::new()));
}

#[tokio::test]
async fn a_pagerduty_channel_keeps_its_key_out_of_every_output() {
    let (data, key) = data("channel-pagerduty");
    let k = key.display();
    let words = format!("add pagerduty --key-file {k} --project shop --unstable-rules");
    assert_eq!(channel(&data, &words), Ok("1\n".to_owned()));
    let words = format!("add pagerduty --key-file {k} --region eu --all --unstable-rules");
    assert_eq!(channel(&data, &words), Ok("2\n".to_owned()));
    let words = "add teams https://teams.example/workflows/secret --all --unstable-rules";
    assert_eq!(channel(&data, words), Ok("3\n".to_owned()));
    assert_eq!(
        channel(&data, "list"),
        Ok("1\tshop\tpagerduty\tus\t0\t0\t0\t0\tconfirmed\n\
            2\t*\tpagerduty\teu\t0\t0\t0\t0\tconfirmed\n\
            3\t*\tteams\tteams.example\t0\t0\t0\t0\tconfirmed\n"
            .to_owned())
    );
    let json = channel(&data, "list --json").unwrap();
    assert!(!json.contains(KEY) && !json.contains("secret"), "{json}");
    assert_eq!(channel(&data, "test 1"), Ok(String::new()));
    let c = db::open(&data).unwrap();
    // Sent for real: once to a closed port, an error of the transport,
    // then to the fake, which refuses the event and names its key.
    let fake = fake::pagerduty::start().await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let transports = |events: String| {
        Transports::with(
            fake.client(net::Reach::Any),
            fake.client(net::Reach::Public),
            public_url(),
        )
        .sending_events_to(events)
    };
    let refused = format!("https://{}:{port}{PATH}", fake::pagerduty::HOST);
    let sent = flush(&c, &transports(refused), LATER).await;
    assert!(sent[0].as_ref().is_err_and(|e| e.again), "{sent:?}");
    fake.answer(&[400]);
    let sent = flush(&c, &transports(fake.url(PATH)), LATER + DAY).await;
    assert!(sent[0].as_ref().is_err_and(|e| !e.again), "{sent:?}");
    assert!(
        fake.seen()[0].body.contains(KEY),
        "the key goes to PagerDuty alone"
    );
    let stored: Vec<(String, Option<String>)> = c
        .prepare("SELECT payload,last_error FROM notifications ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(stored.len(), 2, "the trigger of the test and its resolve");
    assert!(stored[0].1.is_some(), "{stored:?}");
    let text = format!("{stored:?}");
    assert!(!text.contains(KEY), "{text}");
    drop(c);
    assert_eq!(
        channel(&data, "remove 1"),
        Ok(
            "incidents channel 1 opened in PagerDuty stay open there, as Davy no longer \
            sends their resolves: resolve them in PagerDuty\n"
                .to_owned()
        )
    );
    assert_eq!(channel(&data, "remove 3"), Ok(String::new()));
}

#[test]
fn each_refusal_of_a_new_kind_comes_before_a_key_is_read() {
    let (data, key) = data("channel-refusals");
    let k = key.display();
    let missing = data.join("missing.key");
    for (words, error) in [
        (
            format!(
                "add pagerduty https://events.pagerduty.com/v2/enqueue --key-file {k} --project shop"
            ),
            "a pagerduty channel takes no URL: Davy sends to the events host of --region, us or eu",
        ),
        (
            format!("add pagerduty --key-file {k} --feedback --project shop"),
            "a pagerduty channel takes no --feedback: it gets the firings of rules, monitors going down and up, and tests",
        ),
        (
            "add pagerduty --project shop".to_owned(),
            "a pagerduty channel needs --key-file, the file that holds its integration key, or - for standard input",
        ),
        (
            format!("add slack https://hooks.slack.com/x --key-file {k} --project shop"),
            "--key-file and --region are for a pagerduty channel, and a slack channel takes neither",
        ),
        (
            "add teams https://teams.example/x --region eu --project shop".to_owned(),
            "--key-file and --region are for a pagerduty channel, and a teams channel takes neither",
        ),
        (
            "add teams http://teams.example/x --project shop".to_owned(),
            "the URL of a Teams workflow must be https",
        ),
        (
            "add teams --project shop".to_owned(),
            "a teams channel needs the URL or address it sends to",
        ),
        (
            format!(
                "add pagerduty --key-file {} --project shop",
                missing.display()
            ),
            "could not read this file: No such file or directory (os error 2)",
        ),
    ] {
        let refused = channel(&data, &format!("{words} --unstable-rules"));
        assert_eq!(refused, Err(error.to_owned()), "{words}");
    }
    let long = format!("{KEY}01234567");
    std::fs::write(&key, &long).unwrap();
    let refused = channel(
        &data,
        &format!("add pagerduty --key-file {k} --project shop --unstable-rules"),
    );
    assert_eq!(
        refused,
        Err("a PagerDuty integration key has 32 characters, and this file has 40".to_owned())
    );
    assert_eq!(channel(&data, "list"), Ok(String::new()));
}

#[test]
fn a_key_file_must_be_a_regular_one_and_one_all_can_read_is_warned_of() {
    use super::key;
    use std::os::unix::fs::PermissionsExt as _;
    let (data, path) = data("channel-key-file");
    assert_eq!(key::read(&path).unwrap().1, None);
    // A byte order mark, which some editors write, is not part of the key.
    std::fs::write(&path, format!("\u{feff}{KEY}\n")).unwrap();
    assert_eq!(key::read(&path).unwrap().0.as_str(), KEY);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        key::read(&path).unwrap().1.as_deref(),
        Some(key::OPEN_TO_ALL)
    );
    // A link to a regular file is read, as a mounted secret often is one.
    let link = data.join("linked.key");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert_eq!(key::read(&link).unwrap().0.as_str(), KEY);
    let pipe = data.join("pipe.key");
    nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
    for other in [data.clone(), pipe] {
        let refused = format!("{:#}", key::read(&other).err().unwrap());
        assert_eq!(
            refused,
            "could not read this file: it is not a regular file, and a key is read from one, \
             or from standard input with --key-file -",
            "{}",
            other.display()
        );
    }
}
