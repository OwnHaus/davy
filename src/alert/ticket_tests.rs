//! A ticket a person opens by hand and a link a person forgets: every
//! refusal before the first write, the queued row, the tracker channels
//! an issue's page offers, and the plans of their SQL.

use super::{
    Kind,
    store::MAX_UNSENT,
    tests::{channel, memory},
    ticket::{self, About, TRACKERS, Tracker},
    tracker,
    tracker_tests::{AT, links_of, payload},
};
use crate::rules::fixture;
use rusqlite::Connection;

const BASE: &str = "https://davy.example";

/// Shop's issue 3 and blog's issue 4, a GitHub channel of shop, a Linear
/// channel of every project, a Slack channel of shop and a GitHub channel
/// of blog, by id in that order.
fn store() -> (Connection, [i64; 4]) {
    let c = memory();
    crate::store::create_project(&c, "blog").unwrap();
    fixture::issue(&c, 3, "error", AT);
    fixture::issue(&c, 4, "error", AT);
    c.execute("UPDATE issues SET project_id=2 WHERE id=4", [])
        .unwrap();
    let ids = [
        channel(&c, Some(1), Kind::GitHub),
        channel(&c, None, Kind::Linear),
        channel(&c, Some(1), Kind::Slack),
        channel(&c, Some(2), Kind::GitHub),
    ];
    (c, ids)
}

fn open(c: &Connection, issue: i64, ch: i64) -> Result<About, String> {
    ticket::open(c, (issue, ch), "ops@example.com", BASE, AT).unwrap()
}

fn rows(c: &Connection) -> (i64, i64) {
    let count = |t: &str| {
        c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
            .unwrap()
    };
    (count("issue_links"), count("notifications"))
}

#[test]
fn a_person_opens_a_ticket_as_a_firing_would_without_naming_the_person() {
    let (c, [gh, lin, ..]) = store();
    assert_eq!(
        open(&c, 3, gh),
        Ok(About {
            slug: "shop".to_owned(),
            kind: Kind::GitHub
        })
    );
    assert_eq!(open(&c, 3, lin).unwrap().kind, Kind::Linear);
    let links = links_of(&c);
    assert_eq!(links.len(), 2);
    assert_eq!(
        (links[0].1, links[0].3.as_str(), links[0].6.as_str()),
        (gh, "opening", "ops@example.com")
    );
    let github = payload(&c, 1);
    assert_eq!(github["do"], "open");
    assert_eq!(github["issue"], 3);
    assert_eq!(github["title"], "TypeError: x is undefined");
    let marker = format!("davy:{}", tracker::ticket_id(3, gh, 0, 0));
    assert_eq!(github["marker"], marker.as_str());
    let body = github["body"].as_str().unwrap();
    assert!(
        body.starts_with(
            "Davy opened this issue: a person asked for it on the page of issue 3 of shop.\n\n\
             https://davy.example/ui/issues/3\n\n```\ntitle: TypeError: x is undefined\nissue_id: 3\nlevel: error\n```\n"
        ),
        "{body}"
    );
    assert!(body.ends_with(&format!("<!-- {marker} -->\n")), "{body}");
    assert!(!body.contains("ops@example.com"), "{body}");
    let linear = payload(&c, 2);
    assert_eq!(linear["id"], tracker::ticket_id(3, lin, 0, 0).as_str());
    assert!(linear.get("marker").is_none(), "{linear}");
    let (project, kind): (i64, String) = c
        .query_row(
            "SELECT project_id,type FROM notifications WHERE id=2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((project, kind.as_str()), (1, "tracker.open"));
}

#[test]
fn every_refusal_comes_before_the_first_write() {
    let (c, [gh, lin, slack, blog]) = store();
    let refused = |issue, ch| open(&c, issue, ch).unwrap_err();
    assert_eq!(refused(9, gh), "no issue 9");
    assert_eq!(refused(3, 99), "no channel 99");
    assert_eq!(
        refused(3, slack),
        format!("channel {slack} is slack, which opens no tickets: only GitHub and Linear do")
    );
    assert_eq!(
        refused(3, blog),
        format!("channel {blog} belongs to another project than shop")
    );
    c.execute("UPDATE channels SET confirmed_at=NULL WHERE id=?1", [lin])
        .unwrap();
    assert_eq!(
        refused(3, lin),
        format!("channel {lin} waits for its recipient to confirm it")
    );
    assert_eq!(rows(&c), (0, 0));
    open(&c, 3, gh).unwrap();
    assert_eq!(
        refused(3, gh),
        format!("the ticket of issue 3 in channel {gh} is opening already")
    );
    c.execute("UPDATE issue_links SET state='open'", [])
        .unwrap();
    assert_eq!(
        refused(3, gh),
        format!("issue 3 has a ticket in channel {gh} already")
    );
    assert_eq!(rows(&c), (1, 1));
}

#[test]
fn a_removed_project_has_no_issues_to_open_or_forget_a_ticket_of() {
    let (c, [gh, ..]) = store();
    open(&c, 3, gh).unwrap();
    c.execute("UPDATE issue_links SET state='open'", [])
        .unwrap();
    c.execute(
        "INSERT INTO removed_projects(id,slug,removed_at) VALUES (1,'shop',1)",
        [],
    )
    .unwrap();
    assert_eq!(open(&c, 3, gh), Err("no issue 3".to_owned()));
    assert_eq!(
        ticket::unlink(&c, (3, gh)).unwrap(),
        Err("no issue 3".to_owned())
    );
    assert_eq!(rows(&c), (1, 1));
}

#[test]
fn a_full_outbox_refuses_a_ticket() {
    let (c, [gh, lin, ..]) = store();
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?2)
         INSERT INTO notifications(channel_id,type,payload,created_at,next_at)
         SELECT ?1,'rule.fired','{}',1,1 FROM n",
        [gh, MAX_UNSENT],
    )
    .unwrap();
    assert_eq!(
        open(&c, 3, gh),
        Err(format!(
            "channel {gh} has {MAX_UNSENT} notices waiting: try again once they are sent"
        ))
    );
    assert!(
        open(&c, 3, lin).is_ok(),
        "another channel's outbox is its own"
    );
}

#[test]
fn a_person_forgets_an_open_ticket_but_not_one_still_opening() {
    let (c, [gh, lin, ..]) = store();
    open(&c, 3, gh).unwrap();
    assert_eq!(
        ticket::unlink(&c, (3, gh)).unwrap(),
        Err(format!(
            "the ticket of issue 3 in channel {gh} is still opening: forget it once it is open"
        ))
    );
    assert_eq!(
        ticket::unlink(&c, (3, lin)).unwrap(),
        Err(format!("issue 3 has no ticket in channel {lin}"))
    );
    c.execute(
        "UPDATE issue_links SET state='open',url='https://github.com/acme/shop/issues/7',external_id='#7'",
        [],
    )
    .unwrap();
    assert_eq!(
        ticket::unlink(&c, (3, gh)).unwrap().unwrap().kind,
        Kind::GitHub
    );
    assert_eq!(rows(&c).0, 0);
    assert!(open(&c, 3, gh).is_ok(), "forgotten, it may be opened again");
}

#[test]
fn an_issue_page_offers_the_confirmed_trackers_of_its_project_it_has_no_ticket_in() {
    let (c, [gh, lin, _, blog]) = store();
    let offered = |issue| ticket::trackers(&c, issue).unwrap();
    assert_eq!(
        offered(3),
        [
            Tracker {
                channel: gh,
                kind: "github",
                to: "acme/shop".to_owned(),
                failed_at: None,
                failed: None,
            },
            Tracker {
                channel: lin,
                kind: "linear",
                to: "9cfb482a".to_owned(),
                failed_at: None,
                failed: None,
            }
        ]
    );
    assert_eq!(
        offered(4).iter().map(|t| t.channel).collect::<Vec<_>>(),
        [lin, blog]
    );
    open(&c, 3, gh).unwrap();
    assert_eq!(
        offered(3).iter().map(|t| t.channel).collect::<Vec<_>>(),
        [lin]
    );
    let shown = serde_json::to_string(&(offered(3), ticket::links(&c, 3).unwrap())).unwrap();
    for secret in ["github_pat_", "lin_api_", "api.github.com", "https://"] {
        assert!(!shown.contains(secret), "{shown}");
    }
    assert_eq!(
        serde_json::to_value(ticket::links(&c, 3).unwrap()).unwrap(),
        serde_json::json!([{
            "channel": gh, "tracker": "github", "state": "opening",
            "opened_at": "2030-03-17T17:46:40Z", "by": "ops@example.com"
        }])
    );
}

#[test]
fn the_ticket_statements_read_by_key_and_scan_only_the_channels() {
    let c = memory();
    let plan = |sql| fixture::plan(&c, sql);
    assert_eq!(
        plan(TRACKERS),
        [
            "MULTI-INDEX OR",
            "INDEX 1",
            "SEARCH ch USING INDEX channels_project (project_id=?)",
            "INDEX 2",
            "SCALAR SUBQUERY 1",
            "SEARCH issues USING INTEGER PRIMARY KEY (rowid=?)",
            "SEARCH ch USING INDEX channels_project (project_id=?)",
            "SCALAR SUBQUERY 1",
            "SEARCH issues USING INTEGER PRIMARY KEY (rowid=?)",
            "CORRELATED SCALAR SUBQUERY 2",
            "SEARCH l USING PRIMARY KEY (issue_id=? AND channel_id=?)",
            "SEARCH r USING PRIMARY KEY (issue_id=? AND channel_id=?) LEFT-JOIN",
            "USE TEMP B-TREE FOR ORDER BY"
        ],
        "the channels of every project and of the issue's, at most 100"
    );
    assert_eq!(
        plan(
            "SELECT i.project_id,p.slug,i.title,i.level,i.culprit FROM issues i
             JOIN projects p ON p.id=i.project_id WHERE i.id=?1"
        ),
        [
            "SEARCH i USING INTEGER PRIMARY KEY (rowid=?)",
            "SEARCH p USING INTEGER PRIMARY KEY (rowid=?)"
        ]
    );
    assert_eq!(
        plan(
            "SELECT channel_id,kind,state,url,external_id,created_at,created_by FROM issue_links
             WHERE issue_id=?1 ORDER BY created_at,channel_id"
        ),
        [
            "SEARCH issue_links USING PRIMARY KEY (issue_id=?)",
            "USE TEMP B-TREE FOR ORDER BY"
        ]
    );
    assert_eq!(
        plan("SELECT kind,state FROM issue_links WHERE issue_id=?1 AND channel_id=?2"),
        ["SEARCH issue_links USING PRIMARY KEY (issue_id=? AND channel_id=?)"]
    );
}

/// Makes every link open, as a sent row does.
fn opened(c: &Connection) {
    c.execute(
        "UPDATE issue_links SET state='open',url=NULL,external_id='#7'",
        [],
    )
    .unwrap();
}

#[test]
fn a_ticket_opened_after_one_was_forgotten_is_a_new_one_in_both_trackers() {
    let (c, [gh, lin, ..]) = store();
    open(&c, 3, gh).unwrap();
    open(&c, 3, lin).unwrap();
    opened(&c);
    ticket::unlink(&c, (3, gh)).unwrap().unwrap();
    ticket::unlink(&c, (3, lin)).unwrap().unwrap();
    open(&c, 3, gh).unwrap();
    open(&c, 3, lin).unwrap();
    let marker = |row| payload(&c, row)["marker"].as_str().unwrap().to_owned();
    let id = |row| payload(&c, row)["id"].as_str().unwrap().to_owned();
    assert_eq!(
        marker(1),
        format!("davy:{}", tracker::ticket_id(3, gh, 0, 0))
    );
    assert_eq!(
        marker(3),
        format!("davy:{}", tracker::ticket_id(3, gh, 0, 1))
    );
    assert_ne!(marker(1), marker(3));
    let body = payload(&c, 3)["body"].as_str().unwrap().to_owned();
    assert!(
        body.ends_with(&format!("<!-- {} -->\n", marker(3))),
        "{body}"
    );
    assert_eq!(id(2), tracker::ticket_id(3, lin, 0, 0));
    assert_eq!(id(4), tracker::ticket_id(3, lin, 0, 1));
    assert_ne!(id(2), id(4));
    // A row of the new round that fails for good, then one a firing
    // queues, name the same ticket: the round stays.
    for row in [3, 4] {
        super::store::delivered(
            &c,
            &[row],
            AT,
            &Err(super::Failed::for_good("Linear answered 400")),
        )
        .unwrap();
    }
    let notice = super::fired_tests::fired("TypeError: x is undefined", false);
    assert!(tracker::open(&c, gh, Kind::GitHub, (1, "shop"), &notice, AT).unwrap());
    assert!(tracker::open(&c, lin, Kind::Linear, (1, "shop"), &notice, AT).unwrap());
    assert_eq!(marker(5), marker(3));
    assert_eq!(id(6), id(4));
}

#[test]
fn an_issue_page_says_why_the_last_ticket_failed_until_one_is_forgotten() {
    let (c, [gh, lin, ..]) = store();
    open(&c, 3, gh).unwrap();
    super::store::delivered(
        &c,
        &[1],
        AT + 5,
        &Err(super::Failed::for_good(
            "GitHub answered 410: the repository's issues are off",
        )),
    )
    .unwrap();
    let offered = ticket::trackers(&c, 3).unwrap();
    assert_eq!(
        serde_json::to_value(&offered[0]).unwrap(),
        serde_json::json!({
            "channel": gh, "kind": "github", "to": "acme/shop",
            "failed_at": "2030-03-17T17:46:40.005Z",
            "failed": "GitHub answered 410: the repository's issues are off",
        })
    );
    assert_eq!(offered[1].failed, None, "channel {lin} failed nothing");
    open(&c, 3, gh).unwrap();
    opened(&c);
    ticket::unlink(&c, (3, gh)).unwrap().unwrap();
    assert_eq!(ticket::trackers(&c, 3).unwrap()[0].failed, None);
}

#[test]
fn the_rounds_migration_runs_on_a_database_of_schema_44() {
    let mut c = memory();
    c.execute_batch(&format!(
        "{} {} {} {} PRAGMA user_version=44;",
        crate::metrics::migration::UNDO,
        crate::accounts::sso::ROLES_UNDO,
        crate::accounts::sso::SIDS_UNDO,
        tracker::ROUNDS_UNDO
    ))
    .unwrap();
    crate::store::init(&mut c).unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 48);
    fixture::issue(&c, 3, "error", AT);
    let gh = channel(&c, Some(1), Kind::GitHub);
    assert_eq!(tracker::round(&c, 3, gh).unwrap(), 0);
    c.execute(tracker::NEXT_ROUND, [3, gh]).unwrap();
    assert_eq!(tracker::round(&c, 3, gh).unwrap(), 1);
}
