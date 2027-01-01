//! The writer's part of the evaluator: the job one pass found, applied in
//! one transaction that decides again from what the store holds. A rule
//! removed or paused since the read is skipped, a firing opens only when
//! none is open for its rule and subject, and a firing closes after the
//! hold. See "The writer's part" and "Closing" in docs/design.md.

use super::{
    Condition, Outcome, State, frequency,
    store::{self, Stored},
    writer::{OnEvents, sent_in_hour},
};
use crate::{
    alert::{
        Notice,
        fired::{Fired, Firing, Rule as FiredRule, Subject},
        rule_queue::Scope,
    },
    event::Timestamp,
    logs::LogLevel,
};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};

/// A firing closes after its count was under the threshold for its
/// rule's window, and this long at least.
pub const HOLD_MS: i64 = 5 * 60_000;

/// What one pass read at `at`, rule by rule.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub at: Timestamp,
    pub rules: Vec<(i64, Reading)>,
}

/// What a pass read of one rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading {
    /// The read was cut or not reached: it proves nothing.
    Cut,
    Frequency(frequency::Read),
    /// The number of a rule about no issue, in the unit of its threshold:
    /// the logs that matched in the window, or the measure of its spans.
    Rule(i64),
}

/// A firing open when the job is applied.
struct Open {
    id: i64,
    /// 0 for a rule's own firing, a log count's or a span rule's.
    issue: i64,
    opened_at: Timestamp,
    under_since: Option<Timestamp>,
    value: i64,
    sent: bool,
}

/// The rule a job is applied to, with where its notices go.
struct Applied<'a> {
    stored: Stored,
    scope: Scope,
    threshold: u32,
    window_ms: i64,
    base: &'a str,
    /// What the rule may still send in this hour, read once a job, at its
    /// first firing that would send.
    room: Option<u32>,
}

/// Applies `found`. A writer without rules on events (`rules` is None, as
/// in tests of other things) applies nothing.
pub fn apply(c: &Connection, found: &Found, rules: Option<&OnEvents>) -> Result<()> {
    let Some(rules) = rules else {
        return Ok(());
    };
    let at = found.at;
    for (id, reading) in &found.rules {
        let stored = match store::get(c, *id, at) {
            Ok(Some(stored)) => stored,
            Ok(None) => continue,
            Err(e) => {
                crate::self_report::warn(
                    "rules",
                    format!(
                        "rule {id} is not evaluated, as Davy cannot read what is stored: {e:#}"
                    ),
                );
                continue;
            }
        };
        if stored.rule.state == State::Paused {
            continue;
        }
        if *reading == Reading::Cut {
            c.prepare_cached("UPDATE rules SET cut_at=?2 WHERE id=?1")?
                .execute(params![id, at])?;
            continue;
        }
        let (threshold, window_ms) = match &stored.rule.condition {
            Condition::IssueFrequency {
                threshold, window, ..
            }
            | Condition::LogCount {
                threshold, window, ..
            }
            | Condition::Spans {
                threshold, window, ..
            } => (*threshold, window.ms()),
            _ => continue,
        };
        let scope = Scope::read(c, stored.project, Some(stored.slug.clone()))?;
        let mut rule = Applied {
            stored,
            scope,
            threshold,
            window_ms,
            base: rules.base(),
            room: None,
        };
        let capped = match reading {
            Reading::Frequency(read) => {
                rule.frequency(c, read, at)?;
                read.capped
            }
            Reading::Rule(value) => {
                rule.own(c, *value, at)?;
                false
            }
            Reading::Cut => false,
        };
        c.prepare_cached(
            "UPDATE rules SET evaluated_at=?2, cut_at=NULL, capped_at=iif(?3, ?2, NULL) WHERE id=?1",
        )?
        .execute(params![id, at, capped])?;
    }
    Ok(())
}

impl Applied<'_> {
    /// Applies what a frequency rule read: a firing of an issue that is no
    /// longer unresolved closes, one over the threshold stays open, one
    /// under it holds, and an issue over it without a firing opens one.
    fn frequency(&mut self, c: &Connection, read: &frequency::Read, at: Timestamp) -> Result<()> {
        let open = open(c, self.stored.id)?;
        let over: HashMap<i64, i64> = read.over.iter().copied().collect();
        let under: HashSet<i64> = read.under.iter().map(|(i, _)| *i).collect();
        for f in &open {
            let issue = frequency::issue(c, f.issue)?;
            match (issue, over.get(&f.issue)) {
                (Some((issue, true)), Some(&value)) => self.again(c, f, Some(issue), value, at)?,
                (Some((_, true)), None) if !under.contains(&f.issue) => {}
                (Some((issue, true)), None) => self.under(c, f, Some(issue), at)?,
                (issue, _) => self.close(c, f, issue.map(|(i, _)| i), at)?,
            }
        }
        let opened: HashSet<i64> = open.iter().map(|f| f.issue).collect();
        for &(id, value) in &read.over {
            if opened.contains(&id) {
                continue;
            }
            if let Some((issue, true)) = frequency::issue(c, id)? {
                self.open(c, Some(issue), value, at)?;
            }
        }
        Ok(())
    }

    /// Applies what a rule about no issue read.
    fn own(&mut self, c: &Connection, value: i64, at: Timestamp) -> Result<()> {
        let open = open(c, self.stored.id)?;
        let above = value >= i64::from(self.threshold);
        match open.first() {
            Some(f) if above => self.again(c, f, None, value, at),
            Some(f) => self.under(c, f, None, at),
            None if above => self.open(c, None, value, at),
            None => Ok(()),
        }
    }

    /// A firing read over its threshold again: its hold starts over. One
    /// the rule did not send, as it was suppressed or a draft's, closes
    /// without a word and a firing of `value` that is sent opens instead,
    /// once the rule would send it: live, reaching a target and under its
    /// hourly cap.
    fn again(
        &mut self,
        c: &Connection,
        f: &Open,
        issue: Option<crate::alert::Issue>,
        value: i64,
        at: Timestamp,
    ) -> Result<()> {
        if !f.sent && self.stored.rule.state == State::Live {
            let outcome = self.outcome(c, at)?;
            if outcome == Outcome::Sent {
                c.prepare_cached("UPDATE rule_firings SET closed_at=?2 WHERE id=?1")?
                    .execute(params![f.id, at])?;
                return self.insert(c, issue, value, at, outcome);
            }
        }
        over(c, f)
    }

    /// A firing read under its threshold: it starts its hold, or closes
    /// once the hold has lasted the window, [`HOLD_MS`] at least.
    fn under(
        &mut self,
        c: &Connection,
        f: &Open,
        issue: Option<crate::alert::Issue>,
        at: Timestamp,
    ) -> Result<()> {
        match f.under_since {
            None => {
                c.prepare_cached("UPDATE rule_firings SET under_since=?2 WHERE id=?1")?
                    .execute(params![f.id, at])?;
                Ok(())
            }
            Some(since) if at - since >= self.window_ms.max(HOLD_MS) => self.close(c, f, issue, at),
            Some(_) => Ok(()),
        }
    }

    /// Closes `f` at `at`, and tells the rule's targets it is over when it
    /// told them it fired. A frequency firing whose issue is gone has
    /// nothing left to name, so only its PagerDuty targets hear, by the
    /// bare resolve that closes the incident it opened there.
    fn close(
        &mut self,
        c: &Connection,
        f: &Open,
        issue: Option<crate::alert::Issue>,
        at: Timestamp,
    ) -> Result<()> {
        c.prepare_cached("UPDATE rule_firings SET closed_at=?2 WHERE id=?1")?
            .execute(params![f.id, at])?;
        let subject = match issue {
            Some(issue) => Subject::Frequent(issue),
            None if f.issue == 0 => own(&self.stored.rule.condition),
            // An issue row gone while its firing is open: every delete of
            // Davy's (error retention, `discard --undo`, project removal)
            // takes the firings with the issue, so only a store edited by
            // hand with foreign keys off gets here.
            None if f.sent => {
                return self
                    .scope
                    .closed(c, self.stored.rule.targets.ids(), f.id, at);
            }
            None => return Ok(()),
        };
        if f.sent {
            let firing = self.firing(f.id, f.value, f.opened_at, Some(at));
            let notice = Notice::RuleResolved(Box::new(self.fired(firing, subject, f.opened_at)));
            self.scope
                .fired(c, self.stored.rule.targets.ids(), &notice, at)?;
        }
        Ok(())
    }

    /// Opens a firing of `value` for `issue`, or for the rule itself, and
    /// queues `rule.fired` when the rule sends it.
    fn open(
        &mut self,
        c: &Connection,
        issue: Option<crate::alert::Issue>,
        value: i64,
        at: Timestamp,
    ) -> Result<()> {
        let outcome = self.outcome(c, at)?;
        self.insert(c, issue, value, at, outcome)
    }

    /// What a firing the rule opens at `at` does: a draft's is only
    /// recorded, one that reaches no target or passes the hourly cap is
    /// suppressed, and one sent takes a place under the cap. The cap is
    /// read once a job and counted here, so a flood of firings does not
    /// read the rule's hour again for each.
    fn outcome(&mut self, c: &Connection, at: Timestamp) -> Result<Outcome> {
        let s = &self.stored;
        if s.rule.state == State::Draft {
            return Ok(Outcome::Draft);
        }
        if !self.scope.reaches(s.rule.targets.ids()) {
            return Ok(Outcome::Suppressed);
        }
        let per_hour = s.rule.max_per_hour;
        let room = match self.room {
            Some(room) => room,
            None => per_hour.saturating_sub(sent_in_hour(c, s.id, per_hour, at)?),
        };
        self.room = Some(room.saturating_sub(1));
        Ok(if room == 0 {
            Outcome::Suppressed
        } else {
            Outcome::Sent
        })
    }

    /// Inserts the firing [`Applied::open`] opens, with `outcome`.
    fn insert(
        &mut self,
        c: &Connection,
        issue: Option<crate::alert::Issue>,
        value: i64,
        at: Timestamp,
        outcome: Outcome,
    ) -> Result<()> {
        let s = &self.stored;
        let targets = s.rule.targets.ids();
        let id: i64 = c
            .prepare_cached(
                "INSERT INTO rule_firings(rule_id,issue_id,opened_at,value,outcome)
                 VALUES (?1,?2,?3,?4,?5) RETURNING id",
            )?
            .query_row(
                params![
                    s.id,
                    issue.as_ref().map(|i| i.id),
                    at,
                    value,
                    outcome.as_str()
                ],
                |r| r.get(0),
            )?;
        if outcome == Outcome::Sent {
            let subject = issue.map_or_else(|| own(&s.rule.condition), Subject::Frequent);
            let firing = self.firing(id, value, at, None);
            let notice = Notice::RuleFired(Box::new(self.fired(firing, subject, at)));
            self.scope.fired(c, targets, &notice, at)?;
        }
        Ok(())
    }

    fn firing(&self, id: i64, value: i64, opened: Timestamp, closed: Option<Timestamp>) -> Firing {
        let minutes = u32::try_from(self.window_ms / 60_000).unwrap_or(u32::MAX);
        Firing::counted(id, (value, self.threshold, minutes), opened, closed)
    }

    /// The notice of `firing`, opened at `opened`, about `subject`, with
    /// its link.
    fn fired(&self, firing: Firing, subject: Subject, opened: Timestamp) -> Fired {
        let s = &self.stored;
        let (query, link) = match (&subject, &s.rule.condition) {
            (Subject::Logs, Condition::LogCount { query, level, .. }) => (
                query.clone(),
                logs_link(
                    self.base,
                    &s.slug,
                    (query.as_deref(), *level),
                    (opened - self.window_ms, opened),
                ),
            ),
            (Subject::Spans(_), Condition::Spans { query, .. }) => {
                (query.clone(), rule_link(self.base, Some(s.id)))
            }
            (subject, _) => (
                None,
                format!(
                    "{}/ui/issues/{}",
                    self.base,
                    subject.issue().map_or(0, |i| i.id)
                ),
            ),
        };
        Fired {
            rule: FiredRule {
                id: s.id,
                name: s.rule.name.as_str().to_owned(),
                kind: s.rule.condition.kind().as_str(),
                severity: s.rule.severity,
                query,
            },
            firing,
            subject,
            link,
        }
    }
}

/// What a firing of a rule about no issue is about.
pub(super) fn own(condition: &Condition) -> Subject {
    match condition {
        Condition::Spans { measure, .. } => Subject::Spans(*measure),
        _ => Subject::Logs,
    }
}

/// The page of rule `id` in the web UI, which shows each firing of a span
/// rule with its window, or the list of rules for one not stored.
pub(super) fn rule_link(base: &str, id: Option<i64>) -> String {
    match id {
        Some(id) => format!("{base}/ui/rules/{id}"),
        None => format!("{base}/ui/rules"),
    }
}

/// The log search of a log count's window `(since, until)` in the web
/// UI: the window before the firing opened, as its count was read.
pub(super) fn logs_link(
    base: &str,
    slug: &str,
    (query, level): (Option<&str>, Option<LogLevel>),
    (since, until): (Timestamp, Timestamp),
) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.append_pair("project", slug);
    if let Some(text) = query {
        q.append_pair("q", text);
    }
    if let Some(level) = level {
        q.append_pair("level", level_name(level));
    }
    q.append_pair("from", &since.saturating_mul(1_000_000).to_string());
    q.append_pair("to", &until.saturating_mul(1_000_000).to_string());
    format!("{base}/ui/logs?{}", q.finish())
}

/// A log level as the log search of the web UI names it.
fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Trace => "trace",
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warn => "warn",
        LogLevel::Error => "error",
        LogLevel::Fatal => "fatal",
    }
}

/// A firing read over its threshold again: its hold starts over.
fn over(c: &Connection, f: &Open) -> Result<()> {
    if f.under_since.is_some() {
        c.prepare_cached("UPDATE rule_firings SET under_since=NULL WHERE id=?1")?
            .execute([f.id])?;
    }
    Ok(())
}

/// The open firings of rule `rule`, through `rule_firings_open`.
fn open(c: &Connection, rule: i64) -> Result<Vec<Open>> {
    Ok(c.prepare_cached(OPEN)?
        .query_map([rule], |r| {
            Ok(Open {
                id: r.get(0)?,
                issue: r.get(1)?,
                opened_at: r.get(2)?,
                under_since: r.get(3)?,
                value: r.get(4)?,
                sent: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// The open firings of rule `?1`.
pub(crate) const OPEN: &str =
    "SELECT id, coalesce(issue_id, 0), opened_at, under_since, value, outcome='sent'
     FROM rule_firings INDEXED BY rule_firings_open WHERE rule_id=?1 AND closed_at IS NULL";

#[cfg(test)]
#[path = "apply_tests.rs"]
mod tests;
