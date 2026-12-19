use super::*;
use crate::{store as db, test_support::scratch};
use clap::Parser;
use std::io::Cursor;

/// 2025-11-22 12:30 UTC.
const NOW: i64 = 1_763_814_600_000;
const MIN: i64 = 60_000;
const OFF: &str = "davy rule is not finished, so it is off in this release";

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    Rule(Box<Args>),
    #[command(subcommand)]
    Channel(crate::alert::cli::Channel),
}

/// A data directory with `shop`, 1, and `api`, 2, and the channels 1 of
/// shop, 2 of api, 3 of every project and 4 of shop, which waits for its
/// recipient.
fn data(name: &str) -> PathBuf {
    let data = scratch(name);
    let c = db::open(&data).unwrap();
    for slug in ["shop", "api"] {
        db::create_project(&c, slug).unwrap();
    }
    c.execute_batch(
        "INSERT INTO channels(id, project_id, kind, url, created_at, confirmed_at) VALUES
           (1, 1, 'slack', 'https://hooks.slack.com/a', 1, 1),
           (2, 2, 'webhook', 'https://example.com/b', 1, 1),
           (3, NULL, 'webhook', 'https://example.com/c', 1, 1),
           (4, 1, 'email', 'ops@example.com', 1, NULL);",
    )
    .unwrap();
    data
}

/// `davy rule WORDS --data DATA`, with `--unstable-rules` when `on`.
fn args(data: &Path, words: &str, on: bool) -> Args {
    let mut argv: Vec<String> = ["davy", "rule"].map(str::to_owned).to_vec();
    argv.extend(words.split(' ').map(str::to_owned));
    argv.extend(["--data".to_owned(), data.display().to_string()]);
    if on {
        argv.push("--unstable-rules".to_owned());
    }
    match Cli::try_parse_from(argv).unwrap().command {
        Top::Rule(parsed) => *parsed,
        Top::Channel(_) => unreachable!(),
    }
}

/// What `davy rule WORDS` printed, or its error, with what it showed
/// before it asked, answered with `answer` when there is a terminal.
fn rule_at(
    data: &Path,
    words: &str,
    answer: Option<&str>,
    now: i64,
) -> (Result<String, String>, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut terminal = answer.map(|a| Cursor::new(a.as_bytes().to_vec()));
    let ran = run(
        &mut out,
        &mut err,
        terminal.as_mut().map(|t| t as &mut dyn BufRead),
        args(data, words, true),
        now,
    );
    let shown = String::from_utf8(err).unwrap();
    (
        ran.map(|()| String::from_utf8(out).unwrap())
            .map_err(|e| e.to_string()),
        shown,
    )
}

fn rule(data: &Path, words: &str) -> Result<String, String> {
    rule_at(data, words, None, NOW).0
}

/// The ledger, oldest first, as `action outcome project target: summary`.
fn ledger_rows(data: &Path) -> Vec<String> {
    let c = db::open_current(data).unwrap();
    let mut rows: Vec<String> = ledger::list(&c, None, None, 50)
        .unwrap()
        .into_iter()
        .map(|r| {
            assert_eq!(r.actor, "davy CLI");
            format!(
                "{} {} {} {}: {}",
                r.action,
                format!("{:?}", r.outcome).to_lowercase(),
                r.project.unwrap_or_default(),
                r.target.unwrap_or_default(),
                r.summary
            )
        })
        .collect();
    rows.reverse();
    rows
}

fn count(data: &Path, sql: &str) -> i64 {
    let c = db::open_current(data).unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn without_the_flag_every_command_is_off_and_writes_nothing() {
    let data = data("rule-off");
    for words in [
        "add --project shop --name a --when issue.new --to 1",
        "list",
        "show 1",
        "live 1 --yes",
        "pause 1",
        "resume 1",
        "remove 1",
        "test 1",
        "test --project shop --when issue.new",
    ] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ran = run(&mut out, &mut err, None, args(&data, words, false), NOW);
        assert_eq!(ran.unwrap_err().to_string(), OFF, "{words}");
        assert!(out.is_empty() && err.is_empty(), "{words}");
    }
    assert_eq!(count(&data, "SELECT count(*) FROM rules"), 0);
    assert_eq!(ledger_rows(&data), Vec::<String>::new());
}

#[test]
fn the_flag_parses_after_the_subcommand_and_before_it() {
    let parsed = Cli::try_parse_from(["davy", "rule", "--unstable-rules", "list", "--data", "d"]);
    assert!(matches!(parsed.unwrap().command, Top::Rule(a) if a.unstable_rules));
    let parsed = Cli::try_parse_from(["davy", "rule", "list", "--data", "d"]);
    assert!(matches!(parsed.unwrap().command, Top::Rule(a) if !a.unstable_rules));
}

#[test]
fn without_the_flag_the_help_says_only_that_it_is_off() {
    use clap::CommandFactory;
    let help = |on: bool, argv: &[&str]| {
        let e = help_unless(Cli::command(), on)
            .try_get_matches_from(argv)
            .unwrap_err();
        e.render().to_string()
    };
    for (argv, says) in [
        (&["davy", "rule", "--help"][..], RULE_OFF),
        (&["davy", "rule", "add", "--help"], RULE_OFF),
        (&["davy", "channel", "issues", "--help"], ISSUES_OFF),
    ] {
        let shown = help(false, argv);
        assert_eq!(shown, says, "{argv:?}");
        assert!(help(true, argv).contains("Usage"), "{argv:?}");
    }
    assert!(help(false, &["davy", "channel", "remove", "--help"]).contains("Usage"));
}

#[test]
fn add_prints_the_id_and_the_rule_in_words_and_leaves_a_row() {
    let data = data("rule-add");
    assert_eq!(
        rule(
            &data,
            "add --project shop --name new-errors --when issue.new --to 1 --to 3"
        )
        .unwrap(),
        "1\ta new issue opens\n"
    );
    assert_eq!(
        rule(
            &data,
            "add --project shop --name payments --when log.count --threshold 50 --window 5m --query payment --draft"
        )
        .unwrap(),
        "2\tat least 50 logs match \"payment\" within 5 min\n"
    );
    assert_eq!(
        ledger_rows(&data),
        [
            "rule_add done shop alert rule 1: added \"new-errors\": a new issue opens, telling channel 1, 3",
            "rule_add done shop alert rule 2: drafted \"payments\": at least 50 logs match \"payment\" within 5 min",
        ]
    );
    assert_eq!(
        count(
            &data,
            "SELECT count(*) FROM rules WHERE created_by='cli' AND expires_at IS NULL"
        ),
        2
    );
}

#[test]
fn add_refuses_what_a_rule_may_not_be_and_records_the_store_refusals() {
    let data = data("rule-add-refused");
    let flags = "--name a --when issue.new";
    for (words, why) in [
        (
            format!("add --project shop {flags}"),
            "a live rule tells at least one channel: name one with --to CHANNEL, or add --draft",
        ),
        (
            format!("add --project nope {flags} --to 1"),
            "unknown project \"nope\"",
        ),
        (
            format!("add --project shop {flags} --to 2"),
            "channel 2 belongs to api, and the rule to shop",
        ),
        (
            format!("add --project shop {flags} --to 4"),
            "channel 4 waits for its recipient to confirm it: davy channel confirm 4 confirms it",
        ),
        (format!("add --project shop {flags} --to 9"), "no channel 9"),
    ] {
        assert_eq!(rule(&data, &words).unwrap_err(), why, "{words}");
    }
    assert_eq!(count(&data, "SELECT count(*) FROM rules"), 0);
    // A flag the CLI refuses never reaches the store, and leaves no row.
    assert_eq!(
        ledger_rows(&data),
        [
            "rule_add error nope : added \"a\": a new issue opens, telling channel 1; unknown project \"nope\"",
            "rule_add error shop : added \"a\": a new issue opens, telling channel 2; channel 2 belongs to api, and the rule to shop",
            "rule_add error shop : added \"a\": a new issue opens, telling channel 4; channel 4 waits for its recipient to confirm it: davy channel confirm 4 confirms it",
            "rule_add error shop : added \"a\": a new issue opens, telling channel 9; no channel 9",
        ]
    );
}

#[test]
fn a_project_holds_50_rules_and_10_log_counts() {
    let data = data("rule-limits");
    let logs = "--when log.count --threshold 5 --window 5m --query x --draft";
    for n in 1..=10 {
        rule(&data, &format!("add --project shop --name l{n} {logs}")).unwrap();
    }
    assert_eq!(
        rule(&data, &format!("add --project shop --name l11 {logs}")).unwrap_err(),
        "shop has 10 log.count rules, the most a project holds: remove one first"
    );
    for n in 11..=50 {
        rule(
            &data,
            &format!("add --project shop --name i{n} --when issue.new --draft"),
        )
        .unwrap();
    }
    assert_eq!(
        rule(
            &data,
            "add --project shop --name i51 --when issue.new --draft"
        )
        .unwrap_err(),
        "shop has 50 rules, the most a project holds: remove one first"
    );
    // Another project has room of its own.
    rule(&data, "add --project api --name a --when issue.new --to 2").unwrap();
    assert_eq!(count(&data, "SELECT count(*) FROM rules"), 51);
    assert_eq!(
        count(&data, "SELECT count(*) FROM ledger WHERE outcome='done'"),
        51
    );
    let c = db::open_current(&data).unwrap();
    let refused: Vec<String> = c
        .prepare("SELECT summary FROM ledger WHERE outcome='error' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        refused,
        [
            "drafted \"l11\": at least 5 logs match \"x\" within 5 min; shop has 10 log.count rules, the most a project holds: remove one first",
            "drafted \"i51\": a new issue opens; shop has 50 rules, the most a project holds: remove one first",
        ]
    );
}

#[test]
fn list_prints_each_rule_with_its_state_and_channels() {
    let data = data("rule-list");
    assert_eq!(rule(&data, "list").unwrap(), "no alert rules\n");
    rule(
        &data,
        "add --project shop --name new-errors --when issue.new --to 1 --to 3",
    )
    .unwrap();
    rule(
        &data,
        "add --project api --name slow --when issue.new --draft",
    )
    .unwrap();
    let c = db::open_current(&data).unwrap();
    c.execute_batch(&format!(
        "INSERT INTO rule_firings(rule_id, opened_at, value, outcome) VALUES (1, {}, 1, 'sent');",
        NOW - MIN
    ))
    .unwrap();
    assert_eq!(
        rule(&data, "list").unwrap(),
        "1     shop                 live   \"new-errors\": a new issue opens; tells channel 1 (slack), 3 (webhook); fired 1 in 24 h; 1 open\n\
         2     api                  draft  \"slow\": a new issue opens; tells no channel\n"
    );
    assert_eq!(
        rule(&data, "list --project api").unwrap(),
        "2     api                  draft  \"slow\": a new issue opens; tells no channel\n"
    );
    assert_eq!(
        rule(&data, "list --project nope").unwrap_err(),
        "unknown project \"nope\""
    );
    let json: serde_json::Value =
        serde_json::from_str(&rule(&data, "list --json").unwrap()).unwrap();
    assert_eq!(json[0]["id"], 1);
    assert_eq!(json[0]["state"], "live");
    assert_eq!(json[1]["name"], "slow");
    // Reads leave no row.
    assert_eq!(ledger_rows(&data).len(), 2);
}

#[test]
fn show_prints_the_rule_its_firings_and_their_notices() {
    let data = data("rule-show");
    rule(
        &data,
        "add --project shop --name new-errors --when issue.new --to 1",
    )
    .unwrap();
    assert_eq!(
        rule(&data, "show 1").unwrap(),
        "1     shop                 live   \"new-errors\": a new issue opens; tells channel 1 (slack)\n\
         severity error, at most 20 notices an hour, made by \"cli\"\n\
         no firings\n"
    );
    let c = db::open_current(&data).unwrap();
    c.execute_batch(&format!(
        "INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,level,status,first_seen,last_seen,event_count)
           VALUES (1, 1, 1, 'f', 'boom\x1b[2J', 'error', 'unresolved', 1, 1, 1);
         INSERT INTO rule_firings(id, rule_id, issue_id, opened_at, closed_at, value, outcome)
           VALUES (5, 1, 1, {NOW}, {NOW}, 1, 'sent');
         INSERT INTO notifications(channel_id, type, payload, created_at, next_at, attempts, failed_at, last_error, firing_id)
           VALUES (1, 'rule', '{{}}', {NOW}, {NOW}, 3, {NOW}, 'HTTP 500\x1b[31m', 5);"
    ))
    .unwrap();
    let shown = rule(&data, "show 1").unwrap();
    assert!(
        shown.ends_with(
            "firing 5 2025-11-22T12:30:00Z sent read 1, closed 2025-11-22T12:30:00Z, issue 1 \"boom\\u{001B}[2J\"\n  channel 1 (slack) failed after 3 tries: HTTP 500\u{FFFD}[31m\n"
        ),
        "{shown}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&rule(&data, "show 1 --json").unwrap()).unwrap();
    assert_eq!(json["firings"][0]["id"], 5);
    assert_eq!(rule(&data, "show 9").unwrap_err(), "no rule 9");
    assert_eq!(ledger_rows(&data).len(), 1);
}

#[test]
fn live_shows_the_rule_and_its_channels_then_asks() {
    let data = data("rule-live-ask");
    rule(
        &data,
        "add --project shop --name new-errors --when issue.new --draft",
    )
    .unwrap();
    let (said, shown) = rule_at(&data, "live 1 --to 1 --to 3", Some("y\n"), NOW);
    assert_eq!(said.unwrap(), "rule 1 \"new-errors\" is live\n");
    assert_eq!(
        shown,
        "rule 1 of shop: \"new-errors\"\n\
         fires a new issue opens, severity error, at most 20 notices an hour\n\
         it tells:\n  channel 1: slack hooks.slack.com\n  channel 3: webhook example.com\n\
         make it live, so it sends from now on? [y/N] "
    );
    assert_eq!(
        count(
            &data,
            "SELECT count(*) FROM rules WHERE state='live' AND created_by='cli'"
        ),
        1
    );
    assert_eq!(
        count(
            &data,
            "SELECT group_concat(channel_id) = '1,3' FROM rule_targets"
        ),
        1
    );
    assert_eq!(
        ledger_rows(&data)[1],
        "rule_live done shop alert rule 1: made \"new-errors\" live: a new issue opens, telling channel 1, 3"
    );
}

#[test]
fn live_without_a_yes_leaves_the_rule_as_it_was() {
    let data = data("rule-live-no");
    rule(
        &data,
        "add --project shop --name a --when issue.new --draft",
    )
    .unwrap();
    let (said, _) = rule_at(&data, "live 1 --to 1", Some("\n"), NOW);
    assert_eq!(said.unwrap_err(), "rule 1 stays a draft");
    let (said, shown) = rule_at(&data, "live 1 --to 1", None, NOW);
    assert_eq!(
        said.unwrap_err(),
        "davy rule live asks before a rule sends, and there is no terminal to ask on: add --yes to make rule 1 live"
    );
    assert!(shown.starts_with("rule 1 of shop: \"a\"\n"), "{shown}");
    assert_eq!(
        count(&data, "SELECT count(*) FROM rules WHERE state='draft'"),
        1
    );
    assert_eq!(count(&data, "SELECT count(*) FROM rule_targets"), 0);
    // An answered no is no change, and leaves no row.
    assert_eq!(ledger_rows(&data).len(), 1);
}

#[test]
fn live_with_yes_asks_nothing_and_refuses_what_cannot_go_live() {
    let data = data("rule-live-yes");
    rule(
        &data,
        "add --project shop --name a --when issue.new --draft",
    )
    .unwrap();
    for (words, why) in [
        (
            "live 1 --yes",
            "rule 1 tells no channel: name one with --to CHANNEL",
        ),
        (
            "live 1 --yes --to 2",
            "channel 2 belongs to api, and the rule to shop",
        ),
        ("live 9 --yes --to 1", "no rule 9"),
    ] {
        assert_eq!(rule(&data, words).unwrap_err(), why, "{words}");
    }
    let (said, shown) = rule_at(&data, "live 1 --yes --to 1", None, NOW);
    assert_eq!(said.unwrap(), "rule 1 \"a\" is live\n");
    assert_eq!(shown, "");
    assert_eq!(
        rule(&data, "live 1 --yes").unwrap_err(),
        "rule 1 is live already"
    );
    // Without --yes a refusal comes before the question.
    assert_eq!(
        rule_at(&data, "live 1", Some("y\n"), NOW).0.unwrap_err(),
        "rule 1 is live already"
    );
    assert_eq!(
        ledger_rows(&data)[1..],
        [
            "rule_live error shop alert rule 1: made \"a\" live; rule 1 tells no channel: name one with --to CHANNEL",
            "rule_live error shop alert rule 1: made \"a\" live; channel 2 belongs to api, and the rule to shop",
            "rule_live error  alert rule 9: made rule 9 live; no rule 9",
            "rule_live done shop alert rule 1: made \"a\" live: a new issue opens, telling channel 1",
            "rule_live error shop alert rule 1: made \"a\" live; rule 1 is live already",
        ]
    );
    // The refusal without --yes is the same row again, folded into it.
    let repeats = "SELECT repeats FROM ledger ORDER BY id DESC LIMIT 1";
    assert_eq!(count(&data, repeats), 2);
}

#[test]
fn pause_resume_and_remove_leave_a_row_each_and_refuse_the_wrong_state() {
    let data = data("rule-change");
    rule(&data, "add --project shop --name a --when issue.new --to 1").unwrap();
    rule(
        &data,
        "add --project shop --name d --when issue.new --draft",
    )
    .unwrap();
    let c = db::open_current(&data).unwrap();
    c.execute_batch(&format!(
        "INSERT INTO rule_firings(rule_id, opened_at, value, outcome) VALUES (1, {NOW}, 1, 'sent');"
    ))
    .unwrap();
    let at = |n: i64| NOW + n * MIN;
    let step = |words: &str, n: i64| rule_at(&data, words, None, at(n)).0;
    assert_eq!(step("pause 1", 1).unwrap(), "rule 1 \"a\" is paused\n");
    assert_eq!(
        count(
            &data,
            &format!(
                "SELECT count(*) FROM rule_firings WHERE closed_at={}",
                at(1)
            )
        ),
        1
    );
    assert_eq!(step("pause 1", 2).unwrap_err(), "rule 1 is paused already");
    assert_eq!(
        step("pause 2", 3).unwrap_err(),
        "rule 2 is a draft, which sends nothing: davy rule remove 2 removes it"
    );
    assert_eq!(step("resume 1", 4).unwrap(), "rule 1 \"a\" is live\n");
    assert_eq!(step("resume 1", 5).unwrap_err(), "rule 1 is live already");
    assert_eq!(
        step("resume 2", 6).unwrap_err(),
        "rule 2 is a draft: davy rule live 2 makes it live"
    );
    assert_eq!(step("remove 1", 7).unwrap(), "rule 1 \"a\" is removed\n");
    assert_eq!(step("remove 1", 8).unwrap_err(), "no rule 1");
    assert_eq!(step("pause 1", 9).unwrap_err(), "no rule 1");
    assert_eq!(step("resume 1", 10).unwrap_err(), "no rule 1");
    for table in ["rule_targets", "rule_firings"] {
        assert_eq!(count(&data, &format!("SELECT count(*) FROM {table}")), 0);
    }
    assert_eq!(count(&data, "SELECT count(*) FROM rules"), 1);
    assert_eq!(
        ledger_rows(&data)[2..],
        [
            "rule_pause done shop alert rule 1: paused \"a\"",
            "rule_pause error shop alert rule 1: paused \"a\"; rule 1 is paused already",
            "rule_pause error shop alert rule 2: paused \"d\"; rule 2 is a draft, which sends nothing: davy rule remove 2 removes it",
            "rule_resume done shop alert rule 1: resumed \"a\"",
            "rule_resume error shop alert rule 1: resumed \"a\"; rule 1 is live already",
            "rule_resume error shop alert rule 2: resumed \"d\"; rule 2 is a draft: davy rule live 2 makes it live",
            "rule_remove done shop alert rule 1: removed \"a\": a new issue opens",
            "rule_remove error  alert rule 1: removed rule 1; no rule 1",
            "rule_pause error  alert rule 1: paused rule 1; no rule 1",
            "rule_resume error  alert rule 1: resumed rule 1; no rule 1",
        ]
    );
    let destructive = count(
        &data,
        "SELECT count(*) FROM ledger WHERE destructive=1 AND action='rule_remove' AND outcome='done'",
    );
    assert_eq!(destructive, 1);
}

#[test]
fn a_removed_channel_leaves_no_target_and_pauses_the_rule_it_was_the_last_of() {
    let data = data("rule-channel-remove");
    rule(
        &data,
        "add --project shop --name only --when issue.new --to 1",
    )
    .unwrap();
    rule(
        &data,
        "add --project shop --name both --when issue.new --to 1 --to 3",
    )
    .unwrap();
    let mut out = Vec::new();
    crate::alert::cli::remove(&mut out, &data, 1, NOW).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "rule 1 \"only\" is paused: channel 1 was the last it told; davy rule live 1 --to CHANNEL makes it live again\n\
         rule 2 \"both\" no longer tells channel 1\n"
    );
    assert_eq!(
        count(
            &data,
            "SELECT count(*) FROM rule_targets WHERE channel_id=1"
        ),
        0
    );
    assert_eq!(
        count(&data, "SELECT count(*) FROM rules WHERE state='paused'"),
        1
    );
    assert_eq!(
        ledger_rows(&data)[2..],
        [
            "rule_pause done shop alert rule 1: paused \"only\": channel 1, the last it told, was removed"
        ]
    );
    assert_eq!(
        crate::alert::cli::remove(&mut Vec::new(), &data, 1, NOW)
            .unwrap_err()
            .to_string(),
        "no channel 1"
    );
    // The paused rule goes live again with another channel.
    assert_eq!(
        rule(&data, "live 1 --yes --to 3").unwrap(),
        "rule 1 \"only\" is live\n"
    );
}

#[test]
fn channel_issues_is_behind_its_flag_and_stores_the_setting() {
    let data = data("rule-channel-issues");
    let d = data.display().to_string();
    let issues = |extra: &[&str]| {
        let argv = [
            [
                "davy",
                "channel",
                "issues",
                "1",
                "rules",
                "--data",
                d.as_str(),
            ]
            .as_slice(),
            extra,
        ]
        .concat();
        match Cli::try_parse_from(argv).unwrap().command {
            Top::Channel(c) => {
                crate::alert::cli::run(&mut Vec::new(), c).map_err(|e| e.to_string())
            }
            Top::Rule(_) => unreachable!(),
        }
    };
    assert_eq!(
        issues(&[]).unwrap_err(),
        "davy channel issues is not finished, so it is off in this release"
    );
    assert_eq!(
        count(&data, "SELECT count(*) FROM channels WHERE issues='rules'"),
        0
    );
    issues(&["--unstable-rules"]).unwrap();
    assert_eq!(
        count(
            &data,
            "SELECT count(*) FROM channels WHERE id=1 AND issues='rules'"
        ),
        1
    );
    let argv = [
        "davy",
        "channel",
        "issues",
        "9",
        "all",
        "--data",
        d.as_str(),
        "--unstable-rules",
    ];
    let Top::Channel(c) = Cli::try_parse_from(argv).unwrap().command else {
        unreachable!()
    };
    assert_eq!(
        crate::alert::cli::run(&mut Vec::new(), c)
            .unwrap_err()
            .to_string(),
        "no channel 9"
    );
}
