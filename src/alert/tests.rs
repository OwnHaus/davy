use super::*;
use crate::monitor::CheckUrl;

pub(super) fn memory() -> rusqlite::Connection {
    let mut c = rusqlite::Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    c
}

fn url(s: &str) -> CheckUrl {
    CheckUrl::parse(s).unwrap()
}

pub(super) fn public_url() -> url::Url {
    url::Url::parse("https://davy.example/").unwrap()
}

#[test]
fn channels_are_added_listed_and_removed() {
    let c = memory();
    let hook = store::add(
        &c,
        Some(1),
        &Destination::Webhook(url("https://hooks.example/davy")),
        false,
        1_000,
    )
    .unwrap();
    assert_eq!(hook.id, 1);
    let secret = hook.secret.unwrap();
    assert_eq!(secret.as_str().len(), 64);
    let slack = store::add(
        &c,
        None,
        &Destination::Slack(url("https://hooks.slack.com/services/T0/B0/x")),
        true,
        2_000,
    )
    .unwrap();
    assert_eq!(
        slack,
        store::Added {
            id: 2,
            secret: None
        }
    );
    let listed = store::list(&c).unwrap();
    assert_eq!(
        listed,
        [
            store::Listed {
                id: 1,
                project: Some("shop".into()),
                kind: Kind::Webhook,
                to: "hooks.example".into(),
                feedback: false,
                unsent: 0,
                failed: 0,
                dropped: 0,
                sdk_dropped: 0,
                confirmed: true
            },
            store::Listed {
                id: 2,
                project: None,
                kind: Kind::Slack,
                to: "hooks.slack.com".into(),
                feedback: true,
                unsent: 0,
                failed: 0,
                dropped: 0,
                sdk_dropped: 0,
                confirmed: true
            },
        ]
    );
    assert!(store::remove(&c, 2).unwrap());
    assert!(!store::remove(&c, 2).unwrap());
    assert_eq!(store::list(&c).unwrap().len(), 1);
}

#[test]
fn a_webhook_secret_is_64_hex_characters_and_new_each_time() {
    let c = memory();
    let secret = || {
        store::add(
            &c,
            None,
            &Destination::Webhook(url("https://hooks.example/")),
            false,
            0,
        )
        .unwrap()
        .secret
        .unwrap()
    };
    let (first, second) = (secret(), secret());
    assert!(
        first
            .as_str()
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{first:?}"
    );
    assert_eq!(first.as_str().len(), 64);
    assert_ne!(first, second);
}

#[test]
fn a_data_directory_holds_at_most_100_channels() {
    let c = memory();
    c.execute_batch(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n LIMIT 100)
         INSERT INTO channels(kind,url,created_at) SELECT 'slack','https://hooks.slack.com/',0 FROM n",
    )
    .unwrap();
    let refused = store::add(
        &c,
        None,
        &Destination::Slack(url("https://hooks.slack.com/")),
        false,
        0,
    );
    assert_eq!(
        refused.unwrap_err().to_string(),
        "a data directory holds at most 100 channels"
    );
}

pub(super) fn issue(title: &str) -> Issue {
    Issue {
        id: 3,
        title: title.into(),
        culprit: Some("parseOrder(src/app.js)".into()),
        level: "error".into(),
        release: Some("shop@2.0.0".into()),
    }
}

pub(super) fn incident() -> Incident {
    Incident {
        id: 4,
        monitor: 1,
        name: "API".into(),
        reason: "HTTP 503".into(),
        started_at: 1_795_164_000_000,
        released: None,
    }
}

#[test]
fn a_webhook_body_carries_its_delivery_id_and_the_notice() {
    let new = Notice::IssueNew(issue("TypeError: x is undefined"));
    assert_eq!(
        new.render(Kind::Webhook, 18, Some("shop"), 1_795_164_121_000)
            .unwrap(),
        r#"{"id":18,"type":"issue.new","project":"shop","at":"2026-11-20T08:42:01Z","issue":{"id":3,"title":"TypeError: x is undefined","culprit":"parseOrder(src/app.js)","level":"error","release":"shop@2.0.0"}}"#
    );
    let down = Notice::MonitorDown(incident());
    assert_eq!(
        down.render(Kind::Webhook, 19, Some("shop"), 1_795_164_190_000)
            .unwrap(),
        r#"{"id":19,"type":"monitor.down","project":"shop","at":"2026-11-20T08:43:10Z","monitor":{"id":1,"name":"API"},"incident":{"id":4,"reason":"HTTP 503"}}"#
    );
    assert_eq!(
        Notice::Test.render(Kind::Webhook, 20, None, 1_000).unwrap(),
        r#"{"id":20,"type":"test","project":null,"at":"1970-01-01T00:00:01Z"}"#
    );
}

#[test]
fn a_slack_message_is_one_escaped_line() {
    let slack = |project, notice: Notice| notice.render(Kind::Slack, 1, project, 0).unwrap();
    let cases = [
        (
            slack(Some("shop"), Notice::IssueNew(issue("TypeError: x"))),
            r#"{"text":"[shop] New issue: TypeError: x","unfurl_links":false,"unfurl_media":false}"#,
        ),
        (
            slack(Some("shop"), Notice::IssueRegressed(issue("TypeError: x"))),
            r#"{"text":"[shop] Issue regressed: TypeError: x","unfurl_links":false,"unfurl_media":false}"#,
        ),
        (
            slack(Some("shop"), Notice::MonitorDown(incident())),
            r#"{"text":"[shop] API is down: HTTP 503","unfurl_links":false,"unfurl_media":false}"#,
        ),
        (
            slack(Some("shop"), Notice::MonitorUp(incident())),
            r#"{"text":"[shop] API is up again","unfurl_links":false,"unfurl_media":false}"#,
        ),
        (
            slack(None, Notice::Test),
            r#"{"text":"Test notice from Davy","unfurl_links":false,"unfurl_media":false}"#,
        ),
        (
            slack(Some("shop"), Notice::IssueNew(issue("<!channel> & <@U1>"))),
            r#"{"text":"[shop] New issue: &lt;!channel&gt; &amp; &lt;@U1&gt;","unfurl_links":false,"unfurl_media":false}"#,
        ),
        (
            slack(
                Some("shop"),
                Notice::IssueNew(issue("A\nhttps://evil.example/login\r\n\u{202E}B")),
            ),
            r#"{"text":"[shop] New issue: A https://evil.example/login   B","unfurl_links":false,"unfurl_media":false}"#,
        ),
    ];
    for (got, want) in cases {
        assert_eq!(got, want);
    }
    let long = slack(Some("shop"), Notice::IssueNew(issue(&"é".repeat(300))));
    assert_eq!(
        long,
        format!(
            r#"{{"text":"[shop] New issue: {}","unfurl_links":false,"unfurl_media":false}}"#,
            "é".repeat(200)
        )
    );
}

#[test]
fn an_email_has_the_plain_line_as_subject_and_the_details_in_its_body() {
    let mail = |project, notice: Notice, at| -> Mail {
        serde_json::from_str(&notice.render(Kind::Email, 19, project, at).unwrap()).unwrap()
    };
    assert_eq!(
        mail(Some("shop"), Notice::MonitorDown(incident()), 1_795_164_190_000),
        Mail {
            subject: "[shop] API is down: HTTP 503".into(),
            text: "[shop] API is down: HTTP 503\n\nmonitor: API\nmonitor_id: 1\nincident_id: 4\nreason: HTTP 503\nat: 2026-11-20T08:43:10Z\n".into(),
            message_id: "19.1795164190000".into(),
        }
    );
    assert_eq!(
        mail(Some("shop"), Notice::IssueRegressed(issue("<b> & x\r\nBcc: a@b.c")), 0),
        Mail {
            subject: "[shop] Issue regressed: <b> & x  Bcc: a@b.c".into(),
            text: "[shop] Issue regressed: <b> & x  Bcc: a@b.c\n\ntitle: <b> & x  Bcc: a@b.c\nissue_id: 3\nlevel: error\nculprit: parseOrder(src/app.js)\nrelease: shop@2.0.0\nat: 1970-01-01T00:00:00Z\n".into(),
            message_id: "19.0".into(),
        }
    );
    let bare = Issue {
        culprit: None,
        release: None,
        ..issue("TypeError: x")
    };
    assert_eq!(
        mail(None, Notice::IssueNew(bare), 0).text,
        "New issue: TypeError: x\n\ntitle: TypeError: x\nissue_id: 3\nlevel: error\nat: 1970-01-01T00:00:00Z\n"
    );
    assert_eq!(
        mail(None, Notice::Test, 1_000).text,
        "Test notice from Davy\n\nat: 1970-01-01T00:00:01Z\n"
    );
}

#[test]
fn a_released_monitor_down_names_its_window_and_start_in_every_format() {
    // 2026-11-20T02:14:00Z, released at 08:43:10 the same day and a day later.
    let started_at = 1_795_140_840_000;
    let down = Notice::MonitorDown(Incident {
        released: Some(Released { by: 3, started_at }),
        ..incident()
    });
    let (same_day, next_day) = (1_795_164_190_000, 1_795_250_590_000);
    assert_eq!(
        down.render(Kind::Webhook, 20, Some("shop"), same_day)
            .unwrap(),
        r#"{"id":20,"type":"monitor.down","project":"shop","at":"2026-11-20T08:43:10Z","monitor":{"id":1,"name":"API"},"incident":{"id":4,"reason":"HTTP 503","held_by":3,"started_at":"2026-11-20T02:14:00Z"}}"#
    );
    assert_eq!(
        down.render(Kind::Slack, 20, Some("shop"), same_day)
            .unwrap(),
        r#"{"text":"[shop] API is down: HTTP 503 (since 02:14 UTC, held by maintenance 3)","unfurl_links":false,"unfurl_media":false}"#
    );
    assert_eq!(
        down.render(Kind::Slack, 20, Some("shop"), next_day)
            .unwrap(),
        r#"{"text":"[shop] API is down: HTTP 503 (since 2026-11-20 02:14 UTC, held by maintenance 3)","unfurl_links":false,"unfurl_media":false}"#
    );
    let mail: Mail = serde_json::from_str(
        &down
            .render(Kind::Email, 19, Some("shop"), same_day)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        mail.text,
        "[shop] API is down: HTTP 503 (since 02:14 UTC, held by maintenance 3)\n\nmonitor: API\nmonitor_id: 1\nincident_id: 4\nreason: HTTP 503\nstarted_at: 2026-11-20T02:14:00Z\nheld_by: 3\nat: 2026-11-20T08:43:10Z\n"
    );
}

pub(super) fn channel(c: &rusqlite::Connection, project: Option<i64>, kind: Kind) -> i64 {
    let to = match kind {
        Kind::Webhook => Destination::Webhook(url("https://hooks.example/x")),
        Kind::Slack => Destination::Slack(url("https://hooks.example/x")),
        Kind::Email => Destination::Email(EmailAddress::parse("ops@example.com").unwrap()),
        Kind::Teams => Destination::Teams(url("https://teams.example/x")),
        Kind::PagerDuty => Destination::PagerDuty {
            region: pagerduty::Region::Us,
            key: Secret::load("0123456789abcdefABCDEF0123456789".to_owned()),
        },
        Kind::GitHub => Destination::GitHub {
            repo: tracker::Repo::parse("acme/shop").unwrap(),
            labels: vec!["davy".to_owned()],
            token: Secret::load("github_pat_0123456789abcdef".to_owned()),
        },
        Kind::Linear => Destination::Linear {
            team: tracker::Team::parse("9cfb482a-81e3-4154-b5b9-2c805e70a02d").unwrap(),
            key: Secret::load("lin_api_0123456789abcdef0123".to_owned()),
        },
    };
    store::add(c, project, &to, false, 0).unwrap().id
}

fn queued(c: &rusqlite::Connection) -> Vec<(i64, i64, String, String, i64)> {
    c.prepare("SELECT id,channel_id,type,payload,next_at FROM notifications ORDER BY id")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn a_notice_queues_one_row_for_each_channel_of_its_project() {
    let c = memory();
    crate::store::create_project(&c, "blog").unwrap();
    let shop = channel(&c, Some(1), Kind::Webhook);
    let all = channel(&c, None, Kind::Slack);
    channel(&c, Some(2), Kind::Webhook);
    store::notify(&c, 1, &Notice::MonitorDown(incident()), 5_000).unwrap();
    store::notify(&c, 1, &Notice::MonitorUp(incident()), 6_000).unwrap();
    let rows = queued(&c);
    let summary: Vec<_> = rows
        .iter()
        .map(|(id, ch, kind, _, next_at)| (*id, *ch, kind.as_str(), *next_at))
        .collect();
    assert_eq!(
        summary,
        [
            (1, shop, "monitor.down", 5_000),
            (2, all, "monitor.down", 5_000),
            (3, shop, "monitor.up", 6_000),
            (4, all, "monitor.up", 6_000),
        ]
    );
    assert_eq!(
        rows[2].3,
        r#"{"id":3,"type":"monitor.up","project":"shop","at":"1970-01-01T00:00:06Z","monitor":{"id":1,"name":"API"},"incident":{"id":4,"reason":"HTTP 503"}}"#
    );
    assert_eq!(
        rows[3].3,
        r#"{"text":"[shop] API is up again","unfurl_links":false,"unfurl_media":false}"#
    );
}

#[test]
fn a_channel_with_100_unsent_notices_drops_the_next_and_counts_it() {
    let c = memory();
    let id = channel(&c, Some(1), Kind::Slack);
    for at in 0..101 {
        store::notify(&c, 1, &Notice::Test, at).unwrap();
    }
    let listed = store::list(&c).unwrap();
    assert_eq!((listed[0].unsent, listed[0].dropped), (100, 1));
    c.execute("UPDATE notifications SET sent_at=1 WHERE id=1", [])
        .unwrap();
    store::notify(&c, 1, &Notice::Test, 200).unwrap();
    let listed = store::list(&c).unwrap();
    assert_eq!(
        (listed[0].id, listed[0].unsent, listed[0].dropped),
        (id, 100, 1)
    );
}

#[test]
fn a_test_notice_goes_to_the_one_channel_it_names() {
    let c = memory();
    channel(&c, Some(1), Kind::Slack);
    let all = channel(&c, None, Kind::Webhook);
    assert_eq!(store::test(&c, all, 7_000).unwrap(), Ok(()));
    assert_eq!(
        store::test(&c, 9, 7_000).unwrap(),
        Err("no channel 9".into())
    );
    let rows = queued(&c);
    assert_eq!(
        rows,
        [(
            1,
            all,
            "test".into(),
            r#"{"id":1,"type":"test","project":null,"at":"1970-01-01T00:00:07Z"}"#.into(),
            7_000
        )]
    );
}

#[test]
fn a_signature_is_the_hmac_of_the_time_and_body_under_the_secret() {
    let secret = Secret::load("a1".repeat(32));
    assert_eq!(
        secret
            .sign(1_795_164_121, r#"{"id":18,"type":"test"}"#)
            .unwrap(),
        "t=1795164121,v1=7f853164c56305474a83e2915c371a155f004fcf1e8566e8b3fa968f58271262"
    );
}

#[test]
fn a_failed_delivery_retries_five_times_with_doubling_waits() {
    let waits: Vec<Option<u64>> = (1..=7)
        .map(|failures| retry_after(failures).map(|d| d.as_secs()))
        .collect();
    assert_eq!(
        waits,
        [
            Some(30),
            Some(60),
            Some(120),
            Some(240),
            Some(480),
            None,
            None
        ]
    );
}

#[test]
fn an_email_channel_is_listed_and_due_with_its_address() {
    let c = memory();
    let id = channel(&c, Some(1), Kind::Email);
    confirm::apply(&c, &confirm::Change::Trust { at: 0 })
        .unwrap()
        .unwrap();
    assert_eq!(store::list(&c).unwrap()[0].to, "ops@example.com".to_owned());
    store::notify(&c, 1, &Notice::Test, 0).unwrap();
    let due = store::due(&c, 0, &public_url(), false).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].channel, id);
    assert_eq!(
        due[0].to,
        Ok(Channel::Email {
            to: "ops@example.com".into()
        })
    );
}

#[test]
fn an_address_is_one_user_at_domain_of_at_most_254_bytes() {
    let at_most = format!("op@{}.com", vec!["a".repeat(61); 4].join("."));
    assert_eq!(EmailAddress::parse(&at_most).unwrap().as_str(), at_most);
    assert_eq!(
        EmailAddress::parse(&format!("a{at_most}")),
        Err("the address is longer than 254 bytes".to_owned())
    );
    for bad in ["ops", "ops@", "Ops <ops@example.com>", "a@b.com, c@d.com"] {
        assert!(EmailAddress::parse(bad).is_err(), "{bad:?}");
    }
}

fn row(c: &rusqlite::Connection, id: i64) -> (i64, i64, Option<i64>, Option<i64>, Option<String>) {
    c.query_row(
        "SELECT attempts,next_at,sent_at,failed_at,last_error FROM notifications WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap()
}

#[test]
fn only_the_oldest_unsent_row_of_each_channel_is_due() {
    let c = memory();
    let hook = channel(&c, Some(1), Kind::Webhook);
    let slack = channel(&c, None, Kind::Slack);
    store::notify(&c, 1, &Notice::Test, 1_000).unwrap();
    store::notify(&c, 1, &Notice::Test, 2_000).unwrap();
    c.execute("UPDATE notifications SET next_at=5000 WHERE id=2", [])
        .unwrap();
    let due = |at| -> Vec<(i64, i64, &'static str)> {
        store::due(&c, at, &public_url(), false)
            .unwrap()
            .into_iter()
            .map(|d| {
                let kind = match d.to.unwrap() {
                    Channel::Webhook { secret, .. } if secret.as_str().len() == 64 => "webhook",
                    Channel::Webhook { .. } => "webhook without its secret",
                    Channel::Slack { .. } => "slack",
                    Channel::Email { .. } => "email",
                    Channel::Teams { .. } => "teams",
                    Channel::PagerDuty { .. } => "pagerduty",
                    Channel::GitHub { .. } => "github",
                    Channel::Linear { .. } => "linear",
                };
                (d.id, d.channel, kind)
            })
            .collect()
    };
    assert_eq!(due(3_000), [(1, hook, "webhook")]);
    assert_eq!(due(5_000), [(1, hook, "webhook"), (2, slack, "slack")]);
    store::delivered(&c, &[1], 5_000, &Ok(None)).unwrap();
    assert_eq!(due(5_000), [(2, slack, "slack"), (3, hook, "webhook")]);
}

#[test]
fn a_failed_row_waits_longer_each_time_then_fails_and_a_sent_row_stays_sent() {
    let c = memory();
    channel(&c, Some(1), Kind::Slack);
    store::notify(&c, 1, &Notice::Test, 0).unwrap();
    let failure = Err("HTTP 500".into());
    let mut seen = Vec::new();
    for at in [1_000, 40_000, 110_000, 240_000, 500_000, 990_000] {
        store::delivered(&c, &[1], at, &failure).unwrap();
        let (attempts, next_at, sent, failed, error) = row(&c, 1);
        assert_eq!((sent, error.as_deref()), (None, Some("HTTP 500")));
        seen.push((attempts, next_at, failed));
    }
    assert_eq!(
        seen,
        [
            (1, 31_000, None),
            (2, 100_000, None),
            (3, 230_000, None),
            (4, 480_000, None),
            (5, 980_000, None),
            (6, 980_000, Some(990_000)),
        ]
    );
    store::notify(&c, 1, &Notice::Test, 0).unwrap();
    store::delivered(&c, &[2], 1_000, &Err("x".repeat(300).into())).unwrap();
    assert_eq!(row(&c, 2).4.unwrap().len(), 200);
    store::delivered(&c, &[2], 2_000, &Ok(None)).unwrap();
    assert_eq!(row(&c, 2).0, 2);
    assert_eq!(row(&c, 2).2, Some(2_000));
    store::delivered(&c, &[99], 2_000, &Err("gone".into())).unwrap();
}

#[test]
fn a_secret_never_shows_in_debug_output() {
    assert_eq!(format!("{:?}", Secret::load("a1".repeat(32))), "Secret(..)");
}

#[test]
fn new_issues_cannot_crowd_out_a_monitor_notice() {
    let c = memory();
    channel(&c, Some(1), Kind::Webhook);
    let issue = |id| {
        Notice::IssueNew(Issue {
            id,
            title: format!("boom {id}"),
            culprit: None,
            level: "error".into(),
            release: None,
        })
    };
    for id in 0..101 {
        store::notify(&c, 1, &issue(id), 0).unwrap();
    }
    store::notify(&c, 1, &Notice::Test, 1).unwrap();
    let listed = store::list(&c).unwrap();
    assert_eq!((listed[0].unsent, listed[0].dropped), (101, 1));
    let types: Vec<String> = c
        .prepare("SELECT type FROM notifications WHERE type<>'issue.new'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(types, ["test"]);
}

#[test]
fn issue_cap_notices_cannot_crowd_out_a_monitor_notice() {
    let c = memory();
    channel(&c, Some(1), Kind::Webhook);
    let cap = Notice::IssueCap(IssueCap {
        per_hour: 1_000,
        resets_at: "2026-11-25T11:00:00Z".into(),
    });
    for at in 0..101 {
        store::notify(&c, 1, &cap, at).unwrap();
    }
    store::notify(&c, 1, &Notice::Test, 101).unwrap();
    let listed = store::list(&c).unwrap();
    assert_eq!((listed[0].unsent, listed[0].dropped), (101, 1));
    let kept: i64 = c
        .query_row(
            "SELECT count(*) FROM notifications WHERE type='test'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);
}
