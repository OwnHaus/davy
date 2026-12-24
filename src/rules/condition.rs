//! What a rule fires on: one of four kinds, each with its parameters and
//! their limits, read from the flags of `davy rule` and the JSON of
//! `rule_draft` alike through [`Params`].

use crate::{
    event::{Level, MAX_ENVIRONMENT},
    logs::{
        LogLevel, patterns,
        store::{check_limits, check_text},
    },
    time,
};
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The fewest events `issue.frequency` counts to.
pub const MIN_FREQUENCY: u32 = 2;
/// The most events `issue.frequency` counts to.
pub const MAX_FREQUENCY: u32 = 10_000;
/// The most logs `log.count` counts to.
pub const MAX_LOG_THRESHOLD: u32 = 1_000_000;
/// The longest window of `issue.frequency`, in minutes.
pub const MAX_FREQUENCY_WINDOW: u32 = 24 * 60;
/// The longest window of `log.count`, in minutes, so a rule reads hot days
/// only.
pub const MAX_LOG_COUNT_WINDOW: u32 = 60;

/// The four kinds of condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "RuleKind"))]
pub enum Kind {
    #[serde(rename = "issue.new")]
    IssueNew,
    #[serde(rename = "issue.regressed")]
    IssueRegressed,
    #[serde(rename = "issue.frequency")]
    IssueFrequency,
    #[serde(rename = "log.count")]
    LogCount,
}

impl Kind {
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "issue.new" => Self::IssueNew,
            "issue.regressed" => Self::IssueRegressed,
            "issue.frequency" => Self::IssueFrequency,
            "log.count" => Self::LogCount,
            _ => {
                return Err(format!(
                    "a rule's kind is issue.new, issue.regressed, issue.frequency or log.count, and got {s:?}"
                ));
            }
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::IssueNew => "issue.new",
            Self::IssueRegressed => "issue.regressed",
            Self::IssueFrequency => "issue.frequency",
            Self::LogCount => "log.count",
        }
    }

    /// The parameters the kind takes, in words.
    fn takes(self) -> &'static str {
        match self {
            Self::IssueNew | Self::IssueRegressed => "level and environment",
            Self::IssueFrequency => "threshold, window and level",
            Self::LogCount => "threshold, window, query, level and pattern",
        }
    }
}

/// The parameters of a condition as the flags of `davy rule add` and the
/// object `condition` of `rule_draft` and `rule_test` give them, and as
/// `rules` gives them back, each left out where it is not set. Which ones
/// a kind takes and their limits are checked by [`Condition::parse`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "RuleCondition"))]
#[serde(deny_unknown_fields)]
pub struct Params {
    /// The count that fires: 2 to 10,000 events for issue.frequency, 1 to
    /// 1,000,000 logs for log.count.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub threshold: Option<i64>,
    /// Whole minutes or hours, such as 10m or 2h: up to 24h for
    /// issue.frequency, 1h for log.count.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub window: Option<String>,
    /// The lowest level that counts: debug, info, warning, error or fatal for
    /// the issue kinds, the levels of search_logs for log.count.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub level: Option<String>,
    /// The event's environment, byte for byte. issue.new and
    /// issue.regressed only.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub environment: Option<String>,
    /// The query of search_logs. log.count only.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub query: Option<String>,
    /// A pattern id of log_patterns, 12 hex digits. log.count only.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pattern: Option<String>,
}

/// What a rule fires on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Condition {
    /// An issue opens in the project.
    IssueNew(EventFilter),
    /// A resolved issue gets an event that reopens it.
    IssueRegressed(EventFilter),
    /// One unresolved issue has at least `threshold` events within
    /// `window`.
    IssueFrequency {
        threshold: u32,
        window: Window,
        /// The lowest level of the issue itself that counts.
        level: Option<Level>,
    },
    /// At least `threshold` logs of the project match within `window`.
    LogCount {
        threshold: u32,
        window: Window,
        /// The text of `search_logs`, checked by its parser.
        query: Option<String>,
        level: Option<LogLevel>,
        /// A pattern id, see [`patterns::of`].
        pattern: Option<u64>,
    },
}

/// Which events open or reopen an issue that fires a rule.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventFilter {
    /// The lowest level of the event that counts.
    pub level: Option<Level>,
    /// The event's environment as stored, byte for byte.
    pub environment: Option<String>,
}

impl Condition {
    /// The condition of `kind` with `params`, refused with the parameter
    /// and its limit when one is out of them, missing or not of the kind.
    pub fn parse(kind: &str, params: Params) -> Result<Self, String> {
        let kind = Kind::parse(kind)?;
        not_taken(kind, &params)?;
        let Params {
            threshold,
            window,
            level,
            environment,
            query,
            pattern,
        } = params;
        Ok(match kind {
            Kind::IssueNew | Kind::IssueRegressed => {
                let filter = EventFilter {
                    level: level.as_deref().map(issue_level).transpose()?,
                    environment: environment.map(checked_environment).transpose()?,
                };
                if kind == Kind::IssueNew {
                    Self::IssueNew(filter)
                } else {
                    Self::IssueRegressed(filter)
                }
            }
            Kind::IssueFrequency => Self::IssueFrequency {
                threshold: bounded(kind, threshold, MIN_FREQUENCY, MAX_FREQUENCY)?,
                window: Window::parse(kind, window.as_deref(), MAX_FREQUENCY_WINDOW)?,
                level: level.as_deref().map(issue_level).transpose()?,
            },
            Kind::LogCount => Self::LogCount {
                threshold: bounded(kind, threshold, 1, MAX_LOG_THRESHOLD)?,
                window: Window::parse(kind, window.as_deref(), MAX_LOG_COUNT_WINDOW)?,
                query: query.map(checked_query).transpose()?,
                level: level.as_deref().map(LogLevel::named).transpose()?,
                pattern: pattern.as_deref().map(patterns::parse).transpose()?,
            },
        })
    }

    pub fn kind(&self) -> Kind {
        match self {
            Self::IssueNew(_) => Kind::IssueNew,
            Self::IssueRegressed(_) => Kind::IssueRegressed,
            Self::IssueFrequency { .. } => Kind::IssueFrequency,
            Self::LogCount { .. } => Kind::LogCount,
        }
    }

    /// The window a counted kind reads, `None` for the two kinds decided
    /// with their event.
    pub fn window(&self) -> Option<Window> {
        match self {
            Self::IssueNew(_) | Self::IssueRegressed(_) => None,
            Self::IssueFrequency { window, .. } | Self::LogCount { window, .. } => Some(*window),
        }
    }

    /// The parameters [`Condition::parse`] takes back as this condition.
    pub fn params(&self) -> Params {
        match self {
            Self::IssueNew(f) | Self::IssueRegressed(f) => Params {
                level: f.level.map(|l| l.as_str().to_owned()),
                environment: f.environment.clone(),
                ..Params::default()
            },
            Self::IssueFrequency {
                threshold,
                window,
                level,
            } => Params {
                threshold: Some(i64::from(*threshold)),
                window: Some(window.show()),
                level: level.map(|l| l.as_str().to_owned()),
                ..Params::default()
            },
            Self::LogCount {
                threshold,
                window,
                query,
                level,
                pattern,
            } => Params {
                threshold: Some(i64::from(*threshold)),
                window: Some(window.show()),
                level: level.map(|l| l.as_str().to_owned()),
                query: query.clone(),
                pattern: pattern.map(patterns::show),
                ..Params::default()
            },
        }
    }
}

/// Refuses the first parameter given that `kind` does not take.
fn not_taken(kind: Kind, p: &Params) -> Result<(), String> {
    let counted = matches!(kind, Kind::IssueFrequency | Kind::LogCount);
    let given = [
        ("threshold", p.threshold.is_some(), counted),
        ("window", p.window.is_some(), counted),
        ("level", p.level.is_some(), true),
        (
            "environment",
            p.environment.is_some(),
            matches!(kind, Kind::IssueNew | Kind::IssueRegressed),
        ),
        ("query", p.query.is_some(), kind == Kind::LogCount),
        ("pattern", p.pattern.is_some(), kind == Kind::LogCount),
    ];
    match given.iter().find(|(_, given, taken)| *given && !taken) {
        Some((name, ..)) => Err(format!(
            "{} takes {}, and no {name}",
            kind.as_str(),
            kind.takes()
        )),
        None => Ok(()),
    }
}

/// `threshold` within `min..=max`.
fn bounded(kind: Kind, threshold: Option<i64>, min: u32, max: u32) -> Result<u32, String> {
    let kind = kind.as_str();
    let n = threshold.ok_or_else(|| format!("{kind} needs a threshold"))?;
    u32::try_from(n)
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("{kind} takes a threshold of {min} to {max}, and got {n}"))
}

/// The level of an issue or an event, by its name only.
fn issue_level(s: &str) -> Result<Level, String> {
    Ok(match s {
        "debug" => Level::Debug,
        "info" => Level::Info,
        "warning" => Level::Warning,
        "error" => Level::Error,
        "fatal" => Level::Fatal,
        _ => {
            return Err(format!(
                "level takes debug, info, warning, error or fatal, and got {s:?}"
            ));
        }
    })
}

/// 1 to [`MAX_ENVIRONMENT`] characters, the most an event keeps, with no
/// space at either end and no character a person cannot see or tell from
/// a space, see [`crate::text::invisible`]: the rule shows it in every
/// notice, and it matches byte for byte.
fn checked_environment(s: String) -> Result<String, String> {
    let chars = s.chars().count();
    if !(1..=MAX_ENVIRONMENT).contains(&chars) {
        return Err(format!(
            "an environment has 1 to {MAX_ENVIRONMENT} characters, and got {chars}"
        ));
    }
    if let Some(c) = s.chars().find(|c| crate::text::invisible(*c)) {
        return Err(format!(
            "the environment holds U+{:04X}, which a person cannot see or tell from a space: type it without",
            u32::from(c)
        ));
    }
    if s.trim() != s {
        return Err(format!(
            "the environment {} starts or ends with a space: type it without",
            super::words::quoted(&s)
        ));
    }
    Ok(s)
}

/// A query `search_logs` takes, refused with its parser's text.
fn checked_query(text: String) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("the query is empty: leave it out to count every log".into());
    }
    check_limits(&text)?;
    check_text(&text).map_err(|e| format!("invalid query {text:?}: {e}"))?;
    Ok(text)
}

/// How far back a counted condition reads: whole minutes, 1 minute at
/// least.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    minutes: u32,
}

impl Window {
    /// A span such as `10m`, `2h` or `1d` of whole minutes, at most `max`
    /// minutes.
    fn parse(kind: Kind, s: Option<&str>, max: u32) -> Result<Self, String> {
        let s = s.ok_or_else(|| format!("{} needs a window", kind.as_str()))?;
        let secs = time::duration(s)
            .map(|d| d.as_secs())
            .ok_or_else(|| format!("a window is a span such as 10m or 2h, and got {s:?}"))?;
        if !secs.is_multiple_of(60) {
            return Err(format!(
                "a window is whole minutes, such as 10m or 2h, and got {s}"
            ));
        }
        u32::try_from(secs / 60)
            .ok()
            .filter(|m| (1..=max).contains(m))
            .map(|minutes| Self { minutes })
            .ok_or_else(|| {
                format!(
                    "a window takes 1m to {}, and got {s}",
                    Self { minutes: max }.show()
                )
            })
    }

    pub fn minutes(self) -> u32 {
        self.minutes
    }

    /// In milliseconds, the unit of error events.
    pub fn ms(self) -> i64 {
        i64::from(self.minutes) * 60_000
    }

    /// As [`Window::parse`] takes it: `2h` in whole hours, else `90m`.
    pub fn show(self) -> String {
        if self.minutes.is_multiple_of(60) {
            format!("{}h", self.minutes / 60)
        } else {
            format!("{}m", self.minutes)
        }
    }
}

#[cfg(test)]
#[path = "condition_tests.rs"]
mod tests;
