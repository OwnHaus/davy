use super::{
    Kind, Notice,
    fired::{Fired, Firing, Rule, Subject},
    tests::issue,
};
use crate::rules::{Severity, condition::Measure};

/// Rule 7 fired for issue 3 at 2026-11-20T08:42:01Z with firing 812.
pub(super) fn fired(title: &str, regressed: bool) -> Notice {
    Notice::RuleFired(Box::new(Fired {
        rule: Rule {
            id: 7,
            name: "checkout errors".into(),
            kind: if regressed {
                "issue.regressed"
            } else {
                "issue.new"
            },
            severity: Severity::Critical,
            query: None,
        },
        firing: Firing::instant(812, 1_795_164_121_000),
        subject: if regressed {
            Subject::Regressed(issue(title))
        } else {
            Subject::New(issue(title))
        },
        link: "https://davy.example/ui/issues/3".into(),
    }))
}

/// Rule 7 on the spans of `shop`, fired at 2026-11-20T08:42:01Z for a
/// `measure` of `value` in 10 minutes.
pub(super) fn spans(measure: Measure, (value, threshold): (i64, u32)) -> Notice {
    Notice::RuleFired(Box::new(Fired {
        rule: Rule {
            id: 7,
            name: "slow cart".into(),
            kind: if measure == Measure::Latency {
                "span.latency"
            } else {
                "span.error_rate"
            },
            severity: Severity::Error,
            query: Some("segment:true".into()),
        },
        firing: Firing::counted(812, (value, threshold, 10), 1_795_164_121_000, None),
        subject: Subject::Spans(measure),
        link: "https://davy.example/ui/rules/7".into(),
    }))
}

fn render(notice: &Notice, kind: Kind) -> String {
    notice
        .render(kind, 18, Some("shop"), 1_795_164_121_000)
        .unwrap()
}

#[test]
fn a_rule_notice_on_a_new_issue_renders_for_each_kind_of_channel() {
    let new = fired("TypeError: x is undefined", false);
    assert_eq!(
        render(&new, Kind::Webhook),
        r#"{"id":18,"type":"rule.fired","project":"shop","at":"2026-11-20T08:42:01Z","issue":{"id":3,"title":"TypeError: x is undefined","culprit":"parseOrder(src/app.js)","level":"error","release":"shop@2.0.0"},"rule":{"id":7,"name":"checkout errors","kind":"issue.new","severity":"critical"},"firing":{"id":812,"value":1,"opened_at":"2026-11-20T08:42:01Z","closed_at":"2026-11-20T08:42:01Z"},"link":"https://davy.example/ui/issues/3"}"#
    );
    assert_eq!(
        render(&new, Kind::Slack),
        r#"{"text":"shop: \"checkout errors\" fired: new issue 3 \"TypeError: x is undefined\"\nseverity critical, https://davy.example/ui/issues/3","unfurl_links":false,"unfurl_media":false}"#
    );
    assert_eq!(
        render(&new, Kind::Email),
        r#"{"subject":"shop: \"checkout errors\" fired: new issue 3 \"TypeError: x is undefined\"","text":"shop: \"checkout errors\" fired: new issue 3 \"TypeError: x is undefined\"\n\nrule: checkout errors\nrule_id: 7\nseverity: critical\nfiring_id: 812\ntitle: TypeError: x is undefined\nissue_id: 3\nlevel: error\nculprit: parseOrder(src/app.js)\nrelease: shop@2.0.0\nlink: https://davy.example/ui/issues/3\nat: 2026-11-20T08:42:01Z\n","message_id":"18.1795164121000"}"#
    );
}

#[test]
fn a_rule_notice_on_a_regressed_issue_renders_for_each_kind_of_channel() {
    let back = fired("TypeError: x is undefined", true);
    assert_eq!(
        render(&back, Kind::Webhook),
        r#"{"id":18,"type":"rule.fired","project":"shop","at":"2026-11-20T08:42:01Z","issue":{"id":3,"title":"TypeError: x is undefined","culprit":"parseOrder(src/app.js)","level":"error","release":"shop@2.0.0"},"rule":{"id":7,"name":"checkout errors","kind":"issue.regressed","severity":"critical"},"firing":{"id":812,"value":1,"opened_at":"2026-11-20T08:42:01Z","closed_at":"2026-11-20T08:42:01Z"},"link":"https://davy.example/ui/issues/3"}"#
    );
    assert_eq!(
        render(&back, Kind::Slack),
        r#"{"text":"shop: \"checkout errors\" fired: issue 3 \"TypeError: x is undefined\" regressed\nseverity critical, https://davy.example/ui/issues/3","unfurl_links":false,"unfurl_media":false}"#
    );
    assert_eq!(
        render(&back, Kind::Email),
        r#"{"subject":"shop: \"checkout errors\" fired: issue 3 \"TypeError: x is undefined\" regressed","text":"shop: \"checkout errors\" fired: issue 3 \"TypeError: x is undefined\" regressed\n\nrule: checkout errors\nrule_id: 7\nseverity: critical\nfiring_id: 812\ntitle: TypeError: x is undefined\nissue_id: 3\nlevel: error\nculprit: parseOrder(src/app.js)\nrelease: shop@2.0.0\nlink: https://davy.example/ui/issues/3\nat: 2026-11-20T08:42:01Z\n","message_id":"18.1795164121000"}"#
    );
}

#[test]
fn a_hostile_title_cannot_mention_in_slack_or_add_a_mail_header() {
    let hostile = fired("<!channel> & \"x\"\r\nBcc: a@b.c", false);
    assert_eq!(
        render(&hostile, Kind::Slack),
        r#"{"text":"shop: \"checkout errors\" fired: new issue 3 \"&lt;!channel&gt; &amp; \\\"x\\\"\\u{000D}\\u{000A}Bcc: a@b.c\"\nseverity critical, https://davy.example/ui/issues/3","unfurl_links":false,"unfurl_media":false}"#
    );
    assert_eq!(
        render(&hostile, Kind::Email),
        r#"{"subject":"shop: \"checkout errors\" fired: new issue 3 \"<!channel> & \\\"x\\\"\\u{000D}\\u{000A}Bcc: a@b.c\"","text":"shop: \"checkout errors\" fired: new issue 3 \"<!channel> & \\\"x\\\"\\u{000D}\\u{000A}Bcc: a@b.c\"\n\nrule: checkout errors\nrule_id: 7\nseverity: critical\nfiring_id: 812\ntitle: <!channel> & \"x\"  Bcc: a@b.c\nissue_id: 3\nlevel: error\nculprit: parseOrder(src/app.js)\nrelease: shop@2.0.0\nlink: https://davy.example/ui/issues/3\nat: 2026-11-20T08:42:01Z\n","message_id":"18.1795164121000"}"#
    );
}

#[test]
fn a_rule_notice_on_spans_says_its_number_in_its_unit() {
    let slow = spans(Measure::Latency, (812, 500));
    assert_eq!(
        render(&slow, Kind::Slack),
        r#"{"text":"shop: \"slow cart\" fired: p95 was 812 ms in 10 min, threshold 500 ms\nseverity error, https://davy.example/ui/rules/7","unfurl_links":false,"unfurl_media":false}"#
    );
    assert_eq!(
        render(&slow, Kind::Webhook),
        r#"{"id":18,"type":"rule.fired","project":"shop","at":"2026-11-20T08:42:01Z","rule":{"id":7,"name":"slow cart","kind":"span.latency","severity":"error","query":"segment:true"},"firing":{"id":812,"value":812,"threshold":500,"window_s":600,"opened_at":"2026-11-20T08:42:01Z"},"link":"https://davy.example/ui/rules/7"}"#
    );
    assert_eq!(
        render(&spans(Measure::ErrorRate, (7, 5)), Kind::Email),
        r#"{"subject":"shop: \"slow cart\" fired: 7% of spans failed in 10 min, threshold 5%","text":"shop: \"slow cart\" fired: 7% of spans failed in 10 min, threshold 5%\n\nrule: slow cart\nrule_id: 7\nseverity: error\nfiring_id: 812\nvalue: 7%\nthreshold: 5%\nwindow: 10 min\nquery: segment:true\nlink: https://davy.example/ui/rules/7\nat: 2026-11-20T08:42:01Z\n","message_id":"18.1795164121000"}"#
    );
}
