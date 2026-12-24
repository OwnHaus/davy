//! A person's changes from the web UI, as the writer applies them: making
//! a rule live with the channels it tells, pausing and resuming it, and
//! opening or forgetting an issue's ticket by hand. Each lands with the
//! person's ledger row in its transaction, the row saying what the CLI's
//! row of the same change says. See "Web UI" under "Alert rules and
//! integrations" in docs/design.md.

use super::{
    Targets, cli,
    store::{self, Stored},
    words::{self, quoted},
};
use crate::{alert::ticket, ledger};
use anyhow::Result;
use rusqlite::Connection;
use std::sync::{Arc, OnceLock};

/// One change by `by`, a person's e-mail. The writer applies it at its
/// own now, so a change is never older than one applied before it, and
/// leaves what the ledger row says of it in `reply`, as a job returns
/// only whether it was done.
pub struct Job {
    pub by: String,
    pub change: Change,
    pub reply: Arc<OnceLock<Said>>,
}

pub enum Change {
    /// Makes rule `id` live, from a draft or paused, telling `to`.
    Live { id: i64, to: Targets },
    /// Pauses live rule `id`.
    Pause { id: i64 },
    /// Makes paused rule `id` live again with the channels it tells.
    Resume { id: i64 },
    /// Opens a ticket for `issue` on tracker channel `channel`; `base` is
    /// the server's public URL, which the ticket links the issue under.
    Open {
        issue: i64,
        channel: i64,
        base: String,
    },
    /// Forgets the open ticket of `issue` in `channel`.
    Unlink { issue: i64, channel: i64 },
}

impl Change {
    /// The ledger's action of the change.
    #[must_use]
    pub fn action(&self) -> &'static str {
        match self {
            Self::Live { .. } => "rule_live",
            Self::Pause { .. } => "rule_pause",
            Self::Resume { .. } => "rule_resume",
            Self::Open { .. } => "tracker_open",
            Self::Unlink { .. } => "tracker_unlink",
        }
    }
}

/// How a change ended, and what its ledger row says of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub outcome: std::result::Result<(), String>,
    pub what: ledger::describe::What,
}

/// Applies `job` at `at` in the writer's transaction. The inner error is
/// a refusal, which took back nothing, as every check runs before the
/// first write.
pub fn apply(c: &Connection, job: &Job, at: i64) -> Result<std::result::Result<(), String>> {
    let said = match &job.change {
        Change::Live { id, to } => {
            let made = store::make_live(c, *id, Some(to), at)?;
            rule(
                c,
                *id,
                at,
                made.as_ref().map(|was| (was, 0)),
                |name| match &made {
                    Ok(was) => format!(
                        "made {name} live: {}, telling {}",
                        words::of(&was.rule.condition),
                        cli::channels(to)
                    ),
                    Err(_) => format!("made {name} live"),
                },
            )?
        }
        Change::Pause { id } => {
            let paused = store::pause(c, *id, at)?;
            let was = paused.as_ref().map(|(was, dropped)| (was, *dropped));
            rule(c, *id, at, was, |name| format!("paused {name}"))?
        }
        Change::Resume { id } => {
            let resumed = store::resume(c, *id, at)?;
            let was = resumed.as_ref().map(|was| (was, 0));
            rule(c, *id, at, was, |name| format!("resumed {name}"))?
        }
        Change::Open {
            issue,
            channel,
            base,
        } => {
            let opened = ticket::open(c, (*issue, *channel), &job.by, base, at)?;
            tracked(c, (*issue, *channel), opened, "opened a ticket in")?
        }
        Change::Unlink { issue, channel } => {
            let forgot = ticket::unlink(c, (*issue, *channel))?;
            tracked(c, (*issue, *channel), forgot, "forgot the ticket in")?
        }
    };
    let outcome = said.outcome.clone();
    drop(job.reply.set(said));
    Ok(outcome)
}

/// What the ledger says of a change to rule `id` that ended as `was`: the
/// rule as it was with the PagerDuty resolves a full outbox dropped, or
/// why not. A refusal names the rule as it is, when there is one, or
/// `rule 7`.
fn rule(
    c: &Connection,
    id: i64,
    now: i64,
    was: std::result::Result<(&Stored, usize), &String>,
    summary: impl FnOnce(&str) -> String,
) -> Result<Said> {
    let looked;
    let (found, dropped) = if let Ok((was, dropped)) = was {
        (Some(was), dropped)
    } else {
        looked = store::get(c, id, now)?;
        (looked.as_ref(), 0)
    };
    let name = found.map_or_else(|| format!("rule {id}"), |s| quoted(s.rule.name.as_str()));
    Ok(Said {
        outcome: was.map(drop).map_err(Clone::clone),
        what: ledger::describe::What {
            project: found.map(|s| s.slug.clone()),
            target: Some(format!("alert rule {id}")),
            summary: summary(&name) + &cli::lost(dropped),
            ..ledger::describe::What::default()
        },
    })
}

/// What the ledger says of a by-hand change to the ticket of `issue` in
/// `channel` that ended as `ended`: `opened a ticket in GitHub` with the
/// issue's project, or the issue and channel alone on a refusal.
fn tracked(
    c: &Connection,
    (issue, channel): (i64, i64),
    ended: std::result::Result<ticket::About, String>,
    verb: &str,
) -> Result<Said> {
    let (project, tracker) = match &ended {
        Ok(about) if about.kind == crate::alert::Kind::GitHub => {
            (Some(about.slug.clone()), "GitHub")
        }
        Ok(about) => (Some(about.slug.clone()), "Linear"),
        Err(_) => (project_of(c, issue)?, "a tracker"),
    };
    Ok(Said {
        outcome: ended.map(drop),
        what: ledger::describe::What {
            project,
            issue: Some(issue),
            target: Some(format!("channel {channel}")),
            summary: format!("{verb} {tracker}"),
        },
    })
}

/// The slug of the project of `issue`, if there is one.
fn project_of(c: &Connection, issue: i64) -> Result<Option<String>> {
    use rusqlite::OptionalExtension as _;
    Ok(c.prepare_cached(
        "SELECT p.slug FROM issues i JOIN projects p ON p.id=i.project_id WHERE i.id=?1",
    )?
    .query_row([issue], |r| r.get(0))
    .optional()?)
}

/// Sets what `row` says to what the change said, keeping the reason of a
/// refusal at its end as [`ledger::Entry::of_result`] put it.
pub fn noted(job: &Job, row: &mut ledger::Entry) {
    let Some(said) = job.reply.get() else {
        return;
    };
    row.project.clone_from(&said.what.project);
    row.issue = said.what.issue;
    row.target.clone_from(&said.what.target);
    row.summary = match &said.outcome {
        Ok(()) => said.what.summary.clone(),
        Err(why) => format!("{}; {why}", said.what.summary),
    };
}

#[cfg(test)]
#[path = "person_tests.rs"]
mod tests;
