//! An agent's changes to alert rules over MCP, as the writer applies them:
//! a draft of its own that expires, and the removal of one. A call of
//! `/mcp` hands its change to the writer with the call's ledger row, so a
//! change never lands without its row. An agent never makes a rule live,
//! names a target or touches a rule it did not draft; a person does that
//! with `davy rule`. See "MCP tools" under "Alert rules and integrations"
//! in docs/design.md.

use super::{
    Rule, State,
    store::{self, Stored},
    words::{self, quoted},
};
use crate::{access::Actor, ledger};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _, params};
use std::sync::{Arc, OnceLock};

/// Drafts made over MCP that a project holds at most, of every token and
/// the admin token together, on top of the rules a person may add.
pub const MAX_DRAFTS: i64 = 10;
/// Days a draft made over MCP lives, unless a person makes it live.
pub const DRAFT_DAYS: i64 = 14;
const DAY_MS: i64 = 86_400_000;
/// The longest rule name a ledger summary quotes.
const MAX_NAME: usize = 40;

/// One change by `by` at `at`. The writer leaves what the change gave in
/// `reply`, as a job returns only whether it was done.
pub struct Job {
    pub by: Actor,
    pub at: i64,
    pub change: Change,
    pub reply: Arc<OnceLock<Applied>>,
}

pub enum Change {
    /// Adds `rule`, a draft without targets, to the project `project`.
    Draft { project: String, rule: Rule },
    /// Starts to remove draft `id`: pauses it and deletes a batch of its
    /// firings, and the rule with them when none is left.
    Remove { id: i64 },
    /// Deletes the next batch of the firings of draft `id` that
    /// [`Change::Remove`] started on, and the rule once none is left.
    Forget { id: i64 },
}

/// What a change did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    pub id: i64,
    /// The project's slug.
    pub slug: String,
    pub name: String,
    pub in_words: String,
    pub expires_at: Option<i64>,
    /// The rule is gone, its firings with it.
    pub gone: bool,
}

/// What a change gave, or why it was refused. A refusal took back nothing,
/// as every check runs before the first write.
pub type Applied = std::result::Result<Done, String>;

/// Applies `job` in the writer's transaction. The inner error is a
/// refusal.
pub fn apply(c: &Connection, job: &Job) -> Result<std::result::Result<(), String>> {
    let result = match &job.change {
        Change::Draft { project, rule } => draft(c, &job.by, job.at, project, rule)?,
        Change::Remove { id } => remove(c, &job.by, job.at, *id)?,
        Change::Forget { id } => forget(c, &job.by, *id)?,
    };
    let done = result.as_ref().map(drop).map_err(Clone::clone);
    drop(job.reply.set(result));
    Ok(done)
}

/// The drafts made over MCP of project ?1 that have not expired at ?2,
/// read through `rules_project`.
pub(super) const DRAFTS: &str = "SELECT count(*) FROM rules WHERE project_id=?1 AND expires_at>?2";

/// Adds `rule` to `slug` as `by` at `at`, with the token that made it and
/// an expiry, or why not: no such project, a rule that is not a draft or
/// names a target, and [`MAX_DRAFTS`]. How many rules the project holds is
/// not asked, as a draft takes none of a person's room.
fn draft(c: &Connection, by: &Actor, at: i64, slug: &str, rule: &Rule) -> Result<Applied> {
    if rule.state != State::Draft || !rule.targets.ids().is_empty() {
        return Ok(Err(
            "an agent drafts a rule without channels; a person makes it live".to_owned(),
        ));
    }
    let project = match crate::store::live_project(c, slug)? {
        Ok(project) => project,
        Err(why) => return Ok(Err(why)),
    };
    let drafts: i64 = c
        .prepare_cached(DRAFTS)?
        .query_row(params![project, at], |r| r.get(0))?;
    if drafts >= MAX_DRAFTS {
        return Ok(Err(format!(
            "{slug} holds {MAX_DRAFTS} drafts made over MCP, the most it may: remove one with rule_remove, or wait until one expires"
        )));
    }
    let id = store::insert(c, project, rule, by.name(), at)?;
    let expires_at = at.saturating_add(DRAFT_DAYS.saturating_mul(DAY_MS));
    c.prepare_cached("UPDATE rules SET token_id=?2, expires_at=?3 WHERE id=?1")?
        .execute(params![id, token(by), expires_at])?;
    Ok(Ok(Done {
        id,
        slug: slug.to_owned(),
        name: rule.name.as_str().to_owned(),
        in_words: words::of(&rule.condition),
        expires_at: Some(expires_at),
        gone: false,
    }))
}

/// The agent token of `by`, none for the admin token.
fn token(by: &Actor) -> Option<i64> {
    match by {
        Actor::Admin => None,
        Actor::Token { id, .. } => Some(*id),
    }
}

/// Whether rule ?1 is a draft made over MCP by token ?2, or by the admin
/// token when ?2 is null: only such a draft has an expiry while it is
/// one, as making a rule live clears it, and no live rule is one. Read by
/// the rule's key.
pub(super) const OWNED: &str =
    "SELECT expires_at IS NOT NULL AND token_id IS ?2 AND state<>'live' FROM rules WHERE id=?1";

/// Starts to remove rule `id` for `by` at `at`, or why not: it is not
/// shown, or it is not a draft `by` made over MCP. The draft expires at
/// `at`, so from now on it is not shown, counted or read, and the sweep
/// deletes what the batches of this call leave.
fn remove(c: &Connection, by: &Actor, at: i64, id: i64) -> Result<Applied> {
    let Some(found) = store::get(c, id, at)? else {
        return Ok(Err(format!("no rule {id}")));
    };
    if !owned(c, by, id)?.unwrap_or(false) {
        return Ok(Err(format!(
            "rule {id} is not a draft this token made over MCP: a person removes it with davy rule remove {id}"
        )));
    }
    if let Err(why) = store::removing(c, id, at)? {
        return Ok(Err(why));
    }
    c.prepare_cached("UPDATE rules SET expires_at=?2 WHERE id=?1")?
        .execute(params![id, at])?;
    let gone = store::delete_some(c, id)?;
    Ok(Ok(done(&found, gone)))
}

/// The drafts made over MCP by the token named ?1 that have not expired
/// at ?2, found through the token's unique name. `rules` holds a few
/// dozen rows a project, so they are read from all of it, as the sweep
/// reads expired drafts.
pub(super) const COUNT_OF: &str = "SELECT count(*) FROM rules WHERE token_id=(SELECT id FROM agent_tokens WHERE name=?1) AND expires_at>?2";
/// Expires the drafts [`COUNT_OF`] counts at ?2.
pub(super) const EXPIRE_OF: &str = "UPDATE rules SET expires_at=?2 WHERE token_id=(SELECT id FROM agent_tokens WHERE name=?1) AND expires_at>?2";

/// The drafts the token named `name` made over MCP that have not expired
/// at `at`.
pub fn drafts_of(c: &Connection, name: &str, at: i64) -> Result<i64> {
    Ok(c.prepare_cached(COUNT_OF)?
        .query_row(params![name, at], |r| r.get(0))?)
}

/// Expires at `at` the drafts the token named `name` made over MCP, as it
/// is revoked, so they stop counting and the sweep deletes them.
pub fn revoked(c: &Connection, name: &str, at: i64) -> Result<()> {
    c.prepare_cached(EXPIRE_OF)?.execute(params![name, at])?;
    Ok(())
}

/// Whether rule `id` is a draft `by` made over MCP, none when there is no
/// such rule.
fn owned(c: &Connection, by: &Actor, id: i64) -> Result<Option<bool>> {
    Ok(c.prepare_cached(OWNED)?
        .query_row(params![id, token(by)], |r| r.get(0))
        .optional()?)
}

/// Goes on removing rule `id` for `by`. A rule already gone is done; one
/// a person made live since is refused and kept.
fn forget(c: &Connection, by: &Actor, id: i64) -> Result<Applied> {
    let gone = match owned(c, by, id)? {
        None => true,
        Some(false) => return Ok(Err(format!("rule {id} is no draft of this token now"))),
        Some(true) => store::delete_some(c, id)?,
    };
    Ok(Ok(Done {
        id,
        gone,
        ..Done::default()
    }))
}

fn done(found: &Stored, gone: bool) -> Done {
    Done {
        id: found.id,
        slug: found.slug.clone(),
        name: found.rule.name.as_str().to_owned(),
        in_words: words::of(&found.rule.condition),
        expires_at: found.expires_at,
        gone,
    }
}

/// `row`, the ledger row of `job` once the writer applied it, naming the
/// rule the change was about: its project, its id, which a draft has only
/// now, and its name as stored. A refused change keeps the row the call
/// described.
pub fn noted(job: &Job, row: &mut ledger::Entry) {
    let Some(Ok(done)) = job.reply.get() else {
        return;
    };
    let name = quoted(&ledger::cut(&done.name, MAX_NAME));
    row.project = Some(done.slug.clone());
    row.target = Some(format!("alert rule {}", done.id));
    row.summary = match job.change {
        Change::Draft { .. } => format!("drafted {name}: {}", done.in_words),
        Change::Remove { .. } | Change::Forget { .. } if done.gone => {
            format!("removed draft {name}")
        }
        Change::Remove { .. } | Change::Forget { .. } => {
            format!("took back draft {name}; its firings go in batches")
        }
    };
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
