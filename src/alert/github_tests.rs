//! GitHub channels against the fake of its issues API: the request as
//! sent, the link stored with the sent row, a second firing that sends
//! nothing, a lost answer or a stop before the row that opens one issue,
//! the lookup's pages, the statuses that fail at once, the rate limits
//! that move `next_at`, and the links of an answer Davy refuses.

use super::{
    Failed, Kind, Notice,
    deliver::send,
    fake::{self, LOST, github::PATH},
    pagerduty_tests::{flush, sorted},
    store,
    tests::public_url,
    tracker::Link,
    tracker_tests::{AT, fire, links_of, open_link, payload, row, store_of, through},
};
use crate::net;
use rusqlite::Connection;

const TOKEN: &str = "github_pat_0123456789abcdef";
/// What a lookup of a row queued at [`AT`] lists, the newest first, from
/// an hour before it.
const SINCE: &str = "state=all&sort=created&direction=desc&since=2030-03-17T16:46:40Z&per_page=15";

/// A store with a GitHub channel of shop that fired once for issue 3.
fn fired() -> (Connection, i64) {
    let (c, ch) = store_of(Kind::GitHub);
    assert!(fire(&c, ch, Kind::GitHub, AT));
    (c, ch)
}

/// The link of the issue the fake opened as number `n`.
fn opened(n: u64) -> Link {
    Link {
        url: Some(format!("https://github.com/acme/shop/issues/{n}")),
        id: format!("#{n}"),
    }
}

/// Each request's method and path.
fn requests(fake: &fake::Server) -> Vec<(String, String)> {
    fake.seen()
        .into_iter()
        .map(|r| (r.method, r.path))
        .collect()
}

fn post() -> (String, String) {
    ("POST".to_owned(), PATH.to_owned())
}

fn list(page: u32) -> (String, String) {
    ("GET".to_owned(), format!("{PATH}?{SINCE}&page={page}"))
}

#[tokio::test]
async fn a_firing_opens_one_issue_and_stores_its_link_with_the_sent_row() {
    let fake = fake::github::start().await;
    let (c, ch) = fired();
    let transports = through(&fake);
    assert_eq!(flush(&c, &transports, AT).await, [Ok(Some(opened(1)))]);
    assert_eq!(requests(&fake), [list(1), post()]);
    let seen = fake.seen();
    let sent = &seen[1];
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("POST", PATH));
    let mut headers = [
        ("accept", "application/vnd.github+json".to_owned()),
        ("authorization", format!("Bearer {TOKEN}")),
        ("content-length", sent.body.len().to_string()),
        ("content-type", "application/json".to_owned()),
        ("host", format!("{}:{}", fake::github::HOST, fake.port)),
        ("user-agent", net::USER_AGENT.to_owned()),
        ("x-github-api-version", "2022-11-28".to_owned()),
    ]
    .map(|(name, value)| (name.to_owned(), value))
    .to_vec();
    headers.sort();
    assert_eq!(sorted(sent), headers);
    let stored = payload(&c, 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&sent.body).unwrap(),
        serde_json::json!({
            "title": "TypeError: x is undefined",
            "body": stored["body"],
            "labels": ["davy"],
        })
    );
    assert_eq!(
        links_of(&c),
        [open_link(
            ch,
            "github",
            Some("https://github.com/acme/shop/issues/1"),
            "#1"
        )]
    );
    let (_, failed, attempts, error) = row(&c, 1);
    assert_eq!((failed, attempts, error), (None, 1, None));
    assert!(!fire(&c, ch, Kind::GitHub, AT + 60_000));
    assert_eq!(flush(&c, &transports, AT + 60_000).await, []);
    assert_eq!(fake.seen().len(), 2);
    let stored: String = c
        .query_row("SELECT payload FROM notifications", [], |r| r.get(0))
        .unwrap();
    assert!(!stored.contains(TOKEN), "{stored}");
}

#[tokio::test]
async fn a_lost_answer_is_found_by_its_marker_and_opens_no_second_issue() {
    let fake = fake::github::start().await;
    let (c, ch) = fired();
    let transports = through(&fake);
    fake.answer(&[202, LOST]);
    let [Err(lost)] = &flush(&c, &transports, AT).await[..] else {
        panic!("the lost answer is tried again")
    };
    assert!(lost.again, "{lost:?}");
    let (next, ..) = row(&c, 1);
    assert_eq!(flush(&c, &transports, next).await, [Ok(Some(opened(1)))]);
    assert_eq!(requests(&fake), [list(1), post(), list(1)]);
    assert_eq!(
        links_of(&c),
        [open_link(
            ch,
            "github",
            Some("https://github.com/acme/shop/issues/1"),
            "#1"
        )]
    );
}

#[tokio::test]
async fn a_retry_that_finds_no_marker_opens_the_issue() {
    let fake = fake::github::start().await;
    let (c, _) = fired();
    let transports = through(&fake);
    fake.answer(&[202, 500]);
    assert_eq!(
        flush(&c, &transports, AT).await,
        [Err("GitHub answered 500".into())]
    );
    let (next, ..) = row(&c, 1);
    assert_eq!(flush(&c, &transports, next).await, [Ok(Some(opened(1)))]);
    assert_eq!(requests(&fake), [list(1), post(), list(1), post()]);
}

#[tokio::test]
async fn a_stop_after_the_send_before_the_row_opens_no_second_issue() {
    let fake = fake::github::start().await;
    let (c, ch) = fired();
    let transports = through(&fake);
    // GitHub opens the issue, and Davy stops before the writer stores it:
    // the row still has no attempt.
    let due = store::due(&c, AT, &public_url(), true).unwrap();
    assert_eq!(send(&transports, &due[0], AT).await, Ok(Some(opened(1))));
    assert_eq!(row(&c, 1).2, 0);
    assert_eq!(flush(&c, &transports, AT).await, [Ok(Some(opened(1)))]);
    assert_eq!(requests(&fake), [list(1), post(), list(1)]);
    assert_eq!(
        links_of(&c),
        [open_link(
            ch,
            "github",
            Some("https://github.com/acme/shop/issues/1"),
            "#1"
        )]
    );
}

#[tokio::test]
async fn a_later_row_finds_the_issue_a_row_that_failed_for_good_opened_unseen() {
    let fake = fake::github::start().await;
    let (c, ch) = fired();
    let transports = through(&fake);
    fake.answer(&[202, LOST, 404]);
    flush(&c, &transports, AT).await;
    let (next, ..) = row(&c, 1);
    let [Err(gone)] = &flush(&c, &transports, next).await[..] else {
        panic!("the lookup fails")
    };
    assert!(!gone.again, "{gone:?}");
    assert_eq!(links_of(&c), []);
    assert!(fire(&c, ch, Kind::GitHub, next));
    assert_eq!(flush(&c, &transports, next).await, [Ok(Some(opened(1)))]);
    let posts = requests(&fake).iter().filter(|r| r.0 == "POST").count();
    assert_eq!(posts, 1, "{:?}", requests(&fake));
}

#[tokio::test]
async fn a_lookup_lists_from_a_whole_second_an_hour_before_the_row() {
    let fake = fake::github::start().await;
    let (c, ch) = store_of(Kind::GitHub);
    assert!(fire(&c, ch, Kind::GitHub, AT + 1_234));
    flush(&c, &through(&fake), AT + 1_234).await;
    assert_eq!(
        requests(&fake)[0].1,
        format!(
            "{PATH}?state=all&sort=created&direction=desc&since=2030-03-17T16:46:41Z&per_page=15&page=1"
        )
    );
}

#[tokio::test]
async fn a_lookup_stops_at_an_issue_opened_before_its_hour_and_opens_the_issue() {
    let fake = fake::github::start().await;
    let (c, _) = fired();
    fake.answer(&[fake::github::CROWDED, fake::github::STALE]);
    assert_eq!(flush(&c, &through(&fake), AT).await, [Ok(Some(opened(1)))]);
    assert_eq!(requests(&fake), [list(1), list(2), post()]);
}

#[tokio::test]
async fn a_lookup_past_300_issues_without_the_marker_fails_the_row_for_good() {
    let fake = fake::github::start().await;
    let (c, ch) = fired();
    let transports = through(&fake);
    fake.answer(&[fake::github::CROWDED; 20]);
    let past = "GitHub lists over 300 issues since this row was queued and none holds its \
                marker, so Davy opens none rather than risk a second: check the repository";
    assert_eq!(
        flush(&c, &transports, AT).await,
        [Err(Failed::for_good(past))]
    );
    assert_eq!(requests(&fake), (1..=20).map(list).collect::<Vec<_>>());
    assert_eq!(row(&c, 1), (AT, Some(AT), 1, Some(past.to_owned())));
    assert_eq!(links_of(&c), [], "a later firing may open one");
    assert!(fire(&c, ch, Kind::GitHub, AT));
}

#[tokio::test]
async fn each_status_no_retry_can_change_fails_the_row_at_once() {
    for (status, words) in [
        (400, "it could not read the request"),
        (401, "the token is wrong or has expired"),
        (403, "the token may not open issues in this repository"),
        (404, "no such repository, or the token cannot see it"),
        (410, "the repository has issues turned off"),
        (422, "it refused the issue, which no retry can change"),
    ] {
        let fake = fake::github::start().await;
        let (c, _) = fired();
        fake.answer(&[202, status]);
        let error = format!("GitHub answered {status}: {words}");
        assert_eq!(
            flush(&c, &through(&fake), AT).await,
            [Err(Failed::for_good(error.clone()))]
        );
        assert_eq!(row(&c, 1), (AT, Some(AT), 1, Some(error)));
        assert_eq!(links_of(&c), []);
    }
}

#[tokio::test]
async fn a_rate_limit_moves_next_at_to_the_wait_it_names() {
    for (status, wait) in [
        (429, 120),
        (fake::github::LIMITED, 600),
        (fake::github::SECONDARY, 60),
    ] {
        let fake = fake::github::start().await;
        let (c, _) = fired();
        fake.answer(&[status]);
        let answered = if status == 429 { 429 } else { 403 };
        let error = format!(
            "GitHub answered {answered}: its rate limit is reached, so Davy waits {wait} s"
        );
        let [Err(failed)] = &flush(&c, &through(&fake), AT).await[..] else {
            panic!("one try")
        };
        assert_eq!(failed.error, error);
        assert_eq!(row(&c, 1), (AT + wait * 1000, None, 1, Some(error)));
    }
}

#[tokio::test]
async fn a_moved_repository_fails_the_row_with_what_to_do() {
    for status in [301, 307] {
        let fake = fake::github::start().await;
        let (c, _) = fired();
        fake.answer(&[status]);
        let error = format!(
            "GitHub answered {status}: the repository was renamed or moved: remove the channel \
             and add it again with the new OWNER/REPO"
        );
        assert_eq!(
            flush(&c, &through(&fake), AT).await,
            [Err(Failed::for_good(error))]
        );
        assert_eq!(fake.seen().len(), 1);
    }
}

#[tokio::test]
async fn a_foreign_url_is_refused_as_a_link_and_an_unreadable_answer_still_sends_the_row() {
    let fake = fake::github::start().await;
    let (c, ch) = fired();
    fake.answer(&[202, fake::github::FOREIGN]);
    assert_eq!(
        flush(&c, &through(&fake), AT).await,
        [Ok(Some(Link {
            url: None,
            id: "#1".into()
        }))]
    );
    assert_eq!(links_of(&c), [open_link(ch, "github", None, "#1")]);

    let fake = fake::github::start().await;
    let (c, ch) = fired();
    fake.answer(&[202, fake::github::GARBLED]);
    assert_eq!(
        flush(&c, &through(&fake), AT).await,
        [Ok(Some(Link {
            url: None,
            id: String::new()
        }))]
    );
    assert_eq!(links_of(&c), [open_link(ch, "github", None, "")]);
    assert_eq!(row(&c, 1).1, None);
}

#[tokio::test]
async fn a_test_reads_the_first_issue_and_opens_none() {
    let fake = fake::github::start().await;
    let (c, ch) = store_of(Kind::GitHub);
    assert_eq!(store::test(&c, ch, AT).unwrap(), Ok(()));
    assert_eq!(payload(&c, 1), serde_json::json!({"do": "read"}));
    assert_eq!(flush(&c, &through(&fake), AT).await, [Ok(None)]);
    let seen = fake.seen();
    assert_eq!(
        (
            seen[0].method.as_str(),
            seen[0].path.as_str(),
            seen[0].body.as_str()
        ),
        ("GET", "/repos/acme/shop/issues?per_page=1", "")
    );
    assert_eq!(links_of(&c), []);
}

#[tokio::test]
async fn an_answer_never_reaches_the_rows_error_and_a_foreign_url_is_never_sent_to() {
    let fake = fake::github::start().await;
    let (c, _) = fired();
    fake.answer(&[401]);
    flush(&c, &through(&fake), AT).await;
    let error = row(&c, 1).3.unwrap();
    assert!(!error.contains("ghp_leaked"), "{error}");
    assert!(!error.contains(TOKEN), "{error}");

    let fake = fake::github::start().await;
    let (c, ch) = fired();
    c.execute(
        "UPDATE channels SET url='https://evil.example/repos/acme/shop/issues' WHERE id=?1",
        [ch],
    )
    .unwrap();
    let refused =
        "the stored URL is not an issues page of api.github.com, so the issue was not opened";
    assert_eq!(
        flush(&c, &through(&fake), AT).await,
        [Err(Failed::for_good(refused))]
    );
    assert_eq!(fake.seen(), []);
}

#[test]
fn a_tracker_queues_no_notice_but_its_ticket_and_a_test() {
    let (c, ch) = store_of(Kind::GitHub);
    for notice in [
        Notice::MonitorDown(super::tests::incident()),
        super::fired_tests::fired("TypeError: x is undefined", false),
    ] {
        assert!(!store::queue(&c, ch, Kind::GitHub, Some((1, "shop")), &notice, AT).unwrap());
    }
    assert_eq!(links_of(&c), []);
}
