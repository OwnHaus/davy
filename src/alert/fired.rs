//! What a `rule.fired` or `rule.resolved` notice holds: the rule, the
//! firing and its subject, read in the transaction that stores or closes
//! the firing. Its words are said here and the body of each channel kind
//! is made in [`super::notice`], beside the other notices. See "What a
//! rule notice says" in docs/design.md.

use super::Issue;
use crate::{
    event::Timestamp,
    rules::{Severity, condition::Measure, words::quoted},
    time,
};
use serde::Serialize;

/// A rule fired, or a firing of it closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fired {
    pub rule: Rule,
    pub firing: Firing,
    pub subject: Subject,
    /// The issue's page in the web UI, the log search of a log count, or
    /// the page of a span rule.
    pub link: String,
}

/// What a firing is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    /// An event opened the issue.
    New(Issue),
    /// An event reopened the issue.
    Regressed(Issue),
    /// The issue had at least the threshold of events in the window.
    Frequent(Issue),
    /// The project's logs matched at least the threshold in the window.
    Logs,
    /// The project's spans had at least the threshold of the measure in
    /// the window.
    Spans(Measure),
}

impl Subject {
    /// The issue a firing is about, which a log count and a span rule
    /// have none of.
    #[must_use]
    pub fn issue(&self) -> Option<&Issue> {
        match self {
            Self::New(i) | Self::Regressed(i) | Self::Frequent(i) => Some(i),
            Self::Logs | Self::Spans(_) => None,
        }
    }
}

/// The rule of a firing, as the webhook body's `rule` holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Rule {
    pub id: i64,
    pub name: String,
    pub kind: &'static str,
    pub severity: Severity,
    /// The logs a `log.count` rule counts, as `davy logs` searches them, or
    /// the spans a span rule reads, as `davy traces` does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

/// The firing, as the webhook body's `firing` holds it. `threshold` and
/// `window_s` belong to the kinds that count, so a firing of an event has
/// neither; it closes in the transaction that opened it, so it has
/// `closed_at`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Firing {
    pub id: i64,
    /// The number read, 1 for a firing of an event, in milliseconds for
    /// `span.latency` and percent for `span.error_rate`.
    pub value: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_s: Option<u64>,
    pub opened_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    /// How long the firing was open, for one that closed later than it
    /// opened.
    #[serde(skip)]
    pub lasted_ms: Option<i64>,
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
            lasted_ms: None,
        }
    }

    /// The firing `id` of a count of `value` against `threshold` over a
    /// window of `minutes`, opened at `opened` and, once it is over,
    /// closed at `closed`.
    #[must_use]
    pub fn counted(
        id: i64,
        (value, threshold, minutes): (i64, u32, u32),
        opened: Timestamp,
        closed: Option<Timestamp>,
    ) -> Self {
        Self {
            id,
            value,
            threshold: Some(threshold),
            window_s: Some(u64::from(minutes) * 60),
            opened_at: time::rfc3339_ms(opened),
            closed_at: closed.map(time::rfc3339_ms),
            lasted_ms: closed.map(|c| c - opened),
        }
    }

    /// `10 min` or `2 h`, the window as a rule says it.
    fn window(&self) -> String {
        let m = self.window_s.unwrap_or_default() / 60;
        if m > 0 && m.is_multiple_of(60) {
            format!("{} h", m / 60)
        } else {
            format!("{m} min")
        }
    }
}

/// `25 min`, `1 h` or `1 h 5 min`, at least a minute.
fn lasted(ms: i64) -> String {
    let m = (ms / 60_000).max(1);
    match (m / 60, m % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

impl Fired {
    /// `shop: "fatal" fired: new issue 91 "TypeError: x"`, or for a firing
    /// that is over `shop: "payment errors" is over after 25 min`. The
    /// name and the title are quoted with their escapes, so neither reads
    /// as Davy's own words, and the title is cut as every notice cuts it.
    pub(super) fn line(&self, project: Option<&str>, over: bool) -> String {
        let issue = self.subject.issue().map(|i| {
            let title = quoted(&super::notice::cut(&i.title));
            format!("issue {} {title}", i.id)
        });
        let f = &self.firing;
        let what = match (&self.subject, issue) {
            (Subject::Logs | Subject::Spans(_), _) if over => {
                format!("is over after {}", lasted(f.lasted_ms.unwrap_or_default()))
            }
            (_, Some(issue)) if over => format!(
                "is over for {issue} after {}",
                lasted(f.lasted_ms.unwrap_or_default())
            ),
            (Subject::New(_), Some(issue)) => format!("fired: new {issue}"),
            (Subject::Regressed(_), Some(issue)) => format!("fired: {issue} regressed"),
            (Subject::Frequent(_), Some(issue)) => format!(
                "fired: {issue} had at least {} events in {}",
                f.value,
                f.window()
            ),
            (Subject::Spans(measure), _) => format!(
                "fired: {} in {}, threshold {}",
                match measure {
                    Measure::Latency => format!("p95 was {}", measure.show(f.value)),
                    Measure::ErrorRate => format!("{} of spans failed", measure.show(f.value)),
                },
                f.window(),
                measure.show(f.threshold.unwrap_or_default())
            ),
            _ => format!(
                "fired: {} logs matched in {}, threshold {}",
                f.value,
                f.window(),
                f.threshold.unwrap_or_default()
            ),
        };
        let text = format!("{} {what}", quoted(&self.rule.name));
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
        let f = &self.firing;
        let mut lines = vec![
            ("rule", self.rule.name.clone()),
            ("rule_id", self.rule.id.to_string()),
            ("severity", self.rule.severity.as_str().to_owned()),
            ("firing_id", f.id.to_string()),
        ];
        if let Some(threshold) = f.threshold {
            let show = |n: i64| match &self.subject {
                Subject::Spans(measure) => measure.show(n),
                _ => n.to_string(),
            };
            lines.push(("value", show(f.value)));
            lines.push(("threshold", show(i64::from(threshold))));
            lines.push(("window", f.window()));
        }
        lines.extend(
            self.rule
                .query
                .as_deref()
                .map(|q| ("query", super::notice::one_line(q))),
        );
        if let Some(issue) = self.subject.issue() {
            lines.push(("title", super::notice::one_line(&issue.title)));
            lines.push(("issue_id", issue.id.to_string()));
            lines.push(("level", issue.level.clone()));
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
        }
        lines.push(("link", self.link.clone()));
        lines
    }
}
