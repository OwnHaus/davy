//! PagerDuty channels against the fake of its Events API: each event and
//! header as sent, a resolve after its trigger under one key, the answers
//! that fail at once or are tried again, the fixed host under any reach,
//! and the key in no stored payload, error or output.

use super::{
    Failed, Kind, Notice, Secret, Sent,
    deliver::{Transports, send},
    fake::{self, pagerduty::PATH},
    fired_tests::{fired, spans},
    key,
    pagerduty::{self, Region},
    store,
    tests::{channel, incident, issue, memory, public_url},
};
use crate::{
    event::Timestamp,
    net,
    rules::{self, condition::Measure},
};
use rusqlite::{Connection, params};

const KEY: &str = "0123456789abcdefABCDEF0123456789";
/// 2026-11-20T08:42:01Z.
const AT: Timestamp = 1_795_164_121_000;
/// The start of each dedup key of the server at `https://davy.example/`.
const DEDUP: &str = "davy-e12e3e75fdc0ce50";

/// A store with shop's PagerDuty channel, whose stored URL is the events
/// host of the US region. Its events reach `fake` only through the
/// transports of [`through`].
fn store_on(_fake: &fake::Server) -> (Connection, i64) {
    let c = memory();
    let id = channel(&c, Some(1), Kind::PagerDuty);
    (c, id)
}

/// The transports of a server whose clients reach `fake`, the fixed one
/// with the reach it always has, and whose PagerDuty events go to `fake`
/// once the stored URL passed as an events host.
pub(super) fn through(fake: &fake::Server) -> Transports {
    Transports::with(
        fake.client(net::Reach::Any),
        fake.client(net::Reach::Public),
        public_url(),
    )
    .sending_events_to(fake.url(PATH))
}

/// Sends what is due at `now` as the notifier does, until nothing is, and
/// gives each result.
pub(super) async fn flush(c: &Connection, transports: &Transports, now: Timestamp) -> Vec<Sent> {
    let mut results = Vec::new();
    loop {
        let due = store::due(c, now, &public_url()).unwrap();
        if due.is_empty() {
            return results;
        }
        for row in due {
            let sent = send(transports, &row, now).await;
            store::delivered(c, &[row.id], now, &sent).unwrap();
            results.push(sent);
        }
    }
}

/// Each outbox row's type and payload, the oldest first.
fn stored(c: &Connection) -> Vec<(String, String)> {
    c.prepare("SELECT type,payload FROM notifications ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The `next_at`, `failed_at`, `attempts` and `last_error` of row `id`.
fn row(c: &Connection, id: i64) -> (Timestamp, Option<Timestamp>, i64, Option<String>) {
    c.query_row(
        "SELECT next_at,failed_at,attempts,last_error FROM notifications WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

/// What a request of `body` to the fake on `port` carries, sorted by name.
pub(super) fn headers(host: &str, port: u16, body: &str) -> Vec<(String, String)> {
    let mut headers = [
        ("accept", "*/*".to_owned()),
        ("content-length", body.len().to_string()),
        ("content-type", "application/json".to_owned()),
        ("host", format!("{host}:{port}")),
        ("user-agent", net::USER_AGENT.to_owned()),
    ]
    .map(|(name, value)| (name.to_owned(), value))
    .to_vec();
    headers.sort();
    headers
}

/// The headers of `request`, sorted by name.
pub(super) fn sorted(request: &fake::Request) -> Vec<(String, String)> {
    let mut headers = request.headers.clone();
    headers.sort();
    headers
}

fn resolve(dedup: &str) -> String {
    format!(r#"{{"routing_key":"{KEY}","event_action":"resolve","dedup_key":"{DEDUP}-{dedup}"}}"#)
}

#[tokio::test]
async fn a_monitor_down_triggers_and_its_up_resolves_the_same_incident() {
    let fake = fake::pagerduty::start().await;
    let (c, _) = store_on(&fake);
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    store::notify(&c, 1, &Notice::MonitorUp(incident()), AT + 1).unwrap();
    assert_eq!(
        stored(&c),
        [
            (
                "monitor.down".to_owned(),
                r#"{"event_action":"trigger","dedup":"incident-4-1795164000000","summary":"[shop] API is down: HTTP 503","severity":"critical","link":{"href":"/ui/monitors/1","text":"Monitor 1 in Davy"}}"#
                    .to_owned()
            ),
            (
                "monitor.up".to_owned(),
                r#"{"event_action":"resolve","dedup":"incident-4-1795164000000"}"#.to_owned()
            ),
        ]
    );
    assert_eq!(
        flush(&c, &through(&fake), AT + 1).await,
        [Ok(None), Ok(None)]
    );
    let seen = fake.seen();
    let bodies: Vec<&str> = seen.iter().map(|r| r.body.as_str()).collect();
    assert_eq!(
        bodies,
        [
            format!(
                r#"{{"routing_key":"{KEY}","event_action":"trigger","dedup_key":"{DEDUP}-incident-4-1795164000000","client":"Davy","client_url":"https://davy.example/ui/","payload":{{"summary":"[shop] API is down: HTTP 503","source":"davy.example","severity":"critical"}},"links":[{{"href":"https://davy.example/ui/monitors/1","text":"Monitor 1 in Davy"}}]}}"#
            ),
            resolve("incident-4-1795164000000"),
        ]
    );
    for request in &seen {
        assert_eq!(
            (request.method.as_str(), request.path.as_str()),
            ("POST", PATH)
        );
        assert_eq!(
            sorted(request),
            headers(fake::pagerduty::HOST, fake.port, &request.body)
        );
    }
}

#[tokio::test]
async fn a_rule_firing_triggers_with_its_severity_and_link_and_its_end_resolves_it() {
    let fake = fake::pagerduty::start().await;
    let (c, id) = store_on(&fake);
    let about = Some((1, "shop"));
    let fired = fired("TypeError: x is undefined", false);
    let Notice::RuleFired(firing) = fired.clone() else {
        unreachable!()
    };
    store::queue(&c, id, Kind::PagerDuty, about, &fired, AT).unwrap();
    store::queue(
        &c,
        id,
        Kind::PagerDuty,
        about,
        &Notice::RuleResolved(firing),
        AT,
    )
    .unwrap();
    assert_eq!(flush(&c, &through(&fake), AT).await, [Ok(None), Ok(None)]);
    let bodies: Vec<String> = fake.seen().into_iter().map(|r| r.body).collect();
    assert_eq!(
        bodies,
        [
            format!(
                r#"{{"routing_key":"{KEY}","event_action":"trigger","dedup_key":"{DEDUP}-firing-812","client":"Davy","client_url":"https://davy.example/ui/","payload":{{"summary":"shop: \"checkout errors\" fired: new issue 3 \"TypeError: x is undefined\"","source":"davy.example","severity":"critical"}},"links":[{{"href":"https://davy.example/ui/issues/3","text":"Issue 3 in Davy"}}]}}"#
            ),
            resolve("firing-812"),
        ]
    );
}

#[tokio::test]
async fn a_span_rule_links_to_the_rule() {
    let fake = fake::pagerduty::start().await;
    let (c, id) = store_on(&fake);
    let slow = spans(Measure::Latency, (812, 500));
    store::queue(&c, id, Kind::PagerDuty, Some((1, "shop")), &slow, AT).unwrap();
    assert_eq!(flush(&c, &through(&fake), AT).await, [Ok(None)]);
    let bodies: Vec<String> = fake.seen().into_iter().map(|r| r.body).collect();
    assert_eq!(
        bodies,
        [format!(
            r#"{{"routing_key":"{KEY}","event_action":"trigger","dedup_key":"{DEDUP}-firing-812","client":"Davy","client_url":"https://davy.example/ui/","payload":{{"summary":"shop: \"slow cart\" fired: p95 was 812 ms in 10 min, threshold 500 ms","source":"davy.example","severity":"error"}},"links":[{{"href":"https://davy.example/ui/rules/7","text":"Rule in Davy"}}]}}"#
        )]
    );
}

#[test]
fn a_summary_holds_no_control_character_or_reordering_mark() {
    let c = memory();
    let id = channel(&c, Some(1), Kind::PagerDuty);
    let hostile = super::Incident {
        reason: "HTTP 503\u{1b}[2J\u{202e}gnp.exe\r\nx".into(),
        ..incident()
    };
    store::queue(
        &c,
        id,
        Kind::PagerDuty,
        Some((1, "shop")),
        &Notice::MonitorDown(hostile),
        AT,
    )
    .unwrap();
    let event = pagerduty::event(
        &stored(&c)[0].1,
        &Secret::load(KEY.to_owned()),
        &public_url(),
    )
    .unwrap();
    let event: serde_json::Value = serde_json::from_str(&event).unwrap();
    assert_eq!(
        event["payload"]["summary"],
        "[shop] API is down: HTTP 503 [2J gnp.exe  x"
    );
}

#[tokio::test]
async fn a_400_fails_the_row_at_once_and_a_429_or_500_is_tried_again() {
    let fake = fake::pagerduty::start().await;
    let (c, _) = store_on(&fake);
    fake.answer(&[429, 500, 400]);
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    store::notify(&c, 1, &Notice::MonitorUp(incident()), AT).unwrap();
    let transports = through(&fake);
    assert_eq!(flush(&c, &transports, AT).await, [Err("HTTP 429".into())]);
    let (next, failed, attempts, error) = row(&c, 1);
    assert!(next > AT, "{next}");
    assert_eq!(
        (failed, attempts, error.as_deref()),
        (None, 1, Some("HTTP 429"))
    );
    assert_eq!(flush(&c, &transports, next).await, [Err("HTTP 500".into())]);
    let (next, ..) = row(&c, 1);
    let refused = "PagerDuty answered 400: it refused the event, which no retry can change";
    assert_eq!(
        flush(&c, &transports, next).await,
        [Err(Failed::for_good(refused)), Ok(None)],
        "the resolve goes out once the trigger failed"
    );
    assert_eq!(row(&c, 1), (next, Some(next), 3, Some(refused.to_owned())));
    assert_eq!(fake.seen().len(), 4);
    let dedup: Vec<String> = fake
        .seen()
        .iter()
        .map(|r| {
            serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["dedup_key"].to_string()
        })
        .collect();
    assert!(dedup.iter().all(|d| d == &dedup[0]), "{dedup:?}");
}

#[tokio::test]
async fn a_send_whose_answer_was_lost_is_sent_again_as_the_same_incident() {
    let fake = fake::pagerduty::start().await;
    let (c, _) = store_on(&fake);
    let transports = through(&fake);
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    // PagerDuty takes the event, and Davy stops before it stores that.
    let due = store::due(&c, AT, &public_url()).unwrap();
    assert_eq!(send(&transports, &due[0], AT).await, Ok(None));
    assert_eq!(flush(&c, &transports, AT).await, [Ok(None)]);
    let events: Vec<(String, String)> = fake
        .seen()
        .iter()
        .map(|r| {
            let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            (v["event_action"].to_string(), v["dedup_key"].to_string())
        })
        .collect();
    let one = (
        r#""trigger""#.to_owned(),
        format!(r#""{DEDUP}-incident-4-1795164000000""#),
    );
    assert_eq!(events, [one.clone(), one]);
}

#[tokio::test]
async fn an_events_host_at_a_private_address_is_refused_under_reach_any() {
    let fake = fake::pagerduty::start().await;
    let (c, _) = store_on(&fake);
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    for host in ["127.0.0.1", "localhost"] {
        let transports = Transports::new(net::Reach::Any, None, public_url())
            .unwrap()
            .sending_events_to(format!("https://{host}:{}{PATH}", fake.port));
        let due = store::due(&c, AT, &public_url()).unwrap();
        assert_eq!(
            send(&transports, &due[0], AT).await,
            Err("address is not public".into()),
            "{host}"
        );
    }
    assert_eq!(fake.seen(), []);
}

#[tokio::test]
async fn a_stored_url_that_is_not_an_events_host_fails_for_good_and_sends_nothing() {
    let fake = fake::pagerduty::start().await;
    let (c, id) = store_on(&fake);
    let refused = Failed::for_good(
        "the stored URL is not an events host of PagerDuty, so the event was not sent",
    );
    for (n, stored) in [
        "https://events.example.com/v2/enqueue",
        "http://events.pagerduty.com/v2/enqueue",
        "https://events.pagerduty.com/v2/enqueue?x=1",
    ]
    .into_iter()
    .enumerate()
    {
        c.execute(
            "UPDATE channels SET url=?2 WHERE id=?1",
            params![id, stored],
        )
        .unwrap();
        store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
        assert_eq!(
            flush(&c, &through(&fake), AT).await,
            [Err(refused.clone())],
            "{stored}"
        );
        let (_, failed, attempts, error) = row(&c, i64::try_from(n).unwrap() + 1);
        assert_eq!(
            (failed, attempts, error),
            (Some(AT), 1, Some(refused.error.clone()))
        );
    }
    assert_eq!(fake.seen(), [], "the fake is never reached");
}

#[tokio::test]
async fn a_channel_with_no_key_fails_its_row_and_the_other_channels_still_send() {
    let fake = fake::pagerduty::start().await;
    let (c, broken) = store_on(&fake);
    let edited = channel(&c, Some(1), Kind::PagerDuty);
    let other = channel(&c, Some(1), Kind::PagerDuty);
    c.execute("UPDATE channels SET secret=NULL WHERE id=?1", [broken])
        .unwrap();
    c.execute("UPDATE channels SET secret='short' WHERE id=?1", [edited])
        .unwrap();
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    let due = store::due(&c, AT, &public_url()).unwrap();
    let channels: Vec<i64> = due.iter().map(|d| d.channel).collect();
    assert_eq!(channels, [broken, edited, other]);
    let no_key = Failed::for_good(format!("pagerduty channel {broken} has no key"));
    let bad = Failed::for_good(format!("pagerduty channel {edited} has no valid key"));
    assert_eq!(
        flush(&c, &through(&fake), AT).await,
        [Err(no_key.clone()), Err(bad.clone()), Ok(None)]
    );
    assert_eq!(row(&c, 1), (AT, Some(AT), 1, Some(no_key.error)));
    assert_eq!(row(&c, 2), (AT, Some(AT), 1, Some(bad.error)));
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test]
async fn a_channel_test_opens_one_incident_and_closes_it() {
    let fake = fake::pagerduty::start().await;
    let (c, id) = store_on(&fake);
    store::test(&c, id, AT).unwrap().unwrap();
    assert_eq!(
        stored(&c),
        [
            (
                "test".to_owned(),
                r#"{"event_action":"trigger","dedup":"test-1","summary":"[shop] Test notice from Davy","severity":"info"}"#
                    .to_owned()
            ),
            (
                "test".to_owned(),
                r#"{"event_action":"resolve","dedup":"test-1"}"#.to_owned()
            ),
        ]
    );
    assert_eq!(flush(&c, &through(&fake), AT).await, [Ok(None), Ok(None)]);
    let bodies: Vec<String> = fake.seen().into_iter().map(|r| r.body).collect();
    assert_eq!(
        bodies,
        [
            format!(
                r#"{{"routing_key":"{KEY}","event_action":"trigger","dedup_key":"{DEDUP}-test-1","client":"Davy","client_url":"https://davy.example/ui/","payload":{{"summary":"[shop] Test notice from Davy","source":"davy.example","severity":"info"}}}}"#
            ),
            resolve("test-1"),
        ]
    );
}

#[test]
fn a_pagerduty_channel_gets_monitors_rules_and_tests_only() {
    for lane in [
        "monitor.down",
        "monitor.up",
        "rule.fired",
        "rule.resolved",
        "test",
    ] {
        assert!(Kind::PagerDuty.takes(lane), "{lane}");
    }
    for lane in [
        "issue.new",
        "issue.regressed",
        "monitor.expiring",
        "monitor.digest",
        "quota.warn",
        "quota.reached",
        "issue.cap",
        "feedback",
    ] {
        assert!(!Kind::PagerDuty.takes(lane), "{lane}");
        assert!(Kind::Teams.takes(lane), "{lane}");
    }
    let c = memory();
    let id = channel(&c, Some(1), Kind::PagerDuty);
    store::notify(&c, 1, &Notice::IssueNew(issue("TypeError")), AT).unwrap();
    assert!(
        store::room(&c, 1, &Notice::IssueNew(issue("TypeError"))).unwrap(),
        "a channel that does not take a notice has no room to lack"
    );
    assert_eq!(stored(&c), []);
    assert_eq!(
        store::list(&c).unwrap()[0].dropped,
        0,
        "a notice the kind does not take is not dropped: it was never its"
    );
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    assert_eq!(stored(&c).len(), 1, "channel {id}");
}

#[test]
fn a_monitor_notice_goes_to_teams_and_pagerduty_as_to_slack() {
    let c = memory();
    let slack = channel(&c, Some(1), Kind::Slack);
    let teams = channel(&c, Some(1), Kind::Teams);
    let pagerduty = channel(&c, Some(1), Kind::PagerDuty);
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    let channels: Vec<i64> = store::due(&c, AT, &public_url())
        .unwrap()
        .iter()
        .map(|d| d.channel)
        .collect();
    assert_eq!(channels, [slack, teams, pagerduty]);
}

#[test]
fn pausing_a_rule_resolves_its_sent_firings_at_its_pagerduty_targets_only() {
    let c = memory();
    let hook = channel(&c, Some(1), Kind::Webhook);
    let pd = channel(&c, Some(1), Kind::PagerDuty);
    let rule = rules::fixture::rule(
        &c,
        "issue.frequency",
        rules::fixture::frequency(10, "1h"),
        &[hook, pd],
        rules::State::Live,
    );
    for id in [3, 4, 5] {
        rules::fixture::issue(&c, id, "error", AT);
    }
    c.execute(
        "INSERT INTO rule_firings(rule_id,issue_id,opened_at,closed_at,value,outcome) VALUES
           (?1,3,?2,NULL,10,'sent'),(?1,4,?2,NULL,10,'draft'),(?1,5,?2,?2,10,'sent')",
        params![rule, AT],
    )
    .unwrap();
    rules::store::pause(&c, rule, AT + 1).unwrap().unwrap();
    let rows: Vec<(i64, String, String)> = c
        .prepare("SELECT channel_id,type,payload FROM notifications ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        [(
            pd,
            "rule.resolved".to_owned(),
            r#"{"event_action":"resolve","dedup":"firing-1"}"#.to_owned()
        )]
    );
}

#[test]
fn the_targets_and_firings_a_pause_resolves_are_read_through_their_keys() {
    let c = memory();
    let plan = rules::fixture::plan(&c, pagerduty::TARGETS);
    assert!(
        plan.iter()
            .any(|l| l.starts_with("SEARCH t USING PRIMARY KEY (rule_id=?)")),
        "{plan:?}"
    );
    assert!(
        plan.iter()
            .any(|l| l.starts_with("SEARCH ch USING INTEGER PRIMARY KEY (rowid=?)")),
        "{plan:?}"
    );
    let plan = rules::fixture::plan(&c, pagerduty::OPEN_SENT);
    assert!(
        plan.iter().any(|l| l.contains("rule_firings_open")),
        "{plan:?}"
    );
}

#[test]
fn an_unreadable_stored_event_fails_for_good() {
    let key = Secret::load(KEY.to_owned());
    for stored in ["", "{}", r#"{"event_action":"trigger","dedup":"test-1"}"#] {
        assert_eq!(
            pagerduty::event(stored, &key, &public_url()),
            Err(Failed::for_good(
                "the stored PagerDuty event is not readable"
            )),
            "{stored}"
        );
    }
}

#[test]
fn a_region_is_known_only_by_the_url_davy_stores() {
    assert_eq!(Region::of(pagerduty::US), Some(Region::Us));
    assert_eq!(
        Region::of("https://events.eu.pagerduty.com/v2/enqueue"),
        Some(Region::Eu)
    );
    for other in [
        "https://events.pagerduty.com/v2/enqueue/",
        "http://events.pagerduty.com/v2/enqueue",
        "https://127.0.0.1/v2/enqueue",
    ] {
        assert_eq!(Region::of(other), None, "{other}");
    }
}

#[test]
fn a_key_is_32_letters_or_digits_and_no_refusal_shows_it() {
    let parsed = key::parse(format!(" {KEY}\n").as_bytes(), "this file").unwrap();
    assert_eq!(parsed.as_str(), KEY);
    let want = "a PagerDuty integration key has 32 characters";
    let long = format!("{KEY}01234567");
    let dashed = format!("{}-{}", &KEY[..16], &KEY[17..]);
    for (bytes, error) in [
        (b"0123".to_vec(), format!("{want}, and this file has 4")),
        (long.into_bytes(), format!("{want}, and this file has 40")),
        (
            dashed.into_bytes(),
            format!("{want}, each a letter or a digit, and this file has others"),
        ),
        (vec![0xff; 32], format!("{want}, and this file is not text")),
        (
            vec![b'a'; 4097],
            format!("{want}, and this file has more than 4096 bytes"),
        ),
    ] {
        assert_eq!(key::parse(&bytes, "this file").err(), Some(error));
    }
}

#[test]
fn a_channel_lists_its_region_and_its_key_stays_in_the_secret_column() {
    let c = memory();
    for region in [Region::Us, Region::Eu] {
        let to = super::Destination::PagerDuty {
            region,
            key: Secret::load(KEY.to_owned()),
        };
        let added = store::add(&c, None, &to, false, AT).unwrap();
        assert_eq!(added.secret, None, "the key is never given back to print");
    }
    let listed: Vec<String> = store::list(&c).unwrap().into_iter().map(|l| l.to).collect();
    assert_eq!(listed, ["us", "eu"]);
    let rows: Vec<(String, String)> = c
        .prepare("SELECT url,secret FROM channels ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            (pagerduty::US.to_owned(), KEY.to_owned()),
            (pagerduty::EU.to_owned(), KEY.to_owned()),
        ]
    );
}
