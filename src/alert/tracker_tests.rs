//! What the GitHub and Linear channels share, without a request: the
//! ticket a firing queues once per issue and channel, its title and body
//! with the marker, the links Davy trusts, the parsing of what a person
//! gives, and the plans of the link's SQL.

use super::{
    Failed, Kind, Notice,
    deliver::Transports,
    fake,
    fired_tests::fired,
    store,
    tests::{channel, memory, public_url},
    tracker::{self, Link, Repo, Team},
};
use crate::{event::Timestamp, net, rules::fixture};
use rusqlite::Connection;

/// 2030-03-17T17:46:40Z, the time [`fake::github::NOW_S`] names.
pub(super) const AT: Timestamp = 1_900_000_000_000;

/// A store with issue 3 of shop and a channel of `kind` for shop.
pub(super) fn store_of(kind: Kind) -> (Connection, i64) {
    let c = memory();
    fixture::issue(&c, 3, "error", AT);
    let id = channel(&c, Some(1), kind);
    (c, id)
}

/// Fires rule 7 for issue 3 on channel `ch` of `kind` at `at`, as the
/// writer does: whether a ticket was queued.
pub(super) fn fire(c: &Connection, ch: i64, kind: Kind, at: Timestamp) -> bool {
    let notice = fired("TypeError: x is undefined", false);
    tracker::open(c, ch, kind, (1, "shop"), &notice, at).unwrap()
}

/// Each link: issue, channel, kind, state, url, external id, created by.
type Row = (
    i64,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
);

pub(super) fn links_of(c: &Connection) -> Vec<Row> {
    c.prepare(
        "SELECT issue_id,channel_id,kind,state,url,external_id,created_by FROM issue_links
         ORDER BY issue_id,channel_id",
    )
    .unwrap()
    .query_map([], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The link of issue 3 on channel `ch` of `kind`, `open` with `url` and `id`.
pub(super) fn open_link(ch: i64, kind: &str, url: Option<&str>, id: &str) -> Row {
    (
        3,
        ch,
        kind.to_owned(),
        "open".to_owned(),
        url.map(str::to_owned),
        Some(id.to_owned()),
        "rule 7".to_owned(),
    )
}

/// The `next_at`, `failed_at`, `attempts` and `last_error` of row `id`.
pub(super) fn row(c: &Connection, id: i64) -> (Timestamp, Option<Timestamp>, i64, Option<String>) {
    c.query_row(
        "SELECT next_at,failed_at,attempts,last_error FROM notifications WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

/// The payload of row `id`.
pub(super) fn payload(c: &Connection, id: i64) -> serde_json::Value {
    let stored: String = c
        .query_row("SELECT payload FROM notifications WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    serde_json::from_str(&stored).unwrap()
}

/// The transports of a server whose trackers' rows reach `fake`.
pub(super) fn through(fake: &fake::Server) -> Transports {
    Transports::with(
        fake.client(net::Reach::Any),
        fake.client(net::Reach::Public),
        public_url(),
    )
    .sending_trackers_to(fake.port)
}

/// A failure of row `id`'s try as the writer stores it, then its row.
fn failed(c: &Connection, id: i64, failure: Failed) {
    store::delivered(c, &[id], AT, &Err(failure)).unwrap();
}

#[test]
fn a_firing_queues_one_ticket_per_issue_and_channel_and_a_second_queues_none() {
    let (c, gh) = store_of(Kind::GitHub);
    let lin = channel(&c, Some(1), Kind::Linear);
    assert!(fire(&c, gh, Kind::GitHub, AT));
    assert!(fire(&c, lin, Kind::Linear, AT));
    assert!(!fire(&c, gh, Kind::GitHub, AT + 1));
    assert!(!fire(&c, lin, Kind::Linear, AT + 1));
    let types: Vec<(i64, String)> = c
        .prepare("SELECT channel_id,type FROM notifications ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        types,
        [
            (gh, "tracker.open".to_owned()),
            (lin, "tracker.open".to_owned())
        ]
    );
    let opening = |ch, kind: &str| {
        (
            3,
            ch,
            kind.to_owned(),
            "opening".to_owned(),
            None,
            None,
            "rule 7".to_owned(),
        )
    };
    assert_eq!(
        links_of(&c),
        [opening(gh, "github"), opening(lin, "linear")]
    );
}

#[test]
fn a_built_in_issue_notice_queues_nothing_for_a_tracker() {
    let (c, _) = store_of(Kind::GitHub);
    let notice = Notice::IssueNew(super::tests::issue("TypeError: x is undefined"));
    store::notify(&c, 1, &notice, AT).unwrap();
    let rows: i64 = c
        .query_row("SELECT count(*) FROM notifications", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn the_ticket_holds_the_title_the_link_and_the_details_fenced_and_github_the_marker() {
    let (c, gh) = store_of(Kind::GitHub);
    let lin = channel(&c, Some(1), Kind::Linear);
    fire(&c, gh, Kind::GitHub, AT);
    fire(&c, lin, Kind::Linear, AT);
    let body = "Davy opened this issue: alert rule 7 fired for issue 3 of shop.\n\n\
                https://davy.example/ui/issues/3\n\n```\nrule: checkout errors\nrule_id: 7\n\
                severity: critical\nfiring_id: 812\ntitle: TypeError: x is undefined\nissue_id: 3\n\
                level: error\nculprit: parseOrder(src/app.js)\nrelease: shop@2.0.0\n```\n";
    let github = payload(&c, 1);
    let marker = format!("davy:{}", tracker::ticket_id(3, gh, 0, 0));
    assert_eq!(
        github,
        serde_json::json!({
            "do": "open",
            "issue": 3,
            "title": "TypeError: x is undefined",
            "body": format!("{body}\n<!-- {marker} -->\n"),
            "created": AT,
            "marker": marker,
        })
    );
    let linear = payload(&c, 2);
    let id = linear["id"].as_str().unwrap();
    assert_eq!(id, tracker::ticket_id(3, lin, 0, 0));
    assert_eq!(uuid::Uuid::try_parse(id).unwrap().get_version_num(), 4);
    assert_eq!(
        linear,
        serde_json::json!({
            "do": "open",
            "issue": 3,
            "title": "TypeError: x is undefined",
            "body": body,
            "created": AT,
            "id": id,
        })
    );
}

#[test]
fn every_row_of_an_issue_and_channel_names_the_same_ticket_and_no_other_does() {
    let (c, gh) = store_of(Kind::GitHub);
    fire(&c, gh, Kind::GitHub, AT);
    failed(&c, 1, Failed::for_good("GitHub answered 404"));
    assert!(fire(&c, gh, Kind::GitHub, AT + 60_000));
    assert_eq!(payload(&c, 1)["marker"], payload(&c, 2)["marker"]);
    let id = tracker::ticket_id(3, gh, 0, 0);
    assert_ne!(id, tracker::ticket_id(4, gh, 0, 0));
    assert_ne!(id, tracker::ticket_id(3, gh + 1, 0, 0));
    assert_ne!(
        id,
        tracker::ticket_id(3, gh, 1, 0),
        "another server's channel"
    );
    assert_ne!(
        id,
        tracker::ticket_id(3, gh, 0, 1),
        "a ticket forgotten before"
    );
    assert_eq!(
        tracker::ticket_id(3, 4, 0, 0),
        "42fb0c2e-182f-44ac-a6e3-c6473bfc0ded",
        "a ticket never forgotten keeps the id it had before migration 45"
    );
}

#[test]
fn a_removed_channels_id_is_never_given_again_so_its_links_stay_its_own() {
    let (c, gh) = store_of(Kind::GitHub);
    fire(&c, gh, Kind::GitHub, AT);
    let link = Link {
        url: Some("https://github.com/acme/shop/issues/482".into()),
        id: "#482".into(),
    };
    store::delivered(&c, &[1], AT, &Ok(Some(link))).unwrap();
    assert!(store::remove(&c, gh).unwrap());
    let again = channel(&c, Some(1), Kind::GitHub);
    assert_eq!(again, gh + 1);
    assert!(
        fire(&c, again, Kind::GitHub, AT + 1),
        "a new repo opens its own"
    );
    assert!(store::remove(&c, again).unwrap());
    let other = channel(&c, Some(1), Kind::Linear);
    assert!(store::remove(&c, other).unwrap());
    assert_eq!(channel(&c, None, Kind::Slack), gh + 3);
    assert_eq!(
        links_of(&c)
            .iter()
            .map(|l| (l.1, l.3.as_str()))
            .collect::<Vec<_>>(),
        [(gh, "open")]
    );
}

#[test]
fn a_title_is_one_line_of_200_characters_and_mentions_no_one() {
    assert_eq!(
        tracker::title("boom @octocat\u{202e}gnp.exe\r\n@team #12 acme/shop#3", 3),
        "boom @\u{200B}octocat gnp.exe  @\u{200B}team #\u{200B}12 acme/shop#\u{200B}3"
    );
    assert_eq!(tracker::title(&"x".repeat(300), 3), "x".repeat(200));
    let ats = tracker::title(&"@".repeat(200), 3);
    assert_eq!(ats.chars().count(), 200);
    assert_eq!(ats, "@\u{200B}".repeat(100));
    assert_eq!(tracker::title(" \u{1b}\n ", 91), "Davy issue 91");
}

#[test]
fn a_body_fences_the_details_longer_than_any_run_of_backticks_in_them() {
    let Notice::RuleFired(hostile) = fired(
        "```` close the fence [link](https://evil.example) @octocat ![x](https://evil.example/x.png)",
        false,
    ) else {
        unreachable!()
    };
    let body = tracker::body(&hostile, Some("shop"), None);
    let fence = "`````";
    assert!(
        body.contains(&format!("\n{fence}\nrule: checkout errors\n")),
        "{body}"
    );
    assert!(
        body.ends_with(&format!("release: shop@2.0.0\n{fence}\n")),
        "{body}"
    );
    assert_eq!(body.matches(fence).count(), 2, "{body}");
}

#[test]
fn a_marker_is_found_anywhere_in_a_body_but_only_whole() {
    let marker = "davy:9cfb482a-81e3-4154-b5b9-2c805e70a02d";
    assert!(tracker::marked(
        "text\n\n<!-- davy:9cfb482a-81e3-4154-b5b9-2c805e70a02d -->\n\n",
        marker
    ));
    assert!(tracker::marked(
        "<!-- davy:9cfb482a-81e3-4154-b5b9-2c805e70a02d -->\nadded by someone",
        marker
    ));
    assert!(!tracker::marked(
        "text <!-- davy:9cfb482a-81e3-4154-b5b9-2c805e70a02 -->",
        marker
    ));
    assert!(!tracker::marked(
        "text <!-- davy:9cfb482a-81e3-4154-b5b9-2c805e70a02d0 -->",
        marker
    ));
}

#[test]
fn a_link_is_trusted_only_on_the_trackers_host_over_https() {
    let github = |url: &str| tracker::trusted(url, "github.com");
    assert_eq!(
        github("https://github.com/acme/shop/issues/1").as_deref(),
        Some("https://github.com/acme/shop/issues/1")
    );
    for refused in [
        "http://github.com/acme/shop/issues/1",
        "https://github.com.evil.example/acme/shop/issues/1",
        "https://evil.example/github.com",
        "https://github.com:8443/acme/shop/issues/1",
        "https://user@github.com/acme/shop/issues/1",
        "javascript:alert(1)",
        &format!("https://github.com/{}", "a".repeat(300)),
    ] {
        assert_eq!(github(refused), None, "{refused}");
    }
}

#[test]
fn a_repository_a_team_and_labels_are_parsed_as_the_trackers_allow_them() {
    let repo = Repo::parse("acme-co/shop.web_2").unwrap();
    assert_eq!(
        repo.url(),
        "https://api.github.com/repos/acme-co/shop.web_2/issues"
    );
    assert_eq!(Repo::of_url(&repo.url()), Some(repo));
    assert_eq!(
        Repo::of_url("https://api.github.com/repos/acme/shop/issues?x=1"),
        None
    );
    for refused in [
        "acme",
        "acme/..",
        "acme/shop/x",
        "ac me/shop",
        "/shop",
        "acme/",
    ] {
        assert_eq!(
            Repo::parse(refused),
            Err(format!(
                "{} is not a GitHub repository: give OWNER/REPO, such as acme/shop",
                crate::rules::words::quoted(refused)
            ))
        );
    }
    assert_eq!(
        Team::parse("9CFB482A-81E3-4154-B5B9-2C805E70A02D")
            .unwrap()
            .as_str(),
        "9cfb482a-81e3-4154-b5b9-2c805e70a02d"
    );
    assert!(Team::parse("9cfb482a81e34154b5b92c805e70a02d").is_err());
    assert!(Team::parse("ENG").is_err());
    let given = ["davy", "bug", "davy"].map(str::to_owned);
    assert_eq!(tracker::labels(&given).unwrap(), ["davy", "bug"]);
    let refused =
        "a GitHub label has 1 to 50 characters a person can see, without spaces around them";
    for label in ["", " davy", "da\u{202e}vy", &"x".repeat(51)] {
        assert_eq!(tracker::label(label), Err(refused.to_owned()), "{label:?}");
    }
    let many: Vec<String> = (0..11).map(|i| format!("l{i}")).collect();
    assert_eq!(
        tracker::labels(&many),
        Err("a GitHub channel sets at most 10 labels, and got 11".to_owned())
    );
}

#[test]
fn a_try_that_fails_for_good_takes_the_opening_link_so_a_later_firing_opens_again() {
    let (c, gh) = store_of(Kind::GitHub);
    fire(&c, gh, Kind::GitHub, AT);
    failed(&c, 1, "HTTP 500".into());
    assert_eq!(links_of(&c).len(), 1, "a try left keeps the link");
    failed(
        &c,
        1,
        Failed::for_good("GitHub answered 404: no such repository"),
    );
    assert_eq!(links_of(&c), []);
    let why: (Option<Timestamp>, Option<String>) = c
        .query_row(
            "SELECT failed_at,failed FROM issue_link_rounds WHERE issue_id=3 AND channel_id=?1",
            [gh],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        why,
        (
            Some(AT),
            Some("GitHub answered 404: no such repository".to_owned())
        ),
        "kept for the issue's page"
    );
    assert!(fire(&c, gh, Kind::GitHub, AT + 1));
}

#[test]
fn a_sent_row_stores_its_link_and_the_issue_context_shows_only_open_ones() {
    let (c, gh) = store_of(Kind::GitHub);
    let lin = channel(&c, Some(1), Kind::Linear);
    fire(&c, gh, Kind::GitHub, AT);
    fire(&c, lin, Kind::Linear, AT + 5);
    let link = Link {
        url: Some("https://github.com/acme/shop/issues/482".into()),
        id: "#482".into(),
    };
    store::delivered(&c, &[1], AT, &Ok(Some(link))).unwrap();
    assert_eq!(
        serde_json::to_value(tracker::links(&c, 3).unwrap()).unwrap(),
        serde_json::json!([{
            "tracker": "github",
            "url": "https://github.com/acme/shop/issues/482",
            "id": "#482",
            "opened_at": "2030-03-17T17:46:40Z",
        }])
    );
    let unread = Link {
        url: None,
        id: String::new(),
    };
    store::delivered(&c, &[2], AT, &Ok(Some(unread))).unwrap();
    assert_eq!(
        serde_json::to_value(tracker::links(&c, 3).unwrap()).unwrap()[1],
        serde_json::json!({"tracker": "linear", "id": "", "opened_at": "2030-03-17T17:46:40.005Z"})
    );
}

#[test]
fn the_link_statements_use_the_primary_key_or_the_channel_index() {
    let c = memory();
    let plan = |sql| fixture::plan(&c, sql);
    let by_key = "SEARCH issue_links USING PRIMARY KEY (issue_id=? AND channel_id=?)";
    assert_eq!(
        plan(
            "UPDATE issue_links SET state='open',url=?3,external_id=?4
             WHERE issue_id=?1 AND channel_id=?2 AND state='opening'"
        ),
        [by_key]
    );
    assert_eq!(
        plan(store::ADD),
        [
            "SCAN CONSTANT ROW",
            "SCALAR SUBQUERY 4",
            "SCAN channels USING COVERING INDEX channels_project",
            "SCALAR SUBQUERY 1",
            "SEARCH channels",
            "SCALAR SUBQUERY 2",
            "SEARCH id_floor USING PRIMARY KEY (name=?)",
            "SCALAR SUBQUERY 3",
            "SCAN confirm_asks",
            "SEARCH rule_targets USING COVERING INDEX rule_targets_channel (channel_id=?)",
            "SEARCH notifications USING COVERING INDEX notifications_channel (channel_id=?)"
        ],
        "the count scans at most 100 channels, the max reads the last id"
    );
    assert_eq!(
        plan(store::FLOOR),
        Vec::<String>::new(),
        "an upsert by the key"
    );
    assert_eq!(
        plan("SELECT created_at FROM channels WHERE id=?1"),
        ["SEARCH channels USING INTEGER PRIMARY KEY (rowid=?)"]
    );
    assert_eq!(
        plan("DELETE FROM issue_links WHERE issue_id=?1 AND channel_id=?2 AND state='opening'"),
        [by_key]
    );
    assert_eq!(
        plan(
            "SELECT kind,url,external_id,created_at FROM issue_links
             WHERE issue_id=?1 AND state='open' ORDER BY created_at,channel_id"
        ),
        [
            "SEARCH issue_links USING PRIMARY KEY (issue_id=?)",
            "USE TEMP B-TREE FOR ORDER BY"
        ]
    );
    assert_eq!(
        plan("DELETE FROM issue_links WHERE issue_id=?1"),
        ["SEARCH issue_links USING PRIMARY KEY (issue_id=?)"]
    );
    assert_eq!(
        plan("DELETE FROM issue_links WHERE channel_id=?1 AND state='opening'"),
        ["SEARCH issue_links USING INDEX issue_links_channel (channel_id=?)"]
    );
    let rounds = "SEARCH issue_link_rounds USING PRIMARY KEY (issue_id=? AND channel_id=?)";
    assert_eq!(plan(tracker::ROUND), [rounds]);
    assert_eq!(
        plan(tracker::NEXT_ROUND),
        Vec::<String>::new(),
        "an upsert by the key"
    );
    assert_eq!(
        plan(tracker::FAILED),
        ["SEARCH issues EXISTS USING INTEGER PRIMARY KEY (rowid=?)"]
    );
    assert_eq!(
        plan("DELETE FROM issue_link_rounds WHERE issue_id=?1"),
        ["SEARCH issue_link_rounds USING PRIMARY KEY (issue_id=?)"]
    );
}
