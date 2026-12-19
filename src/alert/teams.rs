//! The Adaptive Card a Teams workflow gets. Davy's own words and links go
//! in `TextBlock`s, which read a subset of Markdown; every text that holds
//! a sender's words goes in a `RichTextBlock`, which reads none, so a title
//! cannot draw a link or mention anyone. See "Microsoft Teams" in
//! docs/design.md.

use super::Notice;
use crate::{event::Timestamp, text};
use serde::Serialize;

/// The most blocks one text of a card takes.
const MAX_LINES: usize = 4;

/// A card being built, block by block.
#[derive(Debug, Default)]
pub(super) struct Card {
    body: Vec<Block>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum Block {
    TextBlock {
        text: String,
        wrap: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        weight: Option<&'static str>,
    },
    /// A workflow that cannot show it shows its `fallback`.
    RichTextBlock {
        inlines: [Inline; 1],
        fallback: Box<Block>,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum Inline {
    TextRun { text: String },
}

#[derive(Serialize)]
struct Message<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    attachments: [Attachment<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Attachment<'a> {
    content_type: &'static str,
    content_url: Option<&'static str>,
    content: Content<'a>,
}

#[derive(Serialize)]
struct Content<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    version: &'static str,
    body: &'a [Block],
}

impl Card {
    /// A card whose first block is `heading`, in Davy's words.
    pub(super) fn new(heading: &str) -> Self {
        Self {
            body: vec![Block::TextBlock {
                text: heading.to_owned(),
                wrap: true,
                weight: Some("Bolder"),
            }],
        }
    }

    /// Davy's own words, which may hold Markdown. Never a sender's text.
    pub(super) fn words(&mut self, words: &str) {
        self.body.push(Block::TextBlock {
            text: words.to_owned(),
            wrap: true,
            weight: None,
        });
    }

    /// Text that may hold a sender's words: one block per line that is not
    /// blank, each with its control characters and reordering marks
    /// replaced, and at most [`MAX_LINES`] blocks, the last holding the
    /// rest of the lines joined by spaces, so a card stays far below the
    /// 28 KB a Teams message holds. A workflow that drops the block shows
    /// the text with every ASCII punctuation character escaped, so
    /// Markdown makes nothing of it.
    pub(super) fn text(&mut self, text: &str) {
        let mut lines: Vec<String> = text
            .lines()
            .map(|line| text::printable(line, ' ').into_owned())
            .filter(|line| !line.trim().is_empty())
            .collect();
        if lines.len() > MAX_LINES {
            let rest = lines.split_off(MAX_LINES - 1).join(" ");
            lines.push(rest);
        }
        for line in lines {
            self.body.push(Block::RichTextBlock {
                fallback: Box::new(Block::TextBlock {
                    text: escaped(&line),
                    wrap: true,
                    weight: None,
                }),
                inlines: [Inline::TextRun { text: line }],
            });
        }
    }

    /// A Markdown link to `url`, a page of this server, named `name`.
    pub(super) fn link(&mut self, name: &str, url: &str) {
        self.words(&format!("[{name}]({})", href(url)));
    }

    /// The body Davy posts to the workflow.
    pub(super) fn render(&self) -> serde_json::Result<String> {
        serde_json::to_string(&Message {
            kind: "message",
            attachments: [Attachment {
                content_type: "application/vnd.microsoft.card.adaptive",
                content_url: None,
                content: Content {
                    kind: "AdaptiveCard",
                    version: "1.2",
                    body: &self.body,
                },
            }],
        })
    }
}

/// The card of `notice`: what happened in Davy's words, the notice's line,
/// and for a rule its severity and link. A monitor gets no link, as in
/// Slack.
pub(super) fn notice(
    notice: &Notice,
    project: Option<&str>,
    at: Timestamp,
) -> serde_json::Result<String> {
    let mut card = Card::new(heading(notice.kind()));
    card.text(&notice.line(project, at));
    match notice {
        Notice::MonitorExpiring(e) => {
            if let Some(hint) = e.hint() {
                card.words(hint);
            }
        }
        Notice::RuleFired(f) | Notice::RuleResolved(f) => {
            card.words(&format!("Severity {}", f.rule.severity.as_str()));
            card.link("Open in Davy", &f.link);
        }
        _ => {}
    }
    card.render()
}

/// What a notice of type `kind` says happened.
fn heading(kind: &str) -> &'static str {
    match kind {
        "issue.new" => "Davy: new issue",
        "issue.regressed" => "Davy: issue regressed",
        "monitor.down" => "Davy: monitor down",
        "monitor.up" => "Davy: monitor up again",
        "monitor.expiring" => "Davy: expiry warning",
        "quota.warn" => "Davy: quota warning",
        "quota.reached" => "Davy: quota reached",
        "issue.cap" => "Davy: cap on new issues reached",
        "feedback" => "Davy: feedback from an agent",
        "rule.fired" => "Davy: rule fired",
        "rule.resolved" => "Davy: rule firing over",
        _ => "Davy: test notice",
    }
}

/// `s` with a backslash before each ASCII punctuation character, which
/// Markdown then reads as itself: no link, emphasis, heading or tag.
fn escaped(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `url` with each character that ends or breaks a Markdown link target
/// percent-encoded. A URL Davy makes has none, so this only guards.
fn href(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for c in url.chars() {
        let encoded = match c {
            ' ' => "%20",
            '"' => "%22",
            '\'' => "%27",
            '(' => "%28",
            ')' => "%29",
            '<' => "%3C",
            '>' => "%3E",
            '[' => "%5B",
            '\\' => "%5C",
            ']' => "%5D",
            '`' => "%60",
            c if c.is_control() => "",
            c => {
                out.push(c);
                continue;
            }
        };
        out.push_str(encoded);
    }
    out
}
