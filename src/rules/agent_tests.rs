use super::*;
use crate::rules::{
    Condition, Name, Params, Severity, Targets,
    fixture::{self, HOUR, number, plan},
};

const AT: i64 = HOUR;

fn agent(id: i64) -> Actor {
    Actor::Token {
        id,
        name: format!("agent-{id}"),
    }
}

fn rule(name: &str, targets: &[i64], state: State) -> Rule {
    Rule::new(
        Name::parse(name).unwrap(),
        Condition::parse("issue.new", Params::default()).unwrap(),
        Targets::parse(targets.to_vec()).unwrap(),
        Severity::Error,
        None,
        state,
    )
    .unwrap()
}

/// Applies `change` by `by` at `at`, and gives what it gave.
fn run(c: &Connection, by: &Actor, at: i64, change: Change) -> Applied {
    let job = Job {
        by: by.clone(),
        at,
        change,
        reply: Arc::new(OnceLock::new()),
    };
    let done = apply(c, &job).unwrap();
    let gave = job.reply.get().unwrap().clone();
    assert_eq!(done, gave.as_ref().map(drop).map_err(Clone::clone));
    gave
}

fn drafted(c: &Connection, by: &Actor, name: &str) -> Applied {
    let change = Change::Draft {
        project: "shop".to_owned(),
        rule: rule(name, &[], State::Draft),
    };
    run(c, by, AT, change)
}

fn rules(c: &Connection) -> i64 {
    number(c, "SELECT count(*) FROM rules")
}

#[test]
fn a_draft_keeps_its_token_its_maker_and_an_expiry_of_14_days() {
    let c = fixture::memory();
    let done = drafted(&c, &agent(7), "checkout errors").unwrap();
    let expires = AT + 14 * DAY_MS;
    assert_eq!(
        done,
        Done {
            id: 1,
            slug: "shop".into(),
            name: "checkout errors".into(),
            in_words: "a new issue opens".into(),
            expires_at: Some(expires),
            gone: false,
        }
    );
    let row: (Option<i64>, Option<i64>, String, String) = c
        .query_row(
            "SELECT token_id, expires_at, created_by, state FROM rules WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        row,
        (Some(7), Some(expires), "agent-7".into(), "draft".into())
    );
    let admin = drafted(&c, &Actor::Admin, "by admin").unwrap();
    let row: (Option<i64>, String) = c
        .query_row(
            "SELECT token_id, created_by FROM rules WHERE id=?1",
            [admin.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (None, "admin token".into()));
}

#[test]
fn a_draft_with_a_channel_or_not_a_draft_is_refused_and_writes_nothing() {
    let c = fixture::memory();
    for r in [
        rule("told", &[1], State::Draft),
        rule("live", &[1], State::Live),
        rule("paused", &[], State::Paused),
    ] {
        let change = Change::Draft {
            project: "shop".into(),
            rule: r,
        };
        let why = run(&c, &agent(1), AT, change).unwrap_err();
        assert!(why.contains("without channels"), "{why}");
    }
    assert_eq!(rules(&c), 0);
}

#[test]
fn an_unknown_project_is_refused() {
    let c = fixture::memory();
    let change = Change::Draft {
        project: "nope".into(),
        rule: rule("x", &[], State::Draft),
    };
    assert!(run(&c, &agent(1), AT, change).is_err());
    assert_eq!(rules(&c), 0);
}

#[test]
fn a_project_holds_ten_drafts_of_every_agent_together_and_an_expired_one_frees_room() {
    let c = fixture::memory();
    for n in 0..10 {
        drafted(&c, &agent(n % 3), &format!("d{n}")).unwrap();
    }
    // A person's draft has no expiry and is not counted.
    fixture::rule(&c, "issue.new", Params::default(), &[], State::Draft);
    let why = drafted(&c, &Actor::Admin, "eleventh").unwrap_err();
    assert!(why.contains("holds 10 drafts"), "{why}");
    assert_eq!(rules(&c), 11);
    // Another project has room of its own.
    let blog = Change::Draft {
        project: "blog".into(),
        rule: rule("blog", &[], State::Draft),
    };
    run(&c, &agent(1), AT, blog).unwrap();
    // One expires, and the next draft fits.
    c.execute("UPDATE rules SET expires_at=?1 WHERE id=1", [AT])
        .unwrap();
    drafted(&c, &agent(1), "eleventh").unwrap();
}

#[test]
fn a_token_removes_its_own_draft_and_only_that() {
    let c = fixture::memory();
    let mine = drafted(&c, &agent(1), "mine").unwrap().id;
    let other = drafted(&c, &agent(2), "theirs").unwrap().id;
    let admins = drafted(&c, &Actor::Admin, "admin's").unwrap().id;
    let persons = fixture::rule(&c, "issue.new", Params::default(), &[], State::Draft);
    let live = fixture::rule(&c, "issue.new", Params::default(), &[1], State::Live);
    // A live rule is never an agent's draft, whatever its row holds.
    c.execute(
        "UPDATE rules SET token_id=1, expires_at=?2 WHERE id=?1",
        [live, AT + DAY_MS],
    )
    .unwrap();
    for id in [other, admins, persons, live] {
        let why = run(&c, &agent(1), AT, Change::Remove { id }).unwrap_err();
        assert!(why.contains("davy rule remove"), "{why}");
    }
    for id in [mine, other, persons, live] {
        assert!(run(&c, &Actor::Admin, AT, Change::Remove { id }).is_err());
    }
    assert_eq!(rules(&c), 5);
    let done = run(&c, &agent(1), AT, Change::Remove { id: mine }).unwrap();
    assert!(done.gone);
    assert_eq!(done.name, "mine");
    assert!(
        run(&c, &Actor::Admin, AT, Change::Remove { id: admins })
            .unwrap()
            .gone
    );
    assert_eq!(rules(&c), 3);
    let why = run(&c, &agent(1), AT, Change::Remove { id: mine }).unwrap_err();
    assert_eq!(why, format!("no rule {mine}"));
}

#[test]
fn an_expired_draft_is_not_removed_again() {
    let c = fixture::memory();
    let id = drafted(&c, &agent(1), "old").unwrap().id;
    let later = AT + 14 * DAY_MS;
    let why = run(&c, &agent(1), later, Change::Remove { id }).unwrap_err();
    assert_eq!(why, format!("no rule {id}"));
}

#[test]
fn a_draft_with_many_firings_goes_in_batches() {
    let c = fixture::memory();
    let id = drafted(&c, &agent(1), "busy").unwrap().id;
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1500)
         INSERT INTO rule_firings(rule_id, opened_at, closed_at, value, outcome)
         SELECT ?1, i, i, 1, 'draft' FROM n",
        [id],
    )
    .unwrap();
    let first = run(&c, &agent(1), AT, Change::Remove { id }).unwrap();
    assert!(!first.gone);
    assert_eq!(
        number(&c, "SELECT count(*) FROM rules WHERE state='paused'"),
        1
    );
    // Expired at once: not shown, and no longer holding the draft room.
    assert_eq!(
        number(&c, &format!("SELECT expires_at FROM rules WHERE id={id}")),
        AT
    );
    assert!(store::get(&c, id, AT).unwrap().is_none());
    let job = Job {
        by: agent(1),
        at: AT,
        change: Change::Remove { id },
        reply: Arc::new(OnceLock::new()),
    };
    drop(job.reply.set(Ok(first.clone())));
    let mut row = ledger::Entry::of(
        ledger::Who::Token("agent-1".into()),
        "rule_remove",
        ledger::describe::What::default(),
    );
    noted(&job, &mut row);
    assert_eq!(
        row.summary,
        "took back draft \"busy\"; its firings go in batches"
    );
    // Only the token that drafted it goes on.
    assert!(run(&c, &agent(2), AT, Change::Forget { id }).is_err());
    assert!(run(&c, &agent(1), AT, Change::Forget { id }).unwrap().gone);
    assert_eq!(rules(&c), 0);
    assert_eq!(number(&c, "SELECT count(*) FROM rule_firings"), 0);
    // Gone already is done.
    assert!(run(&c, &agent(1), AT, Change::Forget { id }).unwrap().gone);
}

#[test]
fn a_rule_made_live_while_it_was_removed_is_kept() {
    let c = fixture::memory();
    let id = drafted(&c, &agent(1), "kept").unwrap().id;
    c.execute("UPDATE rules SET expires_at=NULL WHERE id=?1", [id])
        .unwrap();
    assert!(run(&c, &agent(1), AT, Change::Forget { id }).is_err());
    assert_eq!(rules(&c), 1);
}

#[test]
fn the_ledger_row_names_the_rule_once_it_landed() {
    let c = fixture::memory();
    let what = ledger::describe::What {
        summary: "drafted \"x\"".into(),
        ..ledger::describe::What::default()
    };
    let base = ledger::Entry::of(ledger::Who::Token("agent-1".into()), "rule_draft", what);
    let job = Job {
        by: agent(1),
        at: AT,
        change: Change::Draft {
            project: "shop".into(),
            rule: rule(&format!("say \"hi\" {}", "x".repeat(60)), &[], State::Draft),
        },
        reply: Arc::new(OnceLock::new()),
    };
    let mut row = base.clone();
    noted(&job, &mut row);
    assert_eq!(row, base, "nothing applied yet");
    apply(&c, &job).unwrap().unwrap();
    noted(&job, &mut row);
    assert_eq!(row.project.as_deref(), Some("shop"));
    assert_eq!(row.target.as_deref(), Some("alert rule 1"));
    assert!(
        row.summary.starts_with("drafted \"say \\\"hi\\\" xxx"),
        "{}",
        row.summary
    );
    assert!(
        row.summary.ends_with("…\": a new issue opens"),
        "{}",
        row.summary
    );
    let job = Job {
        by: agent(1),
        at: AT,
        change: Change::Remove { id: 1 },
        reply: Arc::new(OnceLock::new()),
    };
    apply(&c, &job).unwrap().unwrap();
    noted(&job, &mut row);
    assert!(
        row.summary.starts_with("removed draft \"say"),
        "{}",
        row.summary
    );
}

#[test]
fn the_draft_count_and_the_owner_read_an_index() {
    let c = fixture::memory();
    for sql in [DRAFTS, OWNED, store::COUNTED] {
        let plan = plan(&c, sql);
        assert!(
            !plan.iter().any(|l| l.starts_with("SCAN")),
            "{sql}: {plan:?}"
        );
        assert!(plan.iter().any(|l| l.contains("USING")), "{sql}: {plan:?}");
    }
}

#[test]
fn the_drafts_of_a_token_are_found_by_its_name() {
    let c = fixture::memory();
    for sql in [COUNT_OF, EXPIRE_OF] {
        let plan = plan(&c, sql);
        assert!(
            plan.iter()
                .any(|l| l.contains("agent_tokens USING COVERING INDEX")),
            "{sql}: {plan:?}"
        );
    }
}

#[test]
fn a_revoked_token_takes_its_drafts_and_frees_their_room() {
    let c = fixture::memory();
    c.execute_batch(
        "INSERT INTO agent_tokens(id, name, hash, level, created_at) VALUES
           (1, 'agent-1', x'01', 'triage', 1), (2, 'agent-2', x'02', 'triage', 1);",
    )
    .unwrap();
    for n in 0..10 {
        drafted(&c, &agent(1 + n % 2), &format!("d{n}")).unwrap();
    }
    assert_eq!(drafts_of(&c, "agent-1", AT).unwrap(), 5);
    revoked(&c, "agent-1", AT).unwrap();
    assert_eq!(drafts_of(&c, "agent-1", AT).unwrap(), 0);
    assert_eq!(drafts_of(&c, "agent-2", AT).unwrap(), 5);
    assert_eq!(store::load(&c, None, AT).unwrap().len(), 5);
    drafted(&c, &agent(2), "fits again").unwrap();
    store::sweep(&c, AT).unwrap();
    assert_eq!(rules(&c), 6);
}

#[test]
fn drafts_made_over_mcp_take_no_room_of_a_person() {
    let c = fixture::memory();
    for n in 0..10 {
        drafted(&c, &agent(1), &format!("d{n}")).unwrap();
    }
    for n in 0..50 {
        let added = store::add(
            &c,
            "shop",
            &rule(&format!("p{n}"), &[], State::Draft),
            "ann",
            AT,
        );
        assert!(added.unwrap().is_ok(), "rule {n}");
    }
    let full = store::add(&c, "shop", &rule("p50", &[], State::Draft), "ann", AT).unwrap();
    assert!(full.is_err());
    // Made live, a draft counts, so it needs room a person does not hold.
    let why = store::live_targets(&c, 1, None, AT).unwrap().unwrap_err();
    assert!(why.contains("50"), "{why}");
}

#[test]
fn a_project_full_of_a_persons_rules_takes_an_agents_draft() {
    let c = fixture::memory();
    for n in 0..50 {
        let p = rule(&format!("p{n}"), &[], State::Draft);
        assert!(store::add(&c, "shop", &p, "ann", AT).unwrap().is_ok());
    }
    assert_eq!(drafted(&c, &agent(1), "d").unwrap().id, 51);
    assert_eq!(rules(&c), 51);
}
