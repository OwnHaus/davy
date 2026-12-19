//! The bodies of `monitor.expiring`: the webhook's fields, the Slack line
//! and the e-mail, with the days left counted from when it was queued.

use super::{Expiring, Kind, Mail, Notice, What};

/// 2026-12-09T09:00:00Z.
const AT: i64 = 1_796_806_800_000;
/// 2026-12-22T23:59:59Z.
const NOT_AFTER: i64 = 1_797_983_999_000;
const DAY: i64 = 86_400_000;

fn expiring(subject: &str, expires_at: i64) -> Notice {
    Notice::MonitorExpiring(Expiring {
        monitor: 4,
        name: "API".into(),
        what: What::Certificate,
        subject: subject.into(),
        expires_at,
    })
}

fn slack(notice: &Notice, at: i64) -> String {
    notice.render(Kind::Slack, 31, Some("shop"), at).unwrap()
}

#[test]
fn the_webhook_body_names_the_monitor_and_the_host_it_checks() {
    let notice = expiring("api.example.com:443", NOT_AFTER);
    assert_eq!(
        notice.render(Kind::Webhook, 31, Some("shop"), AT).unwrap(),
        r#"{"id":31,"type":"monitor.expiring","project":"shop","at":"2026-12-09T09:00:00Z","monitor":{"id":4,"name":"API"},"expiring":{"what":"certificate","name":"api.example.com:443","expires_at":"2026-12-22T23:59:59Z","days_left":13}}"#
    );
}

#[test]
fn the_slack_line_leaves_out_port_443_and_keeps_another() {
    assert_eq!(
        slack(&expiring("api.example.com:443", NOT_AFTER), AT),
        r#"{"text":"[shop] API: certificate for api.example.com expires in 13 days (2026-12-22)","unfurl_links":false,"unfurl_media":false}"#
    );
    assert_eq!(
        slack(&expiring("api.example.com:8443", NOT_AFTER), AT),
        r#"{"text":"[shop] API: certificate for api.example.com:8443 expires in 13 days (2026-12-22)","unfurl_links":false,"unfurl_media":false}"#
    );
}

#[test]
fn the_email_has_the_line_as_subject_and_the_dates_in_its_body() {
    let mail: Mail = serde_json::from_str(
        &expiring("api.example.com:443", NOT_AFTER)
            .render(Kind::Email, 31, Some("shop"), AT)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        mail,
        Mail {
            subject: "[shop] API: certificate for api.example.com expires in 13 days (2026-12-22)".into(),
            text: "[shop] API: certificate for api.example.com expires in 13 days (2026-12-22)\n\nmonitor: API\nmonitor_id: 4\nwhat: certificate\nname: api.example.com:443\nexpires_at: 2026-12-22T23:59:59Z\ndays_left: 13\nat: 2026-12-09T09:00:00Z\n".into(),
            message_id: "31.1796806800000".into(),
        }
    );
}

#[test]
fn the_days_left_count_whole_days_and_say_when_it_is_past() {
    let text = |at: i64| -> String {
        let body: serde_json::Value =
            serde_json::from_str(&slack(&expiring("a.example:443", NOT_AFTER), at)).unwrap();
        body["text"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        [
            text(NOT_AFTER - 2 * DAY),
            text(NOT_AFTER - DAY - 1),
            text(NOT_AFTER - DAY),
            text(NOT_AFTER - DAY + 1),
            text(NOT_AFTER),
            text(NOT_AFTER + DAY - 1),
            text(NOT_AFTER + DAY),
            text(NOT_AFTER + 3 * DAY),
        ],
        [
            "[shop] API: certificate for a.example expires in 2 days (2026-12-22)",
            "[shop] API: certificate for a.example expires in 1 day (2026-12-22)",
            "[shop] API: certificate for a.example expires in 1 day (2026-12-22)",
            "[shop] API: certificate for a.example expires within a day (2026-12-22)",
            "[shop] API: certificate for a.example expired less than a day ago (2026-12-22)",
            "[shop] API: certificate for a.example expired less than a day ago (2026-12-22)",
            "[shop] API: certificate for a.example expired 1 day ago (2026-12-22)",
            "[shop] API: certificate for a.example expired 3 days ago (2026-12-22)",
        ]
    );
    let webhook = |at| -> serde_json::Value {
        let body = expiring("a.example:443", NOT_AFTER).render(Kind::Webhook, 1, None, at);
        serde_json::from_str::<serde_json::Value>(&body.unwrap()).unwrap()["expiring"]["days_left"]
            .clone()
    };
    assert_eq!(
        [
            webhook(NOT_AFTER - DAY),
            webhook(NOT_AFTER - 1),
            webhook(NOT_AFTER),
            webhook(NOT_AFTER + 1),
            webhook(NOT_AFTER + DAY),
            webhook(NOT_AFTER + DAY + 1),
        ],
        [1, 0, 0, -1, -1, -2].map(|n| serde_json::json!(n))
    );
}

#[test]
fn a_domain_notice_adds_the_auto_renew_hint_to_slack_and_e_mail_only() {
    let notice = Notice::MonitorExpiring(Expiring {
        monitor: 4,
        name: "API".into(),
        what: What::Domain,
        subject: "example.com".into(),
        expires_at: NOT_AFTER,
    });
    let line = "[shop] API: domain example.com expires in 13 days (2026-12-22)";
    let hint =
        "check the registrar's auto-renew, as many renew a domain only on the day it expires";
    let body: serde_json::Value = serde_json::from_str(&slack(&notice, AT)).unwrap();
    assert_eq!(body["text"], format!("{line}\n{hint}"));
    let mail: Mail =
        serde_json::from_str(&notice.render(Kind::Email, 31, Some("shop"), AT).unwrap()).unwrap();
    assert_eq!(mail.subject, line);
    assert!(
        mail.text
            .contains(&format!("days_left: 13\nrenewal: {hint}\nat: ")),
        "{}",
        mail.text
    );
    // The webhook body stays as `docs/design.md` gives it.
    assert_eq!(
        notice.render(Kind::Webhook, 31, Some("shop"), AT).unwrap(),
        r#"{"id":31,"type":"monitor.expiring","project":"shop","at":"2026-12-09T09:00:00Z","monitor":{"id":4,"name":"API"},"expiring":{"what":"domain","name":"example.com","expires_at":"2026-12-22T23:59:59Z","days_left":13}}"#
    );
}

/// A store with project 1 and one webhook of it, filled with `n` unsent
/// rows of `kind`.
fn outbox(kind: &str, n: i64) -> rusqlite::Connection {
    let mut c = rusqlite::Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let hook = super::Destination::Webhook(
        crate::monitor::CheckUrl::parse("https://hooks.example/x").unwrap(),
    );
    super::store::add(&c, Some(1), &hook, false, 0).unwrap();
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?2)
         INSERT INTO notifications(channel_id,type,payload,created_at,next_at) SELECT 1,?1,'',0,0 FROM n",
        rusqlite::params![kind, n],
    )
    .unwrap();
    c
}

fn down() -> Notice {
    Notice::MonitorDown(super::Incident {
        id: 1,
        monitor: 1,
        name: "API".into(),
        reason: "HTTP 503".into(),
        started_at: 1_795_164_000_000,
        released: None,
    })
}

/// The unsent rows of the channel and its `dropped`.
fn waiting(c: &rusqlite::Connection) -> (i64, i64) {
    let listed = &super::store::list(c).unwrap()[0];
    (listed.unsent, listed.dropped)
}

#[test]
fn a_full_class_of_expiry_warnings_leaves_room_for_a_down_alert() {
    let c = outbox("monitor.expiring", 100);
    let warning = expiring("api.example.com:443", NOT_AFTER);
    assert!(!super::store::room(&c, 1, &warning).unwrap());
    assert!(super::store::room(&c, 1, &down()).unwrap());
    super::store::notify(&c, 1, &down(), AT).unwrap();
    assert_eq!(waiting(&c), (101, 0));
}

#[test]
fn a_full_class_of_down_alerts_leaves_room_for_an_expiry_warning() {
    let c = outbox("monitor.down", 100);
    let warning = expiring("api.example.com:443", NOT_AFTER);
    assert!(super::store::room(&c, 1, &warning).unwrap());
    assert!(!super::store::room(&c, 1, &down()).unwrap());
}

#[test]
fn a_down_alert_goes_out_before_the_expiry_warnings_queued_ahead_of_it() {
    let c = outbox("monitor.expiring", 3);
    super::store::notify(&c, 1, &down(), AT).unwrap();
    let public = url::Url::parse("https://davy.example/").unwrap();
    let due = super::store::due(&c, AT, &public, false).unwrap();
    assert_eq!(due.iter().map(|d| d.id).collect::<Vec<_>>(), [4]);
}

#[test]
fn feedback_counts_the_expiry_warnings_among_the_rows_it_waits_behind() {
    let c = outbox("monitor.expiring", 100);
    c.execute("UPDATE channels SET feedback=1", []).unwrap();
    let feedback = crate::feedback::Feedback::new(None, "sql".into(), "slow".into(), None).unwrap();
    crate::feedback::add(&c, &feedback, AT).unwrap();
    assert_eq!(waiting(&c), (100, 1));
}
