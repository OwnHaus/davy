//! Teams channels: the Adaptive Card of each notice byte for byte, a
//! sender's words that Markdown makes nothing of, and the send through the
//! fake of a workflow URL with its headers, `202` and `429`.

use super::{
    Issue, Kind, Notice,
    deliver::Transports,
    digest::{Digest, Entry},
    fake::{self, teams::PATH},
    fired_tests::fired,
    pagerduty_tests::{flush, headers, sorted},
    store,
    teams::Card,
    tests::{channel, incident, issue, memory, public_url},
};
use crate::{event::Timestamp, net};
use serde_json::Value;

/// 2026-11-20T08:42:01Z.
const AT: Timestamp = 1_795_164_121_000;
/// A title an attacker sends: code, two mentions, a link, emphasis, a
/// reordering mark, an escape sequence and a line of its own.
const HOSTILE: &str = "`rm -rf` @boss [click](https://evil.example) <at>boss</at> **bold** \u{202e}gnp.exe\u{1b}[2J\nsecond";

/// The card of `notice` for shop.
fn card(notice: &Notice) -> String {
    notice.render(Kind::Teams, 18, Some("shop"), AT).unwrap()
}

/// The blocks of a rendered card.
fn blocks(card: &str) -> Vec<Value> {
    let card: Value = serde_json::from_str(card).unwrap();
    card["attachments"][0]["content"]["body"]
        .as_array()
        .unwrap()
        .clone()
}

/// Each text a block of `card` shows as Markdown: every `TextBlock` but a
/// fallback, which shows only when its `RichTextBlock` does not.
fn markdown(card: &str) -> Vec<String> {
    blocks(card)
        .iter()
        .filter(|b| b["type"] == "TextBlock")
        .map(|b| b["text"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_monitor_down_is_a_card_of_version_1_2() {
    assert_eq!(
        card(&Notice::MonitorDown(incident())),
        r#"{"type":"message","attachments":[{"contentType":"application/vnd.microsoft.card.adaptive","contentUrl":null,"content":{"type":"AdaptiveCard","version":"1.2","body":[{"type":"TextBlock","text":"Davy: monitor down","wrap":true,"weight":"Bolder"},{"type":"RichTextBlock","inlines":[{"type":"TextRun","text":"[shop] API is down: HTTP 503"}],"fallback":{"type":"TextBlock","text":"\\[shop\\] API is down\\: HTTP 503","wrap":true}}]}}]}"#
    );
}

#[test]
fn a_rule_firing_shows_its_severity_and_link_in_davys_words() {
    let fired = card(&fired("TypeError: x is undefined", false));
    assert_eq!(
        fired,
        r#"{"type":"message","attachments":[{"contentType":"application/vnd.microsoft.card.adaptive","contentUrl":null,"content":{"type":"AdaptiveCard","version":"1.2","body":[{"type":"TextBlock","text":"Davy: rule fired","wrap":true,"weight":"Bolder"},{"type":"RichTextBlock","inlines":[{"type":"TextRun","text":"shop: \"checkout errors\" fired: new issue 3 \"TypeError: x is undefined\""}],"fallback":{"type":"TextBlock","text":"shop\\: \\\"checkout errors\\\" fired\\: new issue 3 \\\"TypeError\\: x is undefined\\\"","wrap":true}},{"type":"TextBlock","text":"Severity critical","wrap":true},{"type":"TextBlock","text":"[Open in Davy](https://davy.example/ui/issues/3)","wrap":true}]}}]}"#
    );
}

#[test]
fn a_hostile_title_is_plain_text_and_its_fallback_escapes_all_markdown() {
    let hostile = card(&Notice::IssueNew(issue(HOSTILE)));
    let blocks = blocks(&hostile);
    let rich: Vec<(&str, &str)> = blocks
        .iter()
        .filter(|b| b["type"] == "RichTextBlock")
        .map(|b| {
            (
                b["inlines"][0]["text"].as_str().unwrap(),
                b["fallback"]["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rich,
        [
            (
                "[shop] New issue: `rm -rf` @boss [click](https://evil.example) <at>boss</at> **bold**  gnp.exe [2J",
                r"\[shop\] New issue\: \`rm \-rf\` \@boss \[click\]\(https\:\/\/evil\.example\) \<at\>boss\<\/at\> \*\*bold\*\*  gnp\.exe \[2J",
            ),
            ("second", "second"),
        ]
    );
    assert_eq!(markdown(&hostile), ["Davy: new issue"]);
    assert!(!hostile.contains('\u{202e}') && !hostile.contains('\u{1b}'));
}

#[test]
fn a_digest_lists_hostile_titles_as_plain_text_beside_davys_links() {
    let entry = |id, title: &str| Entry {
        regressed: id == 9,
        project: "shop".into(),
        issue: Issue { id, ..issue(title) },
    };
    let digest = Digest {
        id: 1,
        at: AT,
        entries: vec![entry(3, HOSTILE), entry(9, "ok")],
    }
    .render(Kind::Teams, &public_url())
    .unwrap();
    assert_eq!(
        markdown(&digest),
        [
            "Davy: new and regressed issues",
            "[Issue 3](https://davy.example/ui/issues/3)",
            "[Issue 9](https://davy.example/ui/issues/9)",
        ]
    );
}

#[test]
fn a_link_cannot_end_early_or_take_a_title() {
    let mut card = Card::new("Davy: test notice");
    card.link("Open", "https://davy.example/ui/a b)\"[x]`<y>'\\\u{7}");
    assert_eq!(
        markdown(&card.render().unwrap())[1],
        "[Open](https://davy.example/ui/a%20b%29%22%5Bx%5D%60%3Cy%3E%27%5C)"
    );
}

#[tokio::test]
async fn a_card_is_posted_to_the_workflow_and_a_429_is_tried_again() {
    let fake = fake::teams::start().await;
    let c = memory();
    let id = channel(&c, Some(1), Kind::Teams);
    c.execute(
        "UPDATE channels SET url=?2 WHERE id=?1",
        rusqlite::params![id, fake.url(PATH)],
    )
    .unwrap();
    let transports = Transports::with(
        fake.client(net::Reach::Any),
        fake.client(net::Reach::Public),
        public_url(),
    );
    fake.answer(&[202, 429]);
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    store::notify(&c, 1, &Notice::MonitorUp(incident()), AT).unwrap();
    assert_eq!(
        flush(&c, &transports, AT).await,
        [Ok(None), Err("HTTP 429".into())]
    );
    let (next, failed): (Timestamp, Option<Timestamp>) = c
        .query_row(
            "SELECT next_at,failed_at FROM notifications WHERE id=2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(next > AT && failed.is_none(), "{next} {failed:?}");
    assert_eq!(flush(&c, &transports, next).await, [Ok(None)]);
    let seen = fake.seen();
    let bodies: Vec<&str> = seen.iter().map(|r| r.body.as_str()).collect();
    assert_eq!(
        bodies,
        [
            card(&Notice::MonitorDown(incident())),
            card(&Notice::MonitorUp(incident())),
            card(&Notice::MonitorUp(incident())),
        ]
    );
    for request in &seen {
        assert_eq!(
            (request.method.as_str(), request.path.as_str()),
            ("POST", PATH)
        );
        assert_eq!(
            sorted(request),
            headers(fake::teams::HOST, fake.port, &request.body)
        );
    }
}

#[test]
fn a_text_skips_blank_lines_and_joins_those_past_the_fourth() {
    let mut card = Card::new("Davy: test notice");
    card.text("one\n\n \u{2028}\ntwo\nthree\nfour\nfive\nsix");
    let rendered = card.render().unwrap();
    let blocks: Vec<String> =
        serde_json::from_str::<Value>(&rendered).unwrap()["attachments"][0]["content"]["body"]
            .as_array()
            .unwrap()
            .iter()
            .skip(1)
            .map(|b| b["inlines"][0]["text"].as_str().unwrap().to_owned())
            .collect();
    assert_eq!(blocks, ["one", "two", "three", "four five six"]);
}

#[test]
fn the_largest_digest_card_stays_below_the_28_kb_teams_takes() {
    // Each listed title as long as a title gets, a line on its own for
    // each character where it can be, and each character the costliest
    // once escaped for the fallback and for JSON.
    let titles = [
        "\"\n".repeat(100),
        "\u{1F600}".repeat(200),
        "\"".repeat(200),
        "\\".repeat(200),
        "\u{1F600}\n".repeat(100),
    ];
    let entries = (0..9)
        .map(|n| Entry {
            regressed: n % 2 == 0,
            project: "p".repeat(64),
            issue: Issue {
                id: i64::MAX - n,
                ..issue(&titles[usize::try_from(n).unwrap() % titles.len()])
            },
        })
        .collect();
    let digest = Digest {
        id: i64::MAX,
        at: AT,
        entries,
    }
    .render(Kind::Teams, &public_url())
    .unwrap();
    assert!(digest.len() < 28_000, "{}", digest.len());
}

#[tokio::test]
async fn a_stored_url_that_is_not_https_fails_for_good_and_sends_nothing() {
    let fake = fake::teams::start().await;
    let c = memory();
    let id = channel(&c, Some(1), Kind::Teams);
    let plain = fake.url(PATH).replacen("https://", "http://", 1);
    c.execute(
        "UPDATE channels SET url=?2 WHERE id=?1",
        rusqlite::params![id, plain],
    )
    .unwrap();
    let transports = Transports::with(
        fake.client(net::Reach::Any),
        fake.client(net::Reach::Public),
        public_url(),
    );
    store::notify(&c, 1, &Notice::MonitorDown(incident()), AT).unwrap();
    assert_eq!(
        flush(&c, &transports, AT).await,
        [Err(super::Failed::for_good(
            "the stored URL is not https, so the card was not sent"
        ))]
    );
    assert_eq!(fake.seen(), []);
}
