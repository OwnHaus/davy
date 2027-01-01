use super::*;
use crate::store as db;
use rusqlite::Connection;

/// 2025-11-22 12:30 UTC.
const NOW: i64 = 1_763_814_600_000;
const DAY: i64 = 86_400_000;

/// A store with `shop`, 1, and `api`, 2, and the channels 1 of shop, 2 of
/// api, 3 of every project and 4 of shop, which waits for its recipient.
fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    db::init(&mut c).unwrap();
    for slug in ["shop", "api"] {
        db::create_project(&c, slug).unwrap();
    }
    c.execute_batch(
        "INSERT INTO channels(id, project_id, kind, url, created_at, confirmed_at) VALUES
           (1, 1, 'slack', 'https://hooks.slack.com/a', 1, 1),
           (2, 2, 'webhook', 'https://example.com/b', 1, 1),
           (3, NULL, 'webhook', 'https://example.com/c', 1, 1),
           (4, 1, 'email', 'ops@example.com', 1, NULL);
         INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,level,status,first_seen,last_seen,event_count)
           VALUES (1, 1, 1, 'f', 'boom', 'error', 'unresolved', 1, 1, 1);",
    )
    .unwrap();
    c
}

fn rule(kind: &str, targets: &[i64], state: State) -> Rule {
    let params = if kind == "log.count" {
        Params {
            threshold: Some(50),
            window: Some("5m".into()),
            query: Some("payment".into()),
            ..Params::default()
        }
    } else if kind.starts_with("span.") {
        crate::rules::fixture::spans(5, 20)
    } else {
        Params::default()
    };
    Rule::new(
        Name::parse("new errors").unwrap(),
        Condition::parse(kind, params).unwrap(),
        Targets::parse(targets.to_vec()).unwrap(),
        Severity::Error,
        None,
        state,
    )
    .unwrap()
}

fn live(targets: &[i64]) -> Rule {
    rule("issue.new", targets, State::Live)
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn a_rule_is_stored_and_read_back_as_given() {
    let c = memory();
    let given = rule("log.count", &[3, 1], State::Live);
    let id = add(&c, "shop", &given, "cli", NOW).unwrap().unwrap();
    let stored = get(&c, id, NOW).unwrap().unwrap();
    // The targets come back by channel id.
    let mut want = given.clone();
    want.targets = Targets::parse(vec![1, 3]).unwrap();
    assert_eq!(stored.rule, want);
    assert_eq!(
        (
            stored.project,
            stored.slug.as_str(),
            stored.created_by.as_str()
        ),
        (1, "shop", "cli")
    );
    assert_eq!((stored.created_at, stored.expires_at), (NOW, None));
    assert_eq!(load(&c, Some(2), NOW).unwrap(), vec![]);
    assert_eq!(load(&c, None, NOW).unwrap(), vec![stored]);
}

#[test]
fn a_tracker_takes_rules_about_issues_and_no_other() {
    let c = memory();
    c.execute_batch(
        "INSERT INTO channels(id, project_id, kind, url, created_at, confirmed_at) VALUES
           (5, 1, 'github', 'https://api.github.com/repos/acme/shop/issues', 1, 1),
           (6, NULL, 'linear', 'https://api.linear.app/graphql', 1, 1);",
    )
    .unwrap();
    for (id, name) in [(5, "GitHub"), (6, "Linear")] {
        assert_eq!(
            add(
                &c,
                "shop",
                &rule("log.count", &[1, id], State::Live),
                "cli",
                NOW
            )
            .unwrap(),
            Err(format!(
                "channel {id} opens issues in {name}, so it takes rules about issues: log.count has no issue to open"
            ))
        );
        assert_eq!(
            add(
                &c,
                "shop",
                &rule("span.latency", &[id], State::Live),
                "cli",
                NOW
            )
            .unwrap(),
            Err(format!(
                "channel {id} opens issues in {name}, so it takes rules about issues: span.latency has no issue to open"
            ))
        );
    }
    assert!(add(&c, "shop", &live(&[5, 6]), "cli", NOW).unwrap().is_ok());
}

#[test]
fn a_rule_tells_only_confirmed_channels_of_its_project_or_of_all() {
    let c = memory();
    let refused = |targets: &[i64]| add(&c, "shop", &live(targets), "cli", NOW).unwrap();
    assert_eq!(refused(&[9]), Err("no channel 9".into()));
    assert_eq!(
        refused(&[1, 2]),
        Err("channel 2 belongs to api, and the rule to shop".into())
    );
    assert_eq!(
        refused(&[4]),
        Err(
            "channel 4 waits for its recipient to confirm it: davy channel confirm 4 confirms it"
                .into()
        )
    );
    assert_eq!(
        add(&c, "nope", &live(&[1]), "cli", NOW).unwrap(),
        Err(db::live_project(&c, "nope").unwrap().unwrap_err())
    );
    assert_eq!(count(&c, "SELECT count(*) FROM rules"), 0);
    assert!(refused(&[1, 3]).is_ok());
}

#[test]
fn a_project_holds_10_span_rules_of_both_kinds() {
    let c = memory();
    let draft = |kind| add(&c, "shop", &rule(kind, &[], State::Draft), "cli", NOW).unwrap();
    for n in 0..10 {
        draft(["span.latency", "span.error_rate"][n % 2]).unwrap();
    }
    assert_eq!(
        draft("span.latency"),
        Err("shop has 10 span rules, the most a project holds: remove one first".into())
    );
    assert!(draft("log.count").is_ok());
}

#[test]
fn a_project_holds_50_rules_and_10_log_count_rules() {
    let c = memory();
    for _ in 0..10 {
        add(
            &c,
            "shop",
            &rule("log.count", &[], State::Draft),
            "cli",
            NOW,
        )
        .unwrap()
        .unwrap();
    }
    assert_eq!(
        add(
            &c,
            "shop",
            &rule("log.count", &[], State::Draft),
            "cli",
            NOW
        )
        .unwrap(),
        Err("shop has 10 log.count rules, the most a project holds: remove one first".into())
    );
    for _ in 10..50 {
        add(&c, "shop", &live(&[1]), "cli", NOW).unwrap().unwrap();
    }
    assert_eq!(
        add(&c, "shop", &live(&[1]), "cli", NOW).unwrap(),
        Err("shop has 50 rules, the most a project holds: remove one first".into())
    );
    // Another project has room of its own.
    assert!(add(&c, "api", &live(&[2]), "cli", NOW).unwrap().is_ok());
    // A draft past its expiry holds no room.
    c.execute("UPDATE rules SET expires_at=?1 WHERE id=11", [NOW])
        .unwrap();
    assert!(add(&c, "shop", &live(&[1]), "cli", NOW).unwrap().is_ok());
}

#[test]
fn a_draft_goes_live_paused_and_live_again() {
    let c = memory();
    let id = add(
        &c,
        "shop",
        &rule("issue.new", &[], State::Draft),
        "cli",
        NOW,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        make_live(&c, id, None, NOW).unwrap(),
        Err(format!(
            "rule {id} tells no channel: name one with --to CHANNEL"
        ))
    );
    assert_eq!(
        pause(&c, id, NOW).unwrap(),
        Err(format!(
            "rule {id} is a draft, which sends nothing: davy rule remove {id} removes it"
        ))
    );
    assert_eq!(
        resume(&c, id, NOW).unwrap(),
        Err(format!(
            "rule {id} is a draft: davy rule live {id} makes it live"
        ))
    );
    c.execute(
        "UPDATE rules SET expires_at=?1 WHERE id=?2",
        [NOW + DAY, id],
    )
    .unwrap();
    let to = Targets::parse(vec![3]).unwrap();
    make_live(&c, id, Some(&to), NOW).unwrap().unwrap();
    let now = get(&c, id, NOW).unwrap().unwrap();
    assert_eq!((now.rule.state, now.expires_at), (State::Live, None));
    assert_eq!(now.rule.targets, to);
    assert_eq!(
        make_live(&c, id, None, NOW).unwrap(),
        Err(format!("rule {id} is live already"))
    );
    c.execute(
        "INSERT INTO rule_firings(rule_id, issue_id, opened_at, value, outcome) VALUES (?1, 1, 1, 1, 'sent')",
        [id],
    )
    .unwrap();
    pause(&c, id, NOW).unwrap().unwrap();
    assert_eq!(
        pause(&c, id, NOW).unwrap(),
        Err(format!("rule {id} is paused already"))
    );
    // Its open firing closed with the pause.
    assert_eq!(
        count(&c, "SELECT closed_at FROM rule_firings"),
        NOW,
        "a paused rule is not evaluated, so nothing it opened stays open"
    );
    resume(&c, id, NOW).unwrap().unwrap();
    assert_eq!(get(&c, id, NOW).unwrap().unwrap().rule.state, State::Live);
    assert_eq!(
        resume(&c, id, NOW).unwrap(),
        Err(format!("rule {id} is live already"))
    );
}

#[test]
fn removing_a_rule_leaves_no_row_of_it() {
    let c = memory();
    let id = add(&c, "shop", &live(&[1, 3]), "cli", NOW)
        .unwrap()
        .unwrap();
    c.execute(
        "INSERT INTO rule_firings(rule_id, issue_id, opened_at, value, outcome) VALUES (?1, 1, 1, 1, 'sent')",
        [id],
    )
    .unwrap();
    let (was, _) = removing(&c, id, NOW).unwrap().unwrap();
    assert_eq!(was.id, id);
    // It is paused until its firings are gone, and its open one closed.
    assert_eq!(get(&c, id, NOW).unwrap().unwrap().rule.state, State::Paused);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM rule_firings WHERE closed_at IS NULL"
        ),
        0
    );
    assert!(delete_some(&c, id).unwrap());
    for table in ["rules", "rule_targets", "rule_firings"] {
        assert_eq!(
            count(&c, &format!("SELECT count(*) FROM {table}")),
            0,
            "{table}"
        );
    }
    assert_eq!(removing(&c, id, NOW).unwrap(), Err(format!("no rule {id}")));
}

/// Gives rule `id` 1,500 firings, half a batch more than one.
fn many_firings(c: &Connection, id: i64) {
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1500)
         INSERT INTO rule_firings(rule_id, opened_at, closed_at, value, outcome)
         SELECT ?1, i, i, 1, 'draft' FROM n",
        [id],
    )
    .unwrap();
}

#[test]
fn a_rule_with_many_firings_goes_a_batch_at_a_time() {
    let c = memory();
    let id = add(&c, "shop", &live(&[1]), "cli", NOW).unwrap().unwrap();
    many_firings(&c, id);
    removing(&c, id, NOW).unwrap().unwrap();
    assert!(!delete_some(&c, id).unwrap());
    assert_eq!(count(&c, "SELECT count(*) FROM rule_firings"), 500);
    assert_eq!(count(&c, "SELECT count(*) FROM rules"), 1);
    assert!(delete_some(&c, id).unwrap());
    assert_eq!(count(&c, "SELECT count(*) FROM rules"), 0);
}

#[test]
fn a_firing_id_is_never_used_twice() {
    let c = memory();
    let id = add(&c, "shop", &live(&[1]), "cli", NOW).unwrap().unwrap();
    let fire = || {
        c.execute(
            "INSERT INTO rule_firings(rule_id, opened_at, closed_at, value, outcome) VALUES (?1, 1, 1, 1, 'sent')",
            [id],
        )
        .unwrap();
        c.last_insert_rowid()
    };
    let first = fire();
    c.execute("DELETE FROM rule_firings WHERE id=?1", [first])
        .unwrap();
    assert_eq!((first, fire()), (1, 2));
}

#[test]
fn the_batches_of_firings_the_open_count_and_closing_drafts_read_an_index() {
    let c = memory();
    for sql in [FIRINGS_OF, CLOSED, super::super::read::OPEN, CLOSE_DRAFTS] {
        let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let unbound = rusqlite::params_from_iter(std::iter::repeat_n(
            rusqlite::types::Null,
            q.parameter_count(),
        ));
        let plan: Vec<String> = q
            .query_map(unbound, |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !plan.iter().any(|l| l.starts_with("SCAN rule_firings")),
            "{sql}: {plan:?}"
        );
        let index = if [super::super::read::OPEN, CLOSE_DRAFTS].contains(&sql) {
            "rule_firings_open"
        } else {
            "USING"
        };
        assert!(plan.iter().any(|l| l.contains(index)), "{sql}: {plan:?}");
    }
}

#[test]
fn a_removed_channel_leaves_its_rules_and_pauses_one_it_was_the_last_of() {
    let c = memory();
    let both = add(&c, "shop", &live(&[1, 3]), "cli", NOW)
        .unwrap()
        .unwrap();
    let alone = add(&c, "shop", &live(&[3]), "cli", NOW).unwrap().unwrap();
    let draft = add(
        &c,
        "api",
        &rule("issue.new", &[3], State::Draft),
        "cli",
        NOW,
    )
    .unwrap()
    .unwrap();
    let untold = without_channel(&c, 3, NOW).unwrap();
    let names = |id: i64, slug: &str, paused: bool| Untold {
        id,
        slug: slug.into(),
        name: "new errors".into(),
        paused,
    };
    assert_eq!(
        untold,
        vec![
            names(both, "shop", false),
            names(alone, "shop", true),
            names(draft, "api", false),
        ]
    );
    assert!(crate::alert::store::remove(&c, 3).unwrap());
    let state = |id| get(&c, id, NOW).unwrap().unwrap().rule;
    assert_eq!(state(both).targets.ids(), [1]);
    assert_eq!(state(alone).state, State::Paused);
    assert_eq!(state(draft).state, State::Draft);
    assert_eq!(
        count(&c, "SELECT count(*) FROM rule_targets WHERE channel_id=3"),
        0
    );
    // A channel removed without asking first leaves no target either.
    assert!(crate::alert::store::remove(&c, 1).unwrap());
    assert_eq!(count(&c, "SELECT count(*) FROM rule_targets"), 0);
}

#[test]
fn a_removed_channel_names_and_pauses_only_the_rules_shown() {
    let c = memory();
    let expired = add(
        &c,
        "shop",
        &rule("issue.new", &[3], State::Draft),
        "cli",
        NOW,
    )
    .unwrap()
    .unwrap();
    let going = add(&c, "api", &live(&[3]), "cli", NOW).unwrap().unwrap();
    c.execute_batch(&format!(
        "UPDATE rules SET expires_at={NOW} WHERE id={expired};
         INSERT INTO removed_projects(id, slug, removed_at) VALUES (2, 'api', 1);"
    ))
    .unwrap();
    assert_eq!(without_channel(&c, 3, NOW).unwrap(), vec![]);
    assert_eq!(count(&c, "SELECT count(*) FROM rule_targets"), 0);
    let state = format!("SELECT state='live' FROM rules WHERE id={going}");
    assert_eq!(count(&c, &state), 1);
}

#[test]
fn the_sweep_takes_an_expired_draft_with_many_firings_a_batch_a_pass() {
    let c = memory();
    let draft = add(
        &c,
        "shop",
        &rule("issue.new", &[1], State::Draft),
        "cli",
        NOW,
    )
    .unwrap()
    .unwrap();
    many_firings(&c, draft);
    // Firings closed now, so only the expired draft's own batch takes them.
    c.execute_batch(&format!(
        "UPDATE rules SET expires_at={NOW}; UPDATE rule_firings SET closed_at={NOW};"
    ))
    .unwrap();
    sweep(&c, NOW).unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM rule_firings"), 500);
    assert_eq!(count(&c, "SELECT count(*) FROM rules"), 1);
    sweep(&c, NOW).unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM rule_firings"), 0);
    assert_eq!(count(&c, "SELECT count(*) FROM rules"), 0);
}

#[test]
fn the_sweep_deletes_old_closed_firings_and_expired_drafts() {
    let c = memory();
    let id = add(&c, "shop", &live(&[1]), "cli", NOW).unwrap().unwrap();
    let draft = add(
        &c,
        "shop",
        &rule("issue.new", &[1], State::Draft),
        "cli",
        NOW,
    )
    .unwrap()
    .unwrap();
    let kept = add(
        &c,
        "shop",
        &rule("issue.new", &[], State::Draft),
        "cli",
        NOW,
    )
    .unwrap()
    .unwrap();
    let old = NOW - FIRING_DAYS * DAY;
    c.execute_batch(&format!(
        "UPDATE rules SET expires_at={NOW} WHERE id={draft};
         UPDATE rules SET expires_at={NOW} + 1 WHERE id={kept};
         INSERT INTO rule_firings(rule_id, opened_at, closed_at, value, outcome) VALUES
           ({id}, 1, {old} - 1, 1, 'sent'),
           ({id}, 1, {old}, 1, 'sent'),
           ({id}, 1, NULL, 1, 'sent'),
           ({draft}, 1, NULL, 1, 'draft');"
    ))
    .unwrap();
    sweep(&c, NOW).unwrap();
    // The firing closed 30 days ago to the millisecond stays, the open one
    // too, and the expired draft goes with its firing and target.
    assert_eq!(count(&c, "SELECT count(*) FROM rule_firings"), 2);
    assert_eq!(
        count(&c, "SELECT count(*) FROM rule_firings WHERE rule_id<>1"),
        0
    );
    let ids: Vec<i64> = c
        .prepare("SELECT id FROM rules ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(ids, [id, kept]);
    assert_eq!(count(&c, "SELECT count(*) FROM rule_targets"), 1);
}

#[test]
fn an_issue_retention_deletes_takes_its_firings_and_links_and_a_kept_one_keeps_them() {
    let c = memory();
    let id = add(&c, "shop", &live(&[1]), "cli", NOW).unwrap().unwrap();
    c.execute_batch(&format!(
        "INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,level,status,first_seen,last_seen,event_count,discarded_at)
           VALUES (2, 1, 1, 'g', 'kept', 'error', 'unresolved', 1, 1, 1, 1);
         INSERT INTO rule_firings(rule_id, issue_id, opened_at, closed_at, value, outcome) VALUES
           ({id}, 1, 1, 1, 1, 'sent'), ({id}, 2, 1, 1, 1, 'sent');"
    ))
    .unwrap();
    // Another table's row keeps issue 3 as a foreign key.
    c.execute_batch(&format!(
        "INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,level,status,first_seen,last_seen,event_count)
           VALUES (3, 1, 1, 'h', 'pinned', 'error', 'unresolved', 1, 1, 1);
         CREATE TABLE pins(issue_id INTEGER NOT NULL REFERENCES issues(id)); INSERT INTO pins VALUES (3);
         INSERT INTO rule_firings(rule_id, issue_id, opened_at, closed_at, value, outcome) VALUES ({id}, 3, 1, 1, 1, 'sent');"
    ))
    .unwrap();
    c.execute_batch(
        "INSERT INTO issue_links(issue_id,channel_id,kind,state,url,external_id,created_at,created_by) VALUES
           (1, 1, 'github', 'open', NULL, '#1', 1, 'rule 1'), (2, 1, 'github', 'open', NULL, '#2', 1, 'rule 1'),
           (3, 1, 'github', 'opening', NULL, NULL, 1, 'rule 1');
         INSERT INTO issue_link_rounds(issue_id,channel_id,round) VALUES (1, 1, 1), (3, 1, 2);",
    )
    .unwrap();
    for issue in [1, 2, 3] {
        crate::retention::errors::forget(&c, issue, NOW).unwrap();
    }
    assert_eq!(count(&c, "SELECT count(*) FROM issues"), 2);
    let kept = "SELECT count(*) FROM rule_firings WHERE issue_id IN (2, 3)";
    assert_eq!(count(&c, "SELECT count(*) FROM rule_firings"), 2);
    assert_eq!(count(&c, kept), 2);
    let links = "SELECT count(*) FROM issue_links WHERE issue_id IN (2, 3)";
    assert_eq!(count(&c, "SELECT count(*) FROM issue_links"), 2);
    assert_eq!(count(&c, links), 2);
    assert_eq!(count(&c, "SELECT sum(issue_id) FROM issue_link_rounds"), 3);
}

#[test]
fn a_rule_of_a_project_being_removed_is_not_shown() {
    let c = memory();
    let id = add(&c, "shop", &live(&[1]), "cli", NOW).unwrap().unwrap();
    c.execute(
        "INSERT INTO removed_projects(id, slug, removed_at) VALUES (1, 'shop', 1)",
        [],
    )
    .unwrap();
    assert_eq!(get(&c, id, NOW).unwrap(), None);
    assert_eq!(load(&c, None, NOW).unwrap(), vec![]);
    assert_eq!(removing(&c, id, NOW).unwrap(), Err(format!("no rule {id}")));
}

#[test]
fn a_channel_hears_of_issues_by_its_setting() {
    let c = memory();
    let setting = |id: i64| -> String {
        c.query_row("SELECT issues FROM channels WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
    };
    assert_eq!(setting(1), "all");
    assert!(set_issues(&c, 1, true).unwrap());
    assert_eq!(setting(1), "rules");
    assert!(set_issues(&c, 1, false).unwrap());
    assert_eq!(setting(1), "all");
    assert!(!set_issues(&c, 9, true).unwrap());
    assert!(
        c.execute("UPDATE channels SET issues='none' WHERE id=1", [])
            .is_err()
    );
}

#[test]
fn the_migration_runs_on_a_database_of_schema_42() {
    let mut c = memory();
    c.execute_batch(&format!(
        "DELETE FROM rule_targets; DELETE FROM rules; {} {} {} {} {UNDO} PRAGMA user_version=42;",
        crate::accounts::sso::ROLES_UNDO,
        crate::accounts::sso::SIDS_UNDO,
        crate::alert::tracker::ROUNDS_UNDO,
        crate::alert::tracker::UNDO
    ))
    .unwrap();
    c.execute_batch(
        "INSERT INTO notifications(channel_id, type, payload, created_at, next_at) VALUES (1, 'issue', '{}', 1, 1);",
    )
    .unwrap();
    db::init(&mut c).unwrap();
    assert_eq!(count(&c, "PRAGMA user_version"), 47);
    // Every channel hears of issues as before, and no notice is of a firing.
    assert_eq!(
        count(&c, "SELECT count(*) FROM channels WHERE issues='all'"),
        4
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM notifications WHERE firing_id IS NULL"
        ),
        1
    );
    // The first rule after it is rule 1, as after a fresh start.
    assert_eq!(add(&c, "shop", &live(&[1]), "cli", NOW).unwrap(), Ok(1));
    // And it runs again after its undo.
    c.execute_batch(&format!(
        "DELETE FROM rule_targets; DELETE FROM rules; {} {} {} {} {UNDO} PRAGMA user_version=42;",
        crate::accounts::sso::ROLES_UNDO,
        crate::accounts::sso::SIDS_UNDO,
        crate::alert::tracker::ROUNDS_UNDO,
        crate::alert::tracker::UNDO
    ))
    .unwrap();
    db::init(&mut c).unwrap();
    assert_eq!(add(&c, "shop", &live(&[1]), "cli", NOW).unwrap(), Ok(1));
}

#[test]
fn the_rules_read_in_id_order_without_a_sort_so_their_limit_stops_it() {
    let c = memory();
    for sql in [format!("{SHOWN} {SOME}"), COUNTED.to_owned()] {
        let plan = super::super::fixture::plan(&c, &sql);
        assert!(
            !plan.iter().any(|l| l.contains("TEMP B-TREE")),
            "{sql}: {plan:?}"
        );
        if sql == COUNTED {
            assert!(plan.iter().any(|l| l.contains("rules_project")), "{plan:?}");
        }
    }
    for n in 0..3 {
        let state = if n == 1 { State::Draft } else { State::Live };
        add(&c, "shop", &rule("issue.new", &[1], state), "cli", NOW)
            .unwrap()
            .unwrap();
    }
    let ids = |found: Vec<Stored>| found.iter().map(|s| s.id).collect::<Vec<_>>();
    assert_eq!(ids(some(&c, (None, None), NOW, 2).unwrap()), [1, 2]);
    assert_eq!(
        ids(some(&c, (Some(1), Some(State::Live)), NOW, 5).unwrap()),
        [1, 3]
    );
    assert_eq!(ids(some(&c, (Some(2), None), NOW, 5).unwrap()), [0_i64; 0]);
}

#[test]
fn a_draft_whose_removal_stopped_half_way_is_not_resumed_or_made_live() {
    let c = memory();
    let id = add(
        &c,
        "shop",
        &rule("issue.new", &[1], State::Live),
        "cli",
        NOW,
    )
    .unwrap()
    .unwrap();
    c.execute(
        "UPDATE rules SET state='paused', expires_at=?2 WHERE id=?1",
        [id, NOW + DAY],
    )
    .unwrap();
    let why = format!(
        "rule {id} is a draft whose removal stopped half way: davy rule remove {id} goes on"
    );
    assert_eq!(resume(&c, id, NOW).unwrap(), Err(why.clone()));
    assert_eq!(make_live(&c, id, None, NOW).unwrap(), Err(why.clone()));
    let to = Targets::parse(vec![1]).unwrap();
    assert_eq!(make_live(&c, id, Some(&to), NOW).unwrap(), Err(why));
    let stored = get(&c, id, NOW).unwrap().unwrap();
    assert_eq!(
        (stored.rule.state, stored.expires_at),
        (State::Paused, Some(NOW + DAY))
    );
}
