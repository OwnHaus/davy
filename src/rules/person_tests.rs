use super::*;
use crate::rules::{
    Params, State,
    fixture::{self, HOUR, number},
};

const AT: i64 = HOUR;

/// Applies `change` by a person at `at`, and gives the summary its ledger
/// row ends with and the row's project, issue and target.
fn run(c: &Connection, change: Change) -> (String, Option<String>, Option<i64>, String) {
    let job = Job {
        by: "ops@example.com".to_owned(),
        change,
        reply: Arc::new(OnceLock::new()),
    };
    let what = ledger::describe::What {
        summary: "before".to_owned(),
        ..ledger::describe::What::default()
    };
    let mut row = ledger::Entry::of(
        ledger::Who::Person("ops@example.com".into()),
        job.change.action(),
        what,
    );
    let outcome = apply(c, &job, AT).unwrap();
    assert_eq!(job.reply.get().unwrap().outcome, outcome);
    noted(&job, &mut row);
    (
        row.summary,
        row.project,
        row.issue,
        row.target.unwrap_or_default(),
    )
}

fn targets(ids: &[i64]) -> Targets {
    Targets::parse(ids.to_vec()).unwrap()
}

#[test]
fn a_rule_change_says_what_the_clis_says() {
    let c = fixture::memory();
    let id = fixture::rule(&c, "issue.new", Params::default(), &[], State::Draft);
    let live = |to| {
        run(
            &c,
            Change::Live {
                id,
                to: targets(to),
            },
        )
    };
    let shop = Some("shop".to_owned());
    let target = format!("alert rule {id}");
    assert_eq!(
        live(&[1, 3]),
        (
            "made \"checkout errors\" live: a new issue opens, telling channel 1, 3".to_owned(),
            shop.clone(),
            None,
            target.clone()
        )
    );
    assert_eq!(
        live(&[1]).0,
        format!("made \"checkout errors\" live; rule {id} is live already")
    );
    assert_eq!(
        run(&c, Change::Pause { id }).0,
        "paused \"checkout errors\""
    );
    assert_eq!(
        run(&c, Change::Pause { id }).0,
        format!("paused \"checkout errors\"; rule {id} is paused already")
    );
    assert_eq!(
        run(&c, Change::Resume { id }),
        ("resumed \"checkout errors\"".to_owned(), shop, None, target)
    );
    assert_eq!(
        number(
            &c,
            &format!("SELECT count(*) FROM rule_targets WHERE rule_id={id}")
        ),
        2
    );
    assert_eq!(
        run(&c, Change::Resume { id: 9 }),
        (
            "resumed rule 9; no rule 9".to_owned(),
            None,
            None,
            "alert rule 9".to_owned()
        )
    );
    assert_eq!(
        run(
            &c,
            Change::Live {
                id: 9,
                to: targets(&[1])
            }
        )
        .0,
        "made rule 9 live; no rule 9"
    );
}

#[test]
fn a_ticket_change_names_the_tracker_the_issue_and_the_channel() {
    let c = fixture::memory();
    fixture::issue(&c, 3, "error", AT);
    c.execute(
        "INSERT INTO channels(id,project_id,kind,url,secret,created_at,confirmed_at)
         VALUES (4,1,'github','https://github.com/acme/shop','t',1,1)",
        [],
    )
    .unwrap();
    let open = |channel| {
        run(
            &c,
            Change::Open {
                issue: 3,
                channel,
                base: "https://davy.example".to_owned(),
            },
        )
    };
    let shop = Some("shop".to_owned());
    assert_eq!(
        open(4),
        (
            "opened a ticket in GitHub".to_owned(),
            shop.clone(),
            Some(3),
            "channel 4".to_owned()
        )
    );
    assert_eq!(
        open(2).0,
        "opened a ticket in a tracker; channel 2 is slack, which opens no tickets: only GitHub and Linear do"
    );
    let unlink = || {
        run(
            &c,
            Change::Unlink {
                issue: 3,
                channel: 4,
            },
        )
    };
    assert_eq!(
        unlink().0,
        "forgot the ticket in a tracker; the ticket of issue 3 in channel 4 is still opening: forget it once it is open"
    );
    c.execute("UPDATE issue_links SET state='open'", [])
        .unwrap();
    assert_eq!(
        unlink(),
        (
            "forgot the ticket in GitHub".to_owned(),
            shop,
            Some(3),
            "channel 4".to_owned()
        )
    );
    let none = run(
        &c,
        Change::Unlink {
            issue: 9,
            channel: 4,
        },
    );
    assert_eq!(
        (none.0.as_str(), none.1),
        ("forgot the ticket in a tracker; no issue 9", None)
    );
}
