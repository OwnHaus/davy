use super::*;
use crate::self_report::{self, Sink};
use crate::{
    rules::{Name, Rule, Targets},
    store::{self as db, Job, Write, new_issues::NewIssues},
};
use serde_json::json;
use tokio::sync::oneshot;

/// 2026-11-25T10:00:00Z, the start of an hour.
const HOUR: i64 = 1_795_600_800_000;

/// `shop`, 1, and `blog`, 2, with the confirmed channels 1, a webhook of
/// shop, 2, Slack of every project, and 3, e-mail of shop.
fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    db::init(&mut c).unwrap();
    for slug in ["shop", "blog"] {
        db::create_project(&c, slug).unwrap();
    }
    c.execute_batch(
        "INSERT INTO channels(id, project_id, kind, url, secret, created_at, confirmed_at) VALUES
           (1, 1, 'webhook', 'https://hooks.example/a', 's', 1, 1),
           (2, NULL, 'slack', 'https://hooks.slack.com/b', NULL, 1, 1),
           (3, 1, 'email', 'mailto:ops@example.com', NULL, 1, 1);",
    )
    .unwrap();
    c
}

/// The writer's state of a server started with `--unstable-rules`.
fn with_rules() -> NewIssues {
    let url = url::Url::parse("https://davy.example/").unwrap();
    NewIssues::default().with_rules(Some(OnEvents::new(&url)))
}

/// Adds a rule of `kind` to shop telling `targets`, filtered by `level`
/// and `environment`, and gives its id.
fn rule(
    c: &Connection,
    kind: &str,
    filter: (Option<&str>, Option<&str>),
    targets: &[i64],
    state: State,
) -> i64 {
    let params = Params {
        level: filter.0.map(str::to_owned),
        environment: filter.1.map(str::to_owned),
        ..Params::default()
    };
    let rule = Rule::new(
        Name::parse("checkout errors").unwrap(),
        Condition::parse(kind, params).unwrap(),
        Targets::parse(targets.to_vec()).unwrap(),
        Severity::Critical,
        None,
        state,
    )
    .unwrap();
    crate::rules::store::add(c, "shop", &rule, "cli", HOUR - 1)
        .unwrap()
        .unwrap()
}

/// An error of `message` at `level` in `environment`, received at `at`.
fn error(n: u32, message: &str, level: &str, environment: Option<&str>, at: i64) -> ErrorEvent {
    let mut json = json!({
        "event_id": format!("{n:032x}"),
        "message": message,
        "level": level,
    });
    if let Some(environment) = environment {
        json["environment"] = environment.into();
    }
    let mut e = ErrorEvent::parse(json).unwrap();
    e.received_at = at;
    e.timestamp = at;
    e
}

/// Stores `events` of shop as the writer does, in one batch.
fn send(c: &mut Connection, issues: &mut NewIssues, events: Vec<ErrorEvent>) -> db::Outcome {
    let job = Job::Ingest {
        project: 1,
        events,
        held: crate::http::body::Budget::new(0).hold(),
    };
    let batch = [Write {
        job,
        done: oneshot::channel().0,
    }];
    db::write_batch_with(c, &batch, issues).pop().unwrap()
}

fn number(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// The type of each notification of `channel`, oldest first.
fn types(c: &Connection, channel: i64) -> Vec<String> {
    c.prepare("SELECT type FROM notifications WHERE channel_id=?1 ORDER BY id")
        .unwrap()
        .query_map([channel], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_firing_and_its_event_are_one_transaction() {
    let mut c = memory();
    let mut issues = with_rules();
    let id = rule(&c, "issue.new", (None, None), &[1], State::Live);
    assert_eq!(
        send(
            &mut c,
            &mut issues,
            vec![error(1, "boom", "error", None, HOUR)]
        ),
        Ok(())
    );
    let firing: (i64, i64, i64, i64, i64, String) = c
        .query_row(
            "SELECT rule_id, issue_id, opened_at, closed_at, value, outcome FROM rule_firings",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(firing, (id, 1, HOUR, HOUR, 1, "sent".to_owned()));
    assert_eq!(
        number(
            &c,
            "SELECT firing_id FROM notifications WHERE type='rule.fired'"
        ),
        1
    );
    // A firing that cannot be stored takes its event with it.
    c.execute_batch(
        "CREATE TRIGGER no_firing BEFORE INSERT ON rule_firings BEGIN SELECT RAISE(ABORT, 'no firing'); END;",
    )
    .unwrap();
    let failed = send(
        &mut c,
        &mut issues,
        vec![error(2, "bang", "error", None, HOUR + 1)],
    );
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(number(&c, "SELECT count(*) FROM events"), 1);
    assert_eq!(number(&c, "SELECT count(*) FROM issues"), 1);
    assert_eq!(number(&c, "SELECT count(*) FROM rule_firings"), 1);
    assert_eq!(number(&c, "SELECT count(*) FROM notifications"), 3);
}

#[test]
fn a_filtered_level_or_environment_fires_nothing() {
    let mut c = memory();
    let mut issues = with_rules();
    rule(
        &c,
        "issue.new",
        (Some("error"), Some("production")),
        &[1],
        State::Live,
    );
    let events = vec![
        error(1, "warned", "warning", Some("production"), HOUR),
        error(2, "staged", "error", Some("staging"), HOUR + 1),
        error(3, "nowhere", "error", None, HOUR + 2),
        error(4, "cased", "error", Some("Production"), HOUR + 3),
        error(5, "fatal", "fatal", Some("production"), HOUR + 4),
        error(6, "error", "error", Some("production"), HOUR + 5),
    ];
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    let fired: Vec<String> = c
        .prepare(
            "SELECT i.title FROM rule_firings f JOIN issues i ON i.id=f.issue_id ORDER BY f.id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(fired, ["fatal", "error"]);
}

#[test]
fn the_21st_firing_of_an_hour_is_suppressed_and_the_built_in_notice_still_goes() {
    let mut c = memory();
    let mut issues = with_rules();
    rule(&c, "issue.new", (None, None), &[1], State::Live);
    // Numbers are grouped away, so each issue is named by a letter.
    let events = ('a'..='u')
        .zip(0..)
        .map(|(l, n)| error(n, &format!("error {l}"), "error", None, HOUR + i64::from(n)))
        .collect();
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    let outcomes: Vec<String> = c
        .prepare("SELECT outcome FROM rule_firings ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(outcomes[..20], ["sent"; 20]);
    assert_eq!(outcomes[20], "suppressed");
    let mut want = vec!["rule.fired"; 20];
    want.push("issue.new");
    assert_eq!(types(&c, 1), want);
    // A millisecond before the first is an hour old, the cap still holds.
    let edge = vec![error(29, "edge", "error", None, HOUR + HOUR_MS - 1)];
    assert_eq!(send(&mut c, &mut issues, edge), Ok(()));
    assert_eq!(
        number(
            &c,
            "SELECT outcome='suppressed' FROM rule_firings ORDER BY id DESC LIMIT 1"
        ),
        1
    );
    // An hour after the first, the rule sends again.
    let later = vec![error(30, "later", "error", None, HOUR + HOUR_MS)];
    assert_eq!(send(&mut c, &mut issues, later), Ok(()));
    assert_eq!(
        number(
            &c,
            "SELECT outcome='sent' FROM rule_firings ORDER BY id DESC LIMIT 1"
        ),
        1
    );
}

#[test]
fn a_draft_stores_draft_and_queues_nothing() {
    let mut c = memory();
    let mut issues = with_rules();
    rule(&c, "issue.new", (None, None), &[1], State::Draft);
    rule(&c, "issue.new", (None, None), &[1], State::Paused);
    assert_eq!(
        send(
            &mut c,
            &mut issues,
            vec![error(1, "boom", "error", None, HOUR)]
        ),
        Ok(())
    );
    let outcomes: String = c
        .query_row(
            "SELECT group_concat(rule_id || outcome) FROM rule_firings",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(outcomes, "1draft");
    assert_eq!(
        number(
            &c,
            "SELECT count(*) FROM notifications WHERE type='rule.fired'"
        ),
        0
    );
    assert_eq!(types(&c, 1), ["issue.new"]);
}

#[test]
fn a_rule_and_the_built_in_notice_never_both_tell_one_channel_of_one_event() {
    let mut c = memory();
    let mut issues = with_rules();
    rule(&c, "issue.new", (None, None), &[1, 2], State::Live);
    rule(&c, "issue.regressed", (None, None), &[1], State::Live);
    assert_eq!(
        send(
            &mut c,
            &mut issues,
            vec![error(1, "boom", "error", None, HOUR)]
        ),
        Ok(())
    );
    assert_eq!(types(&c, 1), ["rule.fired"]);
    assert_eq!(types(&c, 2), ["rule.fired"]);
    assert_eq!(types(&c, 3), ["issue.new"]);
    c.execute(
        "UPDATE issues SET status='resolved', resolved_at=?1",
        [HOUR + 10],
    )
    .unwrap();
    assert_eq!(
        send(
            &mut c,
            &mut issues,
            vec![error(2, "boom", "error", None, HOUR + 20)]
        ),
        Ok(())
    );
    assert_eq!(types(&c, 1), ["rule.fired", "rule.fired"]);
    assert_eq!(types(&c, 2), ["rule.fired", "issue.regressed"]);
    assert_eq!(types(&c, 3), ["issue.new", "issue.regressed"]);
    // Each rule's notice is its own: two rules that tell one channel
    // queue two, and the built-in notice none.
    rule(&c, "issue.new", (None, None), &[1], State::Live);
    let other = vec![error(3, "other", "error", None, HOUR + 30)];
    assert_eq!(send(&mut c, &mut issues, other), Ok(()));
    assert_eq!(types(&c, 1)[2..], ["rule.fired", "rule.fired"]);
    assert_eq!(types(&c, 3)[2..], ["issue.new"]);
}

#[test]
fn a_channel_set_to_rules_gets_no_digest_and_hears_its_rules() {
    let mut c = memory();
    let mut issues = with_rules();
    assert!(crate::rules::store::set_issues(&c, 3, true).unwrap());
    let events = vec![
        error(1, "one", "error", None, HOUR),
        error(2, "two", "error", None, HOUR + 1),
    ];
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    assert_eq!(types(&c, 1), ["issue.new", "issue.new"]);
    assert_eq!(types(&c, 3), Vec::<String>::new());
    let url = url::Url::parse("https://davy.example/").unwrap();
    let due = alert::store::due(&c, HOUR + 60_000, &url, true).unwrap();
    let channels: Vec<i64> = due.iter().map(|d| d.channel).collect();
    assert_eq!(channels, [1, 2]);
    rule(&c, "issue.new", (None, None), &[3], State::Live);
    let third = vec![error(3, "three", "error", None, HOUR + 2)];
    assert_eq!(send(&mut c, &mut issues, third), Ok(()));
    assert_eq!(types(&c, 3), ["rule.fired"]);
}

#[test]
fn a_server_without_the_flag_queues_nothing_of_rules() {
    let mut c = memory();
    let mut issues = NewIssues::default();
    rule(&c, "issue.new", (None, None), &[1], State::Live);
    assert!(crate::rules::store::set_issues(&c, 3, true).unwrap());
    assert_eq!(
        send(
            &mut c,
            &mut issues,
            vec![error(1, "boom", "error", None, HOUR)]
        ),
        Ok(())
    );
    assert_eq!(number(&c, "SELECT count(*) FROM rule_firings"), 0);
    // Without the flag the setting is not read: every channel hears as
    // before rules.
    for channel in [1, 2, 3] {
        assert_eq!(types(&c, channel), ["issue.new"]);
    }
}

#[test]
fn a_rule_notice_has_room_when_issue_notices_fill_their_class() {
    let mut c = memory();
    let mut issues = with_rules();
    c.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO notifications(channel_id, type, payload, created_at, next_at, issue)
         SELECT 1, 'issue.new', '', 1, 1, '{}' FROM n",
    )
    .unwrap();
    rule(&c, "issue.new", (None, None), &[1], State::Live);
    assert_eq!(
        send(
            &mut c,
            &mut issues,
            vec![error(1, "boom", "error", None, HOUR)]
        ),
        Ok(())
    );
    assert_eq!(
        number(
            &c,
            "SELECT count(*) FROM notifications WHERE channel_id=1 AND type='rule.fired'"
        ),
        1
    );
    assert_eq!(number(&c, "SELECT dropped FROM channels WHERE id=1"), 0);
}

#[test]
fn the_reads_of_the_writer_go_through_their_indexes() {
    let c = memory();
    let plan = |sql: &str| -> String {
        c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let candidates = plan(
        &CANDIDATES
            .replace("?1", "1")
            .replace("?2", "'issue.new'")
            .replace("?3", "0"),
    );
    assert!(
        candidates.contains("SEARCH r USING INDEX rules_project (project_id=? AND kind=?)"),
        "{candidates}"
    );
    let capped = plan(&CAPPED.replace("?1", "1").replace("?2", "19"));
    assert!(
        capped.contains("SEARCH rule_firings USING INDEX rule_firings_rule (rule_id=?)"),
        "{capped}"
    );
    assert!(!capped.contains("TEMP B-TREE"), "{capped}");
}

/// What `rule_firings` holds, as `rule_id outcome` lines.
fn firings(c: &Connection) -> Vec<String> {
    c.prepare("SELECT rule_id || ' ' || outcome FROM rule_firings ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn the_cap_reads_no_firing_older_than_the_hour() {
    let c = memory();
    let id = rule(&c, "issue.new", (None, None), &[1], State::Live);
    // A draft that held 5000 firings over the weeks before it went live,
    // then three sent and two suppressed in the hour.
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<5000)
         INSERT INTO rule_firings(rule_id, opened_at, closed_at, value, outcome)
         SELECT ?1, ?2 - i*60000, ?2 - i*60000, 1, iif(i%2, 'draft', 'suppressed') FROM n ORDER BY i DESC",
        params![id, HOUR - HOUR_MS],
    )
    .unwrap();
    let add = |outcome: &str, at: i64| {
        c.execute(
            "INSERT INTO rule_firings(rule_id, opened_at, closed_at, value, outcome) VALUES (?1, ?2, ?2, 1, ?3)",
            params![id, at, outcome],
        )
        .unwrap();
    };
    for (n, outcome) in ["sent", "suppressed", "sent", "suppressed", "sent"]
        .into_iter()
        .enumerate()
    {
        add(outcome, HOUR + i64::try_from(n).unwrap());
    }
    // The five of the hour and the first older one, which ends the walk.
    assert_eq!(cap_read(&c, id, 20, HOUR + 10).unwrap(), (false, 6));
    // The walk ends at the third sent one when three is the cap.
    assert_eq!(cap_read(&c, id, 3, HOUR + 10).unwrap(), (true, 5));
}

#[test]
fn a_channel_whose_rule_notices_fill_their_class_gets_the_built_in_notice() {
    let mut c = memory();
    let mut issues = with_rules();
    c.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO notifications(channel_id, type, payload, created_at, next_at)
         SELECT 1, 'rule.fired', '', 1, 1 FROM n",
    )
    .unwrap();
    rule(&c, "issue.new", (None, None), &[1, 2], State::Live);
    let events = vec![error(1, "boom", "error", None, HOUR)];
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    assert_eq!(types(&c, 1)[100..], ["issue.new"]);
    assert_eq!(number(&c, "SELECT dropped FROM channels WHERE id=1"), 1);
    assert_eq!(types(&c, 2), ["rule.fired"]);
}

#[test]
fn a_server_without_the_flag_sends_no_rule_notice_that_waits() {
    let mut c = memory();
    let mut issues = with_rules();
    rule(&c, "issue.new", (None, None), &[1], State::Live);
    let events = vec![error(1, "boom", "error", None, HOUR)];
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    alert::store::notify(&c, 1, &Notice::Test, HOUR + 1).unwrap();
    let url = url::Url::parse("https://davy.example/").unwrap();
    let due = |rules: bool| -> Vec<String> {
        alert::store::due(&c, HOUR + 60_000, &url, rules)
            .unwrap()
            .iter()
            .map(|d| {
                let kind: String = c
                    .query_row("SELECT type FROM notifications WHERE id=?1", [d.id], |r| {
                        r.get(0)
                    })
                    .unwrap();
                format!("{} {kind}", d.channel)
            })
            .collect()
    };
    // The rule's row waits and holds back nothing behind it.
    assert_eq!(due(false), ["2 issue.new", "3 issue.new", "1 test"]);
    assert_eq!(due(true), ["1 rule.fired", "2 issue.new", "3 issue.new"]);
}

#[test]
fn a_live_rule_no_target_of_which_can_hear_tells_nobody_and_uses_no_cap() {
    let mut c = memory();
    let mut issues = with_rules();
    let id = rule(&c, "issue.new", (None, None), &[3], State::Live);
    // No command leaves a live rule so: a target that is no longer
    // confirmed, as an edited store can hold.
    c.execute("UPDATE channels SET confirmed_at=NULL WHERE id=3", [])
        .unwrap();
    let events = vec![error(1, "boom", "error", None, HOUR)];
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    assert_eq!(firings(&c), [format!("{id} suppressed")]);
    assert_eq!(cap_read(&c, id, 1, HOUR + 1).unwrap(), (false, 1));
    assert_eq!(types(&c, 1), ["issue.new"]);
    assert_eq!(types(&c, 3), Vec::<String>::new());
}

#[test]
fn an_expired_draft_fires_nothing() {
    let mut c = memory();
    let mut issues = with_rules();
    rule(&c, "issue.new", (None, None), &[], State::Draft);
    c.execute("UPDATE rules SET expires_at=?1", [HOUR]).unwrap();
    let events = vec![error(1, "boom", "error", None, HOUR)];
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    assert_eq!(firings(&c), Vec::<String>::new());
    assert_eq!(types(&c, 1), ["issue.new"]);
}

#[test]
fn a_rule_of_a_project_being_removed_fires_nothing() {
    let mut c = memory();
    let mut issues = NewIssues::default();
    let events = vec![error(1, "boom", "error", None, HOUR)];
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    rule(&c, "issue.regressed", (None, None), &[1], State::Live);
    c.execute_batch("INSERT INTO removed_projects(id, slug, removed_at) VALUES (1, 'shop', 0)")
        .unwrap();
    let issue = alert::Issue {
        id: 1,
        title: "boom".into(),
        culprit: None,
        level: "error".into(),
        release: None,
    };
    let e = error(2, "boom", "error", None, HOUR + 1);
    let notice = Notice::IssueRegressed(issue);
    let url = url::Url::parse("https://davy.example/").unwrap();
    on_issue(&c, 1, &notice, &e, Some(&OnEvents::new(&url))).unwrap();
    assert_eq!(firings(&c), Vec::<String>::new());
    assert_eq!(types(&c, 1), ["issue.new"]);
}

#[test]
fn a_rule_whose_condition_cannot_be_read_is_reported_and_costs_no_event() {
    let mut c = memory();
    let mut issues = with_rules();
    let id = rule(&c, "issue.new", (None, None), &[1], State::Live);
    c.execute("UPDATE rules SET condition='{\"threshold\": 5}'", [])
        .unwrap();
    let _lock = self_report::install_lock();
    let (sink, lines) = Sink::unlimited(64);
    let installed = self_report::install(&sink);
    let events = vec![error(1, "boom", "error", None, HOUR)];
    assert_eq!(send(&mut c, &mut issues, events), Ok(()));
    drop(installed);
    let warned: Vec<String> = lines
        .try_iter()
        .filter(|l| l.component == "rules" && l.message.starts_with(&format!("rule {id} ")))
        .map(|l| l.message)
        .collect();
    assert_eq!(
        warned,
        [format!(
            "rule {id} is not evaluated, as Davy cannot read what is stored: issue.new takes level and environment, and no threshold"
        )]
    );
    assert_eq!(number(&c, "SELECT count(*) FROM events"), 1);
    assert_eq!(firings(&c), Vec::<String>::new());
    assert_eq!(types(&c, 1), ["issue.new"]);
}

#[test]
fn a_channel_of_every_project_set_to_rules_hears_only_its_rules() {
    let mut c = memory();
    let mut issues = with_rules();
    assert!(crate::rules::store::set_issues(&c, 2, true).unwrap());
    let first = vec![error(1, "one", "error", None, HOUR)];
    assert_eq!(send(&mut c, &mut issues, first), Ok(()));
    assert_eq!(types(&c, 2), Vec::<String>::new());
    rule(&c, "issue.new", (None, None), &[2], State::Live);
    let second = vec![error(2, "two", "error", None, HOUR + 1)];
    assert_eq!(send(&mut c, &mut issues, second), Ok(()));
    assert_eq!(types(&c, 2), ["rule.fired"]);
    assert_eq!(types(&c, 1), ["issue.new", "issue.new"]);
}
