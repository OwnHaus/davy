//! Alert rules: a condition on a project's issues, logs or spans, the
//! channels it tells and how often it may tell them. See "Alert rules and
//! integrations" in docs/design.md. This module holds a rule as a person
//! or an agent gives it, checked, with the limits every rule keeps.

pub mod agent;
pub mod apply;
pub mod cli;
pub mod condition;
pub mod evaluate;
pub mod frequency;
pub mod log_count;
pub mod person;
pub mod read;
pub mod spans;
pub mod store;
pub mod trial;
pub mod trial_cli;
pub mod view;
pub mod words;
pub mod writer;

pub use condition::{Condition, EventFilter, Kind, Params, Window};

use serde::Serialize;

/// Rules a project holds at most, drafts included.
pub const MAX_RULES: usize = 50;
/// `log.count` rules a project holds at most, as each reads the log index
/// once a minute.
pub const MAX_LOG_COUNT_RULES: usize = 10;
/// `span.latency` and `span.error_rate` rules a project holds at most
/// together, as each reads the span index once a minute.
pub const MAX_SPAN_RULES: usize = 10;
/// Channels a rule tells at most.
pub const MAX_TARGETS: usize = 5;
/// Characters a rule's name has at most.
pub const MAX_NAME: usize = 80;
/// Firings a rule sends an hour at most, whatever it is given.
pub const MAX_PER_HOUR: u32 = 100;
/// Firings a rule sends an hour when it is given no cap.
pub const DEFAULT_PER_HOUR: u32 = 20;

/// A rule as a person or an agent gives it. The project it belongs to and
/// who made it are kept beside it, where it is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub name: Name,
    /// Fixed once the rule exists: a rule that needs another one is removed
    /// and added again.
    pub condition: Condition,
    pub targets: Targets,
    pub severity: Severity,
    /// The firings it may send in an hour, 1 to [`MAX_PER_HOUR`].
    pub max_per_hour: u32,
    pub state: State,
}

impl Rule {
    /// A rule with its parts checked, a live one with at least one target.
    /// `max_per_hour` is [`DEFAULT_PER_HOUR`] when left out.
    pub fn new(
        name: Name,
        condition: Condition,
        targets: Targets,
        severity: Severity,
        max_per_hour: Option<i64>,
        state: State,
    ) -> Result<Self, String> {
        if state == State::Live && targets.ids().is_empty() {
            return Err("a live rule tells at least one channel".into());
        }
        Ok(Self {
            name,
            condition,
            targets,
            severity,
            max_per_hour: max_per_hour.map_or(Ok(DEFAULT_PER_HOUR), per_hour)?,
            state,
        })
    }
}

/// 1 to [`MAX_PER_HOUR`].
fn per_hour(n: i64) -> Result<u32, String> {
    u32::try_from(n)
        .ok()
        .filter(|n| (1..=MAX_PER_HOUR).contains(n))
        .ok_or_else(|| format!("the hourly cap takes 1 to {MAX_PER_HOUR}, and got {n}"))
}

/// A rule's name, shown in every notice of the rule: 1 to [`MAX_NAME`]
/// characters, not blank, and no character a person cannot see or tell
/// from a space, see [`crate::text::invisible`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name(String);

impl Name {
    pub fn parse(s: &str) -> Result<Self, String> {
        let chars = s.chars().count();
        if !(1..=MAX_NAME).contains(&chars) {
            return Err(format!(
                "a rule's name has 1 to {MAX_NAME} characters, and got {chars}"
            ));
        }
        if let Some(c) = s.chars().find(|c| crate::text::invisible(*c)) {
            return Err(format!(
                "a rule's name holds U+{:04X}, which a person cannot see or tell from a space: type it without",
                u32::from(c)
            ));
        }
        if s.trim().is_empty() {
            return Err(
                "a rule's name is blank: give it words a person reads in every notice".into(),
            );
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The channels a rule tells, by id: at most [`MAX_TARGETS`], each once,
/// in the order given. Whether each is a confirmed channel of the rule's
/// project or of all projects is asked of the store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Targets(Vec<i64>);

impl Targets {
    pub fn parse(ids: Vec<i64>) -> Result<Self, String> {
        if ids.len() > MAX_TARGETS {
            return Err(format!(
                "a rule tells at most {MAX_TARGETS} channels, and got {}",
                ids.len()
            ));
        }
        if let Some(id) = ids.iter().find(|id| **id < 1) {
            return Err(format!("{id} is no channel id: an id is 1 or more"));
        }
        for (at, id) in ids.iter().enumerate() {
            if ids[..at].contains(id) {
                return Err(format!("channel {id} is named twice"));
            }
        }
        Ok(Self(ids))
    }

    pub fn ids(&self) -> &[i64] {
        &self.0
    }
}

/// How bad a firing is: shown in its text, and PagerDuty's
/// `payload.severity`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "RuleSeverity"))]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    #[default]
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "critical" => Self::Critical,
            "error" => Self::Error,
            "warning" => Self::Warning,
            "info" => Self::Info,
            _ => {
                return Err(format!(
                    "severity takes critical, error, warning or info, and got {s:?}"
                ));
            }
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

/// Where a rule is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "RuleState"))]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Evaluated, and records its firings, but sends nothing.
    Draft,
    Live,
    /// Not evaluated.
    Paused,
}

impl State {
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "draft" => Self::Draft,
            "live" => Self::Live,
            "paused" => Self::Paused,
            _ => {
                return Err(format!(
                    "a state is draft, live or paused, and got {}",
                    words::quoted(s)
                ));
            }
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Live => "live",
            Self::Paused => "paused",
        }
    }
}

/// Whether `project` has room for one more rule of `kind`, given the
/// `rules` it holds, and among them the `log_counts` and the `spans`, the
/// rules of the two span kinds.
pub fn room(
    project: &str,
    rules: usize,
    (log_counts, spans): (usize, usize),
    kind: Kind,
) -> Result<(), String> {
    if rules >= MAX_RULES {
        return Err(format!(
            "{project} has {rules} rules, the most a project holds: remove one first"
        ));
    }
    if kind == Kind::LogCount && log_counts >= MAX_LOG_COUNT_RULES {
        return Err(format!(
            "{project} has {log_counts} log.count rules, the most a project holds: remove one first"
        ));
    }
    if kind.reads_spans() && spans >= MAX_SPAN_RULES {
        return Err(format!(
            "{project} has {spans} span rules, the most a project holds: remove one first"
        ));
    }
    Ok(())
}

/// What became of a firing, stored in `rule_firings.outcome` by these
/// names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "FiringOutcome"))]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Queued to the rule's targets.
    Sent,
    /// Of a draft, which sends nothing.
    Draft,
    /// Past the cap of the rule, so it sent nothing.
    Suppressed,
}

impl Outcome {
    /// As `davy rule show` says it.
    pub fn words(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Draft => "would have sent",
            Self::Suppressed => "held by the cap",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "sent" => Self::Sent,
            "draft" => Self::Draft,
            "suppressed" => Self::Suppressed,
            _ => {
                return Err(format!(
                    "an outcome is sent, draft or suppressed, and got {}",
                    words::quoted(s)
                ));
            }
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Draft => "draft",
            Self::Suppressed => "suppressed",
        }
    }
}

#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod tests;
