//! What the evaluator would read of a rule now, sending and storing
//! nothing: the answer of `davy rule test` and of `rule_test`. See "MCP
//! tools" and "CLI" under "Alert rules and integrations" in
//! docs/design.md.

use super::{
    Condition, EventFilter, Severity,
    apply::{logs_link, own, rule_link},
    evaluate::{Budgets, log_count},
    frequency::{self, Frequency},
    log_count::Read as LogRead,
    spans::{self, Spans},
    words,
};
use crate::{
    alert::{
        Issue, Notice,
        fired::{Fired, Firing, Rule as FiredRule, Subject},
    },
    compare,
    event::Timestamp,
    time,
};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::{path::Path, sync::Arc};

/// The issues of the last 24 hours that an `issue.new` or
/// `issue.regressed` test lists at most.
pub const LISTED: i64 = 20;
/// The issues under the threshold an `issue.frequency` test lists.
pub const NEAR: usize = 5;
const DAY_MS: Timestamp = 86_400_000;

/// What a test answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Trial {
    pub in_words: String,
    pub now: String,
    pub would_fire: bool,
    /// The number read: the logs counted, the highest count of an issue,
    /// the p95 of the spans in milliseconds or the percent of them that
    /// failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<u32>,
    /// The spans the number of a span rule comes from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spans: Option<u64>,
    /// The issues that would fire, the newest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issues: Option<Vec<Matched>>,
    /// The issues with the highest counts under the threshold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near: Option<Vec<Matched>>,
    /// The logs or spans up to this time were not wholly read in the
    /// budget, so `value` is of fewer than there are.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unscanned_to: Option<String>,
    /// The text a chat channel would get, about the first issue listed or
    /// the count read. None when no issue had an event to name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// An issue a test lists with its count, 1 for the kinds decided with
/// their event. A count at the threshold or over it stops there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Matched {
    pub id: i64,
    pub title: String,
    pub value: i64,
}

/// The rule tested: a stored one by its id, or one given by flags with
/// none.
pub struct Tried<'a> {
    pub id: Option<i64>,
    pub project: (i64, &'a str),
    pub name: &'a str,
    pub severity: Severity,
    pub condition: &'a Condition,
}

/// Tests `tried` at `now` against `c` and the logs and spans of the store
/// in `data`, within `budgets`. Links start at `base`. An issue read that
/// runs out of its budget is refused, as a part of it would say nothing.
pub fn run(
    c: &mut Connection,
    data: &Path,
    tried: &Tried,
    (base, now): (&str, Timestamp),
    budgets: &Budgets,
) -> Result<Trial> {
    let mut trial = Trial {
        in_words: words::of(tried.condition),
        now: time::rfc3339_ms(now),
        would_fire: false,
        value: None,
        threshold: None,
        spans: None,
        issues: None,
        near: None,
        unscanned_to: None,
        notice: None,
    };
    let firing = match tried.condition {
        Condition::IssueNew(filter) | Condition::IssueRegressed(filter) => {
            let new = matches!(tried.condition, Condition::IssueNew(_));
            let sql = if new { NEW } else { REGRESSED };
            let found = issues(c, budgets, |c| listed(c, sql, tried.project.0, filter, now))?;
            trial.would_fire = !found.is_empty();
            let subject = named(c, found.first())?.map(|issue| {
                if new {
                    Subject::New(issue)
                } else {
                    Subject::Regressed(issue)
                }
            });
            trial.issues = Some(found);
            subject.map(|s| (Firing::instant(0, now), s))
        }
        Condition::IssueFrequency {
            threshold,
            window,
            level,
        } => {
            let f = Frequency {
                threshold: *threshold,
                window_ms: window.ms(),
                level: *level,
            };
            frequent(c, tried, f, now, budgets, &mut trial)?
        }
        Condition::Spans {
            threshold, window, ..
        } => {
            let Some(asked) = Spans::of(tried.condition) else {
                anyhow::bail!("a span rule has a span search");
            };
            let value = spanned(data, tried, &asked, *threshold, (now, budgets), &mut trial)?;
            let firing = Firing::counted(0, (value, *threshold, window.minutes()), now, None);
            Some((firing, own(tried.condition)))
        }
        Condition::LogCount {
            threshold, window, ..
        } => {
            let Some(count) = log_count(tried.condition) else {
                anyhow::bail!("a log.count rule has a log search");
            };
            let dir = crate::logs::dir(data);
            let (value, unscanned) =
                match super::log_count::read(&dir, tried.project.0, &count, now, budgets.logs)? {
                    LogRead::Counted(n) => (n, None),
                    LogRead::Cut {
                        partial,
                        unscanned_to_ns,
                    } => (partial, unscanned_to_ns.map(time::rfc3339)),
                };
            trial.value = Some(value);
            trial.threshold = Some(*threshold);
            trial.would_fire = value >= i64::from(*threshold);
            trial.unscanned_to = unscanned;
            let minutes = window.minutes();
            let firing = Firing::counted(0, (value, *threshold, minutes), now, None);
            Some((firing, own(tried.condition)))
        }
    };
    trial.notice = firing.map(|(firing, subject)| {
        let fired = fired(tried, (base, now), firing, subject);
        Notice::RuleFired(Box::new(fired)).chat(Some(tried.project.1), now)
    });
    Ok(trial)
}

/// Fills `trial` with what `asked`, the read of a span rule, gives, and
/// returns its number, which fires at `threshold`.
fn spanned(
    data: &Path,
    tried: &Tried,
    asked: &Spans,
    threshold: u32,
    (now, budgets): (Timestamp, &Budgets),
    trial: &mut Trial,
) -> Result<i64> {
    let dir = crate::traces::store::dir(data);
    let read = spans::read(&dir, tried.project.0, asked, now, budgets.spans)?;
    trial.value = Some(read.value);
    trial.threshold = Some(threshold);
    trial.spans = Some(read.spans);
    trial.would_fire =
        read.unscanned_to_ns.is_none() && asked.counted(&read) >= i64::from(threshold);
    trial.unscanned_to = read.unscanned_to_ns.map(time::rfc3339);
    Ok(read.value)
}

/// Fills `trial` with what a frequency read of `tried` gives, with every
/// count under the threshold exact, and returns the firing of the issue
/// its notice names.
fn frequent(
    c: &mut Connection,
    tried: &Tried,
    f: Frequency,
    now: Timestamp,
    budgets: &Budgets,
    trial: &mut Trial,
) -> Result<Option<(Firing, Subject)>> {
    let rule = tried.id.unwrap_or(0);
    let read = issues(c, budgets, |c| {
        frequency::read(c, (rule, tried.project.0), f, now, true)
    })?;
    let mut under = read.under;
    under.sort_by_key(|&(id, value)| (std::cmp::Reverse(value), id));
    under.truncate(NEAR);
    let over = titles(c, &read.over)?;
    let near = titles(c, &under)?;
    trial.threshold = Some(f.threshold);
    trial.would_fire = !over.is_empty();
    trial.value = over.first().or_else(|| near.first()).map(|m| m.value);
    trial.issues = Some(over);
    trial.near = Some(near);
    let minutes = u32::try_from(f.window_ms / 60_000).unwrap_or(u32::MAX);
    let value = trial.value.unwrap_or_default();
    Ok(
        named(c, trial.issues.iter().chain(&trial.near).flatten().next())?.map(|issue| {
            let firing = Firing::counted(0, (value, f.threshold, minutes), now, None);
            (firing, Subject::Frequent(issue))
        }),
    )
}

/// Runs `f` on `c` within the SQLite budget of `budgets`.
fn issues<T>(
    c: &mut Connection,
    budgets: &Budgets,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<T> {
    let passed = Arc::clone(&budgets.sqlite);
    compare::sqlite::within(c, move || passed(), f)?.ok_or_else(|| {
        anyhow::anyhow!(
            "the read ran out of its budget of {} s, as the evaluator's would",
            compare::sqlite::BUDGET.as_secs()
        )
    })
}

/// The issues of project `project` that `sql` lists for `filter` in the
/// 24 hours before `now`.
fn listed(
    c: &Connection,
    sql: &str,
    project: i64,
    filter: &EventFilter,
    now: Timestamp,
) -> rusqlite::Result<Vec<Matched>> {
    c.prepare_cached(sql)?
        .query_map(
            params![
                project,
                now - DAY_MS,
                frequency::levels(filter.level),
                filter.environment,
                LISTED
            ],
            |r| {
                Ok(Matched {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    value: 1,
                })
            },
        )?
        .collect()
}

/// Each of `counts` with its issue's title, left out when retention
/// deleted the issue.
fn titles(c: &Connection, counts: &[(i64, i64)]) -> Result<Vec<Matched>> {
    let mut out = Vec::with_capacity(counts.len());
    for &(id, value) in counts {
        if let Some((issue, _)) = frequency::issue(c, id)? {
            out.push(Matched {
                id,
                title: issue.title,
                value,
            });
        }
    }
    Ok(out)
}

/// The issue of `m`, which a notice names, None when there is none.
fn named(c: &Connection, m: Option<&Matched>) -> Result<Option<Issue>> {
    match m {
        Some(m) => Ok(frequency::issue(c, m.id)?.map(|(issue, _)| issue)),
        None => Ok(None),
    }
}

/// The notice `tried` would send for `firing` about `subject`.
fn fired(tried: &Tried, (base, now): (&str, Timestamp), firing: Firing, subject: Subject) -> Fired {
    let (query, link) = match (&subject, tried.condition) {
        (
            Subject::Logs,
            Condition::LogCount {
                query,
                level,
                window,
                ..
            },
        ) => (
            query.clone(),
            logs_link(
                base,
                tried.project.1,
                (query.as_deref(), *level),
                (now - window.ms(), now),
            ),
        ),
        (Subject::Spans(_), Condition::Spans { query, .. }) => {
            (query.clone(), rule_link(base, tried.id))
        }
        (subject, _) => (
            None,
            format!("{base}/ui/issues/{}", subject.issue().map_or(0, |i| i.id)),
        ),
    };
    Fired {
        rule: FiredRule {
            id: tried.id.unwrap_or(0),
            name: tried.name.to_owned(),
            kind: tried.condition.kind().as_str(),
            severity: tried.severity,
            query,
        },
        firing,
        subject,
        link,
    }
}

/// The issues of project `?1` first seen since `?2`, of a level in `?3`
/// and, when `?4` is set, with an event of that environment: up to `?5`,
/// the newest first.
pub(crate) const NEW: &str = "SELECT id, title FROM issues INDEXED BY issues_project_sorts
     WHERE project_id=?1 AND last_seen>=?2 AND first_seen>=?2
       AND (?3 IS NULL OR instr(?3, ','||level||',')>0)
       AND (?4 IS NULL OR EXISTS (SELECT 1 FROM issue_tags
             WHERE key='environment' AND value=?4 AND issue_id=issues.id))
     ORDER BY first_seen DESC LIMIT ?5";

/// As [`NEW`], the issues that regressed since `?2`.
pub(crate) const REGRESSED: &str = "SELECT id, title FROM issues INDEXED BY issues_project_sorts
     WHERE project_id=?1 AND last_seen>=?2 AND regressed_at>=?2
       AND (?3 IS NULL OR instr(?3, ','||level||',')>0)
       AND (?4 IS NULL OR EXISTS (SELECT 1 FROM issue_tags
             WHERE key='environment' AND value=?4 AND issue_id=issues.id))
     ORDER BY regressed_at DESC LIMIT ?5";

#[cfg(test)]
#[path = "trial_tests.rs"]
mod tests;
