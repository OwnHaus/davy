//! Linear channels against the fake of its GraphQL API: the request as
//! sent, the link stored with the sent row, a second firing that sends
//! nothing, a lost answer or a stop before the row that opens one issue,
//! a refused create whose issue exists, the answers that fail at once,
//! the rate limits, and the links of an answer Davy refuses.

use super::{
    Failed, Kind,
    deliver::send,
    fake::{self, LOST, linear::PATH},
    pagerduty_tests::{flush, headers, sorted},
    store,
    tests::public_url,
    tracker::Link,
    tracker_tests::{AT, fire, links_of, open_link, payload, row, store_of, through},
};
use rusqlite::Connection;

const KEY: &str = "lin_api_0123456789abcdef0123";
const TEAM: &str = "9cfb482a-81e3-4154-b5b9-2c805e70a02d";
const CREATE: &str = "mutation($input: IssueCreateInput!) { issueCreate(input: $input) { success issue { id identifier url } } }";
const ISSUE: &str = "query($id: String!) { issue(id: $id) { id identifier url } }";

/// A store with a Linear channel of shop that fired once for issue 3, and
/// the id Davy chose for the issue.
fn fired() -> (Connection, i64, String) {
    let (c, ch) = store_of(Kind::Linear);
    assert!(fire(&c, ch, Kind::Linear, AT));
    let id = payload(&c, 1)["id"].as_str().unwrap().to_owned();
    (c, ch, id)
}

/// The link of the issue the fake opened as `ENG-n`.
fn opened(n: u64) -> Link {
    Link {
        url: Some(format!("https://linear.app/acme/issue/ENG-{n}/boom")),
        id: format!("ENG-{n}"),
    }
}

/// The query of each request.
fn queries(fake: &fake::Server) -> Vec<String> {
    fake.seen()
        .iter()
        .map(|r| {
            serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["query"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn a_firing_opens_one_issue_with_its_own_id_and_stores_its_link() {
    let fake = fake::linear::start().await;
    let (c, ch, id) = fired();
    let transports = through(&fake);
    assert_eq!(flush(&c, &transports, AT).await, [Ok(Some(opened(1)))]);
    assert_eq!(queries(&fake), [ISSUE, CREATE]);
    let seen = fake.seen();
    let sent = &seen[1];
    assert_eq!((sent.method.as_str(), sent.path.as_str()), ("POST", PATH));
    let mut expected = headers(fake::linear::HOST, fake.port, &sent.body);
    expected.push(("authorization".to_owned(), KEY.to_owned()));
    expected.sort();
    assert_eq!(sorted(sent), expected);
    let stored = payload(&c, 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&sent.body).unwrap(),
        serde_json::json!({
            "query": CREATE,
            "variables": {"input": {
                "id": id,
                "teamId": TEAM,
                "title": "TypeError: x is undefined",
                "description": stored["body"],
            }},
        })
    );
    assert_eq!(
        links_of(&c),
        [open_link(
            ch,
            "linear",
            Some("https://linear.app/acme/issue/ENG-1/boom"),
            "ENG-1"
        )]
    );
    assert!(!fire(&c, ch, Kind::Linear, AT + 60_000));
    assert_eq!(flush(&c, &transports, AT + 60_000).await, []);
    assert_eq!(fake.seen().len(), 2);
}

#[tokio::test]
async fn a_lost_answer_is_found_by_the_issues_id_and_opens_no_second_issue() {
    let fake = fake::linear::start().await;
    let (c, ch, id) = fired();
    let transports = through(&fake);
    fake.answer(&[202, LOST]);
    flush(&c, &transports, AT).await;
    let (next, ..) = row(&c, 1);
    assert_eq!(flush(&c, &transports, next).await, [Ok(Some(opened(1)))]);
    assert_eq!(queries(&fake), [ISSUE, CREATE, ISSUE]);
    let asked: serde_json::Value = serde_json::from_str(&fake.seen()[2].body).unwrap();
    assert_eq!(asked["variables"], serde_json::json!({"id": id}));
    assert_eq!(
        links_of(&c),
        [open_link(
            ch,
            "linear",
            Some("https://linear.app/acme/issue/ENG-1/boom"),
            "ENG-1"
        )]
    );
}

#[tokio::test]
async fn a_retry_that_finds_no_issue_opens_it_with_the_same_id() {
    let fake = fake::linear::start().await;
    let (c, _, id) = fired();
    let transports = through(&fake);
    fake.answer(&[202, 500]);
    assert_eq!(
        flush(&c, &transports, AT).await,
        [Err("Linear answered 500".into())]
    );
    let (next, ..) = row(&c, 1);
    assert_eq!(flush(&c, &transports, next).await, [Ok(Some(opened(1)))]);
    assert_eq!(queries(&fake), [ISSUE, CREATE, ISSUE, CREATE]);
    let ids: Vec<serde_json::Value> = fake
        .seen()
        .iter()
        .map(|r| serde_json::from_str::<serde_json::Value>(&r.body).unwrap())
        .filter_map(|b| b["variables"].get("input").map(|i| i["id"].clone()))
        .collect();
    assert_eq!(ids, [id.as_str(), id.as_str()]);
}

#[tokio::test]
async fn a_stop_after_the_send_before_the_row_opens_no_second_issue() {
    let fake = fake::linear::start().await;
    let (c, ch, _) = fired();
    let transports = through(&fake);
    // Linear opens the issue, and Davy stops before the writer stores it:
    // the row still has no attempt.
    let due = store::due(&c, AT, &public_url(), true).unwrap();
    assert_eq!(send(&transports, &due[0], AT).await, Ok(Some(opened(1))));
    assert_eq!(row(&c, 1).2, 0);
    assert_eq!(flush(&c, &transports, AT).await, [Ok(Some(opened(1)))]);
    assert_eq!(queries(&fake), [ISSUE, CREATE, ISSUE]);
    assert_eq!(
        links_of(&c),
        [open_link(
            ch,
            "linear",
            Some("https://linear.app/acme/issue/ENG-1/boom"),
            "ENG-1"
        )]
    );
}

#[tokio::test]
async fn a_refused_create_of_an_issue_that_exists_links_it_now_or_on_a_later_row() {
    let missed = fake::linear::MISSED;
    let fake = fake::linear::start().await;
    let (c, ch, _) = fired();
    let transports = through(&fake);
    let due = store::due(&c, AT, &public_url(), true).unwrap();
    assert_eq!(send(&transports, &due[0], AT).await, Ok(Some(opened(1))));
    // The lookup misses the issue, Linear refuses the create of its id,
    // and the second lookup finds it.
    fake.answer(&[missed]);
    assert_eq!(flush(&c, &transports, AT).await, [Ok(Some(opened(1)))]);
    assert_eq!(queries(&fake), [ISSUE, CREATE, ISSUE, CREATE, ISSUE]);
    assert_eq!(links_of(&c).len(), 1);

    let fake = fake::linear::start().await;
    let (c, ch2, _) = fired();
    assert_eq!(ch2, ch);
    let transports = through(&fake);
    let due = store::due(&c, AT, &public_url(), true).unwrap();
    assert_eq!(send(&transports, &due[0], AT).await, Ok(Some(opened(1))));
    // Both lookups miss it: the row fails, and a later row of the same
    // issue and channel, which sends the same id, finds it.
    fake.answer(&[missed, 202, missed]);
    let refused = "Linear answered 200: it refused the request, which no retry can change";
    assert_eq!(
        flush(&c, &transports, AT).await,
        [Err(Failed::for_good(refused))]
    );
    assert_eq!(links_of(&c), []);
    assert!(fire(&c, ch, Kind::Linear, AT + 60_000));
    assert_eq!(payload(&c, 2)["id"], payload(&c, 1)["id"]);
    assert_eq!(
        flush(&c, &transports, AT + 60_000).await,
        [Ok(Some(opened(1)))]
    );
    assert_eq!(queries(&fake).iter().filter(|q| *q == CREATE).count(), 2);
}

#[tokio::test]
async fn each_answer_no_retry_can_change_fails_the_row_at_once() {
    let refused_key = "the API key is wrong or was revoked";
    let refused_team = "the API key may not open issues in this team";
    let refused = "it refused the request, which no retry can change";
    for (status, answered, words) in [
        (400, 400, refused),
        (401, 401, refused_key),
        (403, 403, refused_team),
        (fake::linear::REFUSED, 200, refused_key),
        (fake::linear::UNSUCCESSFUL, 200, refused),
    ] {
        let fake = fake::linear::start().await;
        let (c, _, _) = fired();
        fake.answer(&[202, status]);
        let error = format!("Linear answered {answered}: {words}");
        assert_eq!(
            flush(&c, &through(&fake), AT).await,
            [Err(Failed::for_good(error.clone()))]
        );
        assert_eq!(row(&c, 1), (AT, Some(AT), 1, Some(error.clone())));
        assert!(!error.contains("leaked"), "{error}");
        assert_eq!(links_of(&c), []);
    }
}

#[tokio::test]
async fn a_rate_limit_waits_as_retry_after_says_or_as_the_schedule_does() {
    let fake = fake::linear::start().await;
    let (c, _, _) = fired();
    fake.answer(&[429]);
    let error = "Linear answered 429: its rate limit is reached, so Davy waits 30 s";
    flush(&c, &through(&fake), AT).await;
    assert_eq!(row(&c, 1), (AT + 30_000, None, 1, Some(error.to_owned())));

    let fake = fake::linear::start().await;
    let (c, _, _) = fired();
    fake.answer(&[fake::linear::LIMITED]);
    let error = "Linear answered 200: its rate limit is reached";
    assert_eq!(flush(&c, &through(&fake), AT).await, [Err(error.into())]);
    let (next, failed, attempts, stored) = row(&c, 1);
    assert!(next > AT, "{next}");
    assert_eq!(
        (failed, attempts, stored.as_deref()),
        (None, 1, Some(error))
    );
}

#[tokio::test]
async fn a_foreign_url_is_refused_as_a_link() {
    let fake = fake::linear::start().await;
    let (c, ch, _) = fired();
    fake.answer(&[202, fake::linear::FOREIGN]);
    assert_eq!(
        flush(&c, &through(&fake), AT).await,
        [Ok(Some(Link {
            url: None,
            id: "ENG-1".into()
        }))]
    );
    assert_eq!(links_of(&c), [open_link(ch, "linear", None, "ENG-1")]);
}

#[tokio::test]
async fn a_test_reads_the_team_and_opens_nothing() {
    let fake = fake::linear::start().await;
    let (c, ch) = store_of(Kind::Linear);
    assert_eq!(store::test(&c, ch, AT).unwrap(), Ok(()));
    assert_eq!(flush(&c, &through(&fake), AT).await, [Ok(None)]);
    let sent: serde_json::Value = serde_json::from_str(&fake.seen()[0].body).unwrap();
    assert_eq!(
        sent,
        serde_json::json!({
            "query": "query($id: String!) { team(id: $id) { id } }",
            "variables": {"id": TEAM},
        })
    );
    assert_eq!(links_of(&c), []);
}

#[tokio::test]
async fn a_stored_url_that_is_not_linears_is_never_sent_to() {
    let fake = fake::linear::start().await;
    let (c, ch, _) = fired();
    c.execute(
        "UPDATE channels SET url='https://evil.example/graphql' WHERE id=?1",
        [ch],
    )
    .unwrap();
    let refused =
        "the stored URL is not Linear's API at api.linear.app, so the issue was not opened";
    assert_eq!(
        flush(&c, &through(&fake), AT).await,
        [Err(Failed::for_good(refused))]
    );
    assert_eq!(fake.seen(), []);
}
