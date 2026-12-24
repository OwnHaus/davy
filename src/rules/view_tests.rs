use super::*;
use crate::rules::{Condition, words};
use serde_json::json;

/// 2026-12-18T10:32:00Z.
const OPENED: i64 = 1_797_589_920_000;

fn condition(kind: &str, v: serde_json::Value) -> Condition {
    Condition::parse(kind, serde_json::from_value(v).unwrap()).unwrap()
}

/// The deliveries of the firing in the example: both sent.
fn sent_to_slack_and_linear() -> Vec<Delivery> {
    vec![
        Delivery {
            channel: 3,
            kind: "slack",
            state: Delivered::Sent,
            attempts: 1,
            last_error: None,
        },
        Delivery {
            channel: 7,
            kind: "linear",
            state: Delivered::Sent,
            attempts: 1,
            last_error: None,
        },
    ]
}

#[test]
fn the_answer_of_rules_reads_as_the_design_shows_it() {
    let frequency = condition(
        "issue.frequency",
        json!({"threshold": 100, "window": "10m", "level": "error"}),
    );
    let detail = RuleDetail {
        rule: RuleView {
            id: 7,
            project: "shop".into(),
            name: "checkout flood".into(),
            state: State::Live,
            kind: frequency.kind(),
            condition: frequency.params(),
            in_words: words::of(&frequency),
            severity: Severity::Error,
            max_per_hour: 20,
            targets: vec![
                Target {
                    channel: 3,
                    kind: "slack",
                },
                Target {
                    channel: 7,
                    kind: "linear",
                },
            ],
            by: "davy CLI".into(),
            expires_at: None,
            open: 1,
            fired_24h: 2,
            suppressed_24h: 0,
            last_fired: Some(rfc3339_ms(OPENED)),
            evaluated_at: Some(rfc3339_ms(OPENED + 9 * 60_000)),
            cut: None,
            capped: None,
        },
        firings: vec![FiringView {
            id: 812,
            opened_at: rfc3339_ms(OPENED),
            closed_at: None,
            outcome: Outcome::Sent,
            value: 100,
            issue: Some(IssueRef {
                id: 91,
                title: "TypeError: cart is undefined".into(),
            }),
            read: Read::of(&frequency, OPENED),
            deliveries: sent_to_slack_and_linear(),
            link: Some("https://linear.app/acme/issue/ENG-482".into()),
        }],
        firings_shown: 20,
    };
    assert_eq!(
        serde_json::to_value(&detail).unwrap(),
        json!({"id": 7, "project": "shop", "name": "checkout flood", "state": "live", "kind": "issue.frequency",
         "condition": {"threshold": 100, "window": "10m", "level": "error"},
         "in_words": "one issue of level error or above has at least 100 events within 10 min",
         "severity": "error", "max_per_hour": 20, "targets": [{"channel": 3, "kind": "slack"}, {"channel": 7, "kind": "linear"}],
         "by": "davy CLI", "open": 1, "fired_24h": 2, "suppressed_24h": 0, "last_fired": "2026-12-18T10:32:00Z",
         "evaluated_at": "2026-12-18T10:41:00Z",
         "firings": [{"id": 812, "opened_at": "2026-12-18T10:32:00Z", "outcome": "sent", "value": 100,
           "issue": {"id": 91, "title": "TypeError: cart is undefined"},
           "read": {"since": "2026-12-18T10:22:00Z", "until": "2026-12-18T10:32:00Z"},
           "deliveries": [{"channel": 3, "kind": "slack", "state": "sent", "attempts": 1},
                          {"channel": 7, "kind": "linear", "state": "sent", "attempts": 1}],
           "link": "https://linear.app/acme/issue/ENG-482"}],
         "firings_shown": 20})
    );
}

#[test]
fn a_draft_shows_who_made_it_and_its_expiry() {
    let new = condition("issue.new", json!({"level": "fatal"}));
    let view = RuleView {
        id: 8,
        project: "shop".into(),
        name: "fatal".into(),
        state: State::Draft,
        kind: new.kind(),
        condition: new.params(),
        in_words: words::of(&new),
        severity: Severity::Critical,
        max_per_hour: 20,
        targets: vec![],
        by: "token ci-agent".into(),
        expires_at: Some("2027-01-01T10:32:00Z".into()),
        open: 0,
        fired_24h: 0,
        suppressed_24h: 0,
        last_fired: None,
        evaluated_at: None,
        cut: None,
        capped: None,
    };
    assert_eq!(
        serde_json::to_value(&view).unwrap(),
        json!({"id": 8, "project": "shop", "name": "fatal", "state": "draft", "kind": "issue.new",
         "condition": {"level": "fatal"}, "in_words": "a new issue opens with an event of level fatal",
         "severity": "critical", "max_per_hour": 20, "targets": [], "by": "token ci-agent",
         "expires_at": "2027-01-01T10:32:00Z", "open": 0, "fired_24h": 0, "suppressed_24h": 0})
    );
}

#[test]
fn a_live_rule_shows_why_it_did_not_fire() {
    let frequency = condition(
        "issue.frequency",
        json!({"threshold": 5, "window": "1h", "level": "warning"}),
    );
    let view = RuleView {
        id: 9,
        project: "shop".into(),
        name: "warnings".into(),
        state: State::Live,
        kind: frequency.kind(),
        condition: frequency.params(),
        in_words: words::of(&frequency),
        severity: Severity::Warning,
        max_per_hour: 1,
        targets: vec![Target {
            channel: 3,
            kind: "slack",
        }],
        by: "davy CLI".into(),
        expires_at: None,
        open: 1,
        fired_24h: 1,
        suppressed_24h: 3,
        last_fired: Some("2026-12-18T09:02:00Z".into()),
        evaluated_at: Some("2026-12-18T10:31:00Z".into()),
        cut: Some("2026-12-18T10:32:00Z".into()),
        capped: Some("2026-12-18T10:31:00Z".into()),
    };
    assert_eq!(
        serde_json::to_value(&view).unwrap(),
        json!({"id": 9, "project": "shop", "name": "warnings", "state": "live", "kind": "issue.frequency",
         "condition": {"threshold": 5, "window": "1h", "level": "warning"},
         "in_words": "one issue of level warning or above has at least 5 events within 1 h",
         "severity": "warning", "max_per_hour": 1, "targets": [{"channel": 3, "kind": "slack"}],
         "by": "davy CLI", "open": 1, "fired_24h": 1, "suppressed_24h": 3,
         "last_fired": "2026-12-18T09:02:00Z", "evaluated_at": "2026-12-18T10:31:00Z",
         "cut": "2026-12-18T10:32:00Z", "capped": "2026-12-18T10:31:00Z"})
    );
}

#[test]
fn a_firing_decided_with_its_event_was_read_at_one_instant() {
    let regressed = condition("issue.regressed", json!({}));
    assert_eq!(
        Read::of(&regressed, OPENED),
        Read {
            since: "2026-12-18T10:32:00Z".into(),
            until: "2026-12-18T10:32:00Z".into(),
        }
    );
    let logs = condition("log.count", json!({"threshold": 50, "window": "1h"}));
    assert_eq!(
        Read::of(&logs, OPENED),
        Read {
            since: "2026-12-18T09:32:00Z".into(),
            until: "2026-12-18T10:32:00Z".into(),
        }
    );
}

#[test]
fn delivery_states_are_named_in_lowercase() {
    assert_eq!(
        serde_json::to_value(Delivered::Sent).unwrap(),
        json!("sent")
    );
    assert_eq!(
        serde_json::to_value(Delivered::Waiting).unwrap(),
        json!("waiting")
    );
    assert_eq!(
        serde_json::to_value(Delivered::Failed).unwrap(),
        json!("failed")
    );
}

#[test]
fn a_failed_delivery_says_why() {
    let delivery = Delivery {
        channel: 5,
        kind: "pagerduty",
        state: Delivered::Failed,
        attempts: 5,
        last_error: Some("pagerduty answered 400".into()),
    };
    assert_eq!(
        serde_json::to_value(&delivery).unwrap(),
        json!({"channel": 5, "kind": "pagerduty", "state": "failed", "attempts": 5,
         "last_error": "pagerduty answered 400"})
    );
}
