//! A condition said in words, as `rules`, `davy rule` and the Rules page
//! show it beside the condition itself. Text a person or an agent gave,
//! an environment or a query, is quoted with its escapes, so it cannot
//! read as the words around it, see [`quoted`].

use super::{Condition, EventFilter, Window, condition::Measure};
use crate::{event::Level, logs::patterns};

/// `condition` in words, such as "one issue of level error or above has at
/// least 100 events within 10 min".
pub fn of(condition: &Condition) -> String {
    match condition {
        Condition::IssueNew(filter) => format!("a new issue opens{}", event(filter)),
        Condition::IssueRegressed(filter) => {
            format!("a resolved issue comes back{}", event(filter))
        }
        Condition::IssueFrequency {
            threshold,
            window,
            level,
        } => format!(
            "one issue{} has at least {threshold} events within {}",
            level.map(issue_level).unwrap_or_default(),
            span(*window)
        ),
        Condition::LogCount {
            threshold,
            window,
            query,
            level,
            pattern,
        } => {
            let one = *threshold == 1;
            let level = level.map(|l| match l {
                crate::logs::LogLevel::Fatal => " of level fatal".to_owned(),
                l => format!(" of level {} or above", l.as_str()),
            });
            let pattern = pattern.map(|p| format!(" of pattern {}", patterns::show(p)));
            let verb = match query {
                Some(q) if one => format!("matches {}", quoted(q)),
                Some(q) => format!("match {}", quoted(q)),
                None if one => "arrives".to_owned(),
                None => "arrive".to_owned(),
            };
            format!(
                "at least {threshold} {}{}{} {verb} within {}",
                if one { "log" } else { "logs" },
                level.unwrap_or_default(),
                pattern.unwrap_or_default(),
                span(*window)
            )
        }
        Condition::Spans {
            measure,
            threshold,
            window,
            query,
            min_spans,
        } => {
            let spans = match query {
                Some(q) => format!("the spans that match {}", quoted(q)),
                None => "all spans".to_owned(),
            };
            let limit = measure.show(threshold);
            let fires = match measure {
                Measure::Latency => format!("the p95 of {spans} is at least {limit}"),
                Measure::ErrorRate => format!("at least {limit} of {spans} failed"),
            };
            format!(
                "{fires} within {}, with {min_spans} or more spans",
                span(*window)
            )
        }
    }
}

/// The filter of an event that opens or reopens an issue.
fn event(filter: &EventFilter) -> String {
    let level = filter
        .level
        .map(|l| format!(" with an event{}", issue_level(l)));
    let environment = filter
        .environment
        .as_ref()
        .map(|e| format!(" in the environment {}", quoted(e)));
    level.unwrap_or_default() + &environment.unwrap_or_default()
}

/// ` of level error or above`, and ` of level fatal`, which has none above.
fn issue_level(level: Level) -> String {
    match level {
        Level::Fatal => " of level fatal".to_owned(),
        l => format!(" of level {} or above", l.as_str()),
    }
}

/// `s` in double quotes, with `"` and `\` escaped by a backslash and each
/// character a person cannot see written as `\u{XXXX}`, so it reads as
/// data and shows what it holds. Every other character stays as it is, so
/// text in any script stays readable.
pub fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if crate::text::invisible(c) => {
                #[expect(
                    clippy::format_push_string,
                    reason = "an invisible character is rare in rule text, and write! would add an error a String never gives"
                )]
                out.push_str(&format!("\\u{{{:04X}}}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `10 min`, or `2 h` in whole hours.
pub fn span(window: Window) -> String {
    let m = window.minutes();
    if m.is_multiple_of(60) {
        format!("{} h", m / 60)
    } else {
        format!("{m} min")
    }
}

#[cfg(test)]
#[path = "words_tests.rs"]
mod tests;
