//! What a `rule.fired` notice holds: the rule, the firing and the issue,
//! read in the transaction that stores the firing. Its words are said
//! here and the body of each channel kind is made in [`super::notice`],
//! beside the other notices. See "What a rule notice says" in
//! docs/design.md.

use super::Issue;
use crate::{event::Timestamp, rules::Severity, rules::words::quoted, time};
use serde::Serialize;

/// A rule fired for an issue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fired {
    pub rule: Rule,
    pub firing: Firing,
    pub issue: Issue,
    /// The issue came back, where `false` is a new one.
    pub regressed: bool,
    /// The issue's page in the web UI.
    pub link: String,
}

/// The rule of a firing, as the webhook body's `rule` holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Rule {
    pub id: i64,
    pub name: String,
    /// `issue.new` or `issue.regressed`.
    pub kind: &'static str,
    pub severity: Severity,
}

/// The firing, as the webhook body's `firing` holds it. `threshold` and
/// `window_s` belong to the kinds that count, so a firing of an event has
/// neither; it closes in the transaction that opened it, so it has
/// `closed_at`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Firing {
    pub id: i64,
    /// The number read, 1 for a firing of an event.
    pub value: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_s: Option<u64>,
    pub opened_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
}

impl Firing {
    /// The firing `id` of an event at `at`: it opens and closes at once.
    #[must_use]
    pub fn instant(id: i64, at: Timestamp) -> Self {
        Self {
            id,
            value: 1,
            threshold: None,
            window_s: None,
            opened_at: time::rfc3339_ms(at),
            closed_at: Some(time::rfc3339_ms(at)),
        }
    }
}

impl Fired {
    /// `shop: "fatal" fired: new issue 91 "TypeError: x"`. The name and the
    /// title are quoted with their escapes, so neither reads as Davy's own
    /// words, and the title is cut as every notice cuts it.
    pub(super) fn line(&self, project: Option<&str>) -> String {
        let title = quoted(&super::notice::cut(&self.issue.title));
        let what = if self.regressed {
            format!("issue {} {title} regressed", self.issue.id)
        } else {
            format!("new issue {} {title}", self.issue.id)
        };
        let text = format!("{} fired: {what}", quoted(&self.rule.name));
        match project {
            Some(project) => format!("{project}: {text}"),
            None => text,
        }
    }

    /// What a chat message says below the line: the severity and the link.
    pub(super) fn below(&self) -> String {
        format!("severity {}, {}", self.rule.severity.as_str(), self.link)
    }

    /// The `name: value` lines of an e-mail body, before `at`.
    pub(super) fn details(&self) -> Vec<(&'static str, String)> {
        let mut lines = vec![
            ("rule", self.rule.name.clone()),
            ("rule_id", self.rule.id.to_string()),
            ("severity", self.rule.severity.as_str().to_owned()),
            ("firing_id", self.firing.id.to_string()),
            ("title", super::notice::one_line(&self.issue.title)),
            ("issue_id", self.issue.id.to_string()),
            ("level", self.issue.level.clone()),
        ];
        let issue = &self.issue;
        lines.extend(
            issue
                .culprit
                .as_deref()
                .map(|c| ("culprit", super::notice::one_line(c))),
        );
        lines.extend(
            issue
                .release
                .as_deref()
                .map(|r| ("release", super::notice::one_line(r))),
        );
        lines.push(("link", self.link.clone()));
        lines
    }
}
