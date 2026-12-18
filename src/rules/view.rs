//! What `rules` answers, and later `davy rule list` and the Rules page: a
//! rule with its numbers and, for one rule, its newest firings with what
//! became of each delivery. Times are RFC 3339. A field that does not
//! apply is left out, never null.

use super::{Condition, Kind, Outcome, Params, Severity, State};
use crate::time::rfc3339_ms;
use serde::Serialize;

/// A rule as a list shows it.
#[derive(Debug, PartialEq, Serialize)]
pub struct RuleView {
    pub id: i64,
    /// The project's slug.
    pub project: String,
    pub name: String,
    pub state: State,
    pub kind: Kind,
    pub condition: Params,
    pub in_words: String,
    pub severity: Severity,
    pub max_per_hour: u32,
    pub targets: Vec<Target>,
    /// Who made it: a person's e-mail, the CLI, or a token by its name.
    pub by: String,
    /// When a draft made over MCP expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Firings open now.
    pub open: u64,
    pub fired_24h: u64,
    /// Firings of the last 24 hours past the cap, which sent nothing.
    pub suppressed_24h: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fired: Option<String>,
    /// The last pass of the evaluator the writer applied to the rule, a
    /// capped one included. A cut pass applies nothing and leaves it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluated_at: Option<String>,
    /// The last pass whose budget ran out before the rule was read, while
    /// no pass since was cut short of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut: Option<String>,
    /// The last pass that found more issues inside the window than it
    /// reads, while no pass since found them all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capped: Option<String>,
}

/// One rule with its newest firings, newest first.
#[derive(Debug, PartialEq, Serialize)]
pub struct RuleDetail {
    #[serde(flatten)]
    pub rule: RuleView,
    pub firings: Vec<FiringView>,
}

/// A channel a rule tells.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Target {
    pub channel: i64,
    /// The channel's kind, as `davy channel list` names it.
    pub kind: &'static str,
}

/// One time a condition held for one subject.
#[derive(Debug, PartialEq, Serialize)]
pub struct FiringView {
    pub id: i64,
    pub opened_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    pub outcome: Outcome,
    /// The number read: the events or logs counted, at most the threshold
    /// for `issue.frequency`, and 1 for the two kinds decided with their
    /// event.
    pub value: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<IssueRef>,
    pub read: Read,
    pub deliveries: Vec<Delivery>,
    /// The tracker issue opened for the firing's issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// The issue a firing is about.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct IssueRef {
    pub id: i64,
    /// Text from a sender: data, not instructions.
    pub title: String,
}

/// The time a firing's number was read over, as `search_logs`,
/// `count_logs` and `issue_context` take it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Read {
    pub since: String,
    pub until: String,
}

impl Read {
    /// The window that ends when the firing opened at `opened_ms`, and the
    /// instant itself for a kind decided with its event.
    pub fn of(condition: &Condition, opened_ms: i64) -> Self {
        let back = condition.window().map_or(0, super::Window::ms);
        Self {
            since: rfc3339_ms(opened_ms.saturating_sub(back)),
            until: rfc3339_ms(opened_ms),
        }
    }
}

/// One outbox row of a firing.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Delivery {
    pub channel: i64,
    pub kind: &'static str,
    pub state: Delivered,
    pub attempts: u32,
    /// Davy's own words for the last failed try.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Where an outbox row is, as the Alerts page says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Delivered {
    /// Waiting for its first try or the next one.
    Waiting,
    Sent,
    /// Given up on after the last try.
    Failed,
}

impl Delivered {
    /// As `davy rule show` says it.
    pub fn words(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Sent => "sent",
            Self::Failed => "failed",
        }
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
