//! Rules in SQLite: migration 43 and every change of a rule, each in the
//! caller's transaction (`docs/design.md`, "Storage" under "Alert rules
//! and integrations"). What a rule shows is read in [`super::read`].
//!
//! A rule's condition is stored as the JSON of its [`Params`] and read
//! back through [`Condition::parse`], so SQL never parses it.

use super::{Condition, Name, Params, Rule, Severity, State, Targets};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension as _, Row, params};

/// The rules, the channels each tells, and what each fired, with the
/// column of `notifications` that joins a delivery to its firing and the
/// setting of a channel that hears of issues through rules only.
///
/// Every table is new and both columns are nullable or defaulted, so the
/// migration costs no time on a large store. The one index on an old
/// table, `notifications_firing`, is partial on a column that is null in
/// every row it finds, and `notifications` holds the outbox's recent rows
/// only, so it is built in one pass that writes nothing.
///
/// Beside the design's tables: `rules` takes `AUTOINCREMENT`, so the id of
/// a removed rule never names another one in a ledger row or a command a
/// person copies, and `rule_firings` too, as a delivery and the key of an
/// incident name a firing by its id. `rule_targets_channel` finds a channel's rules, for the
/// foreign key check when a channel goes and for `davy channel remove`.
/// `rule_firings_closed` finds the closed firings the sweeper deletes.
/// `notifications_firing` finds a firing's deliveries.
pub const MIGRATION: &str = "CREATE TABLE rules(id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL REFERENCES projects(id), name TEXT NOT NULL, state TEXT NOT NULL CHECK(state IN ('draft', 'live', 'paused')), kind TEXT NOT NULL, condition TEXT NOT NULL, severity TEXT NOT NULL, max_per_hour INTEGER NOT NULL, created_at INTEGER NOT NULL, created_by TEXT NOT NULL, token_id INTEGER, expires_at INTEGER, evaluated_at INTEGER, cut_at INTEGER, capped_at INTEGER);
CREATE INDEX rules_project ON rules(project_id, kind);
CREATE TABLE rule_targets(rule_id INTEGER NOT NULL REFERENCES rules(id), channel_id INTEGER NOT NULL REFERENCES channels(id), PRIMARY KEY(rule_id, channel_id)) WITHOUT ROWID;
CREATE INDEX rule_targets_channel ON rule_targets(channel_id);
CREATE TABLE rule_firings(id INTEGER PRIMARY KEY AUTOINCREMENT, rule_id INTEGER NOT NULL REFERENCES rules(id), issue_id INTEGER REFERENCES issues(id), opened_at INTEGER NOT NULL, closed_at INTEGER, under_since INTEGER, value INTEGER NOT NULL, outcome TEXT NOT NULL CHECK(outcome IN ('sent', 'draft', 'suppressed')));
CREATE UNIQUE INDEX rule_firings_open ON rule_firings(rule_id, coalesce(issue_id, 0)) WHERE closed_at IS NULL;
CREATE INDEX rule_firings_rule ON rule_firings(rule_id, id DESC);
CREATE INDEX rule_firings_issue ON rule_firings(issue_id) WHERE issue_id IS NOT NULL;
CREATE INDEX rule_firings_closed ON rule_firings(closed_at) WHERE closed_at IS NOT NULL;
ALTER TABLE notifications ADD COLUMN firing_id INTEGER;
CREATE INDEX notifications_firing ON notifications(firing_id) WHERE firing_id IS NOT NULL;
ALTER TABLE channels ADD COLUMN issues TEXT NOT NULL DEFAULT 'all' CHECK(issues IN ('all', 'rules'));";
/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "ALTER TABLE channels DROP COLUMN issues; DROP INDEX notifications_firing; ALTER TABLE notifications DROP COLUMN firing_id; DROP TABLE rule_firings; DROP TABLE rule_targets; DROP TABLE rules; DELETE FROM sqlite_sequence WHERE name IN ('rules', 'rule_firings');";

/// Days a closed firing is kept.
pub const FIRING_DAYS: i64 = 30;
/// The most firings [`delete_some`] deletes at a time, and of one kind
/// [`sweep`].
const SWEEP_BATCH: i64 = 1_000;

/// A rule as stored, with the project it belongs to and who made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub id: i64,
    pub project: i64,
    /// The project's slug.
    pub slug: String,
    pub rule: Rule,
    pub created_at: i64,
    /// A person's e-mail, the CLI, or a token by its name.
    pub created_by: String,
    pub expires_at: Option<i64>,
    pub evaluated_at: Option<i64>,
    pub cut_at: Option<i64>,
    pub capped_at: Option<i64>,
}

/// A rule [`without_channel`] took a channel from.
#[derive(Debug, PartialEq, Eq)]
pub struct Untold {
    pub id: i64,
    pub slug: String,
    pub name: String,
    /// It was live and told no other channel, so it is paused now.
    pub paused: bool,
}

/// The rules a person or an agent sees: not a draft past its expiry, and
/// not of a project being removed, whose rules the removal sweep deletes.
const SHOWN: &str = "SELECT r.id, r.project_id, p.slug, r.name, r.state, r.kind, r.condition,
     r.severity, r.max_per_hour, r.created_at, r.created_by, r.expires_at, r.evaluated_at,
     r.cut_at, r.capped_at
     FROM rules r JOIN projects p ON p.id=r.project_id
     WHERE (r.expires_at IS NULL OR r.expires_at>?2)
     AND r.project_id NOT IN (SELECT id FROM removed_projects)";

/// Rule `id` as of `now`, unless it is not shown, see [`SHOWN`].
pub fn get(c: &Connection, id: i64, now: i64) -> Result<Option<Stored>> {
    c.prepare_cached(&format!("{SHOWN} AND r.id=?1"))?
        .query_row(params![id, now], columns)
        .optional()?
        .map(|row| stored(c, row))
        .transpose()
}

/// The rules shown at `now` of `project`, or of every project, by id.
pub fn load(c: &Connection, project: Option<i64>, now: i64) -> Result<Vec<Stored>> {
    some(c, (project, None), now, -1)
}

/// The rules [`some`] reads: of project ?1 or of every project when it is
/// null, in state ?3 or in any when it is null, by id, at most ?4.
pub(super) const SOME: &str = "AND (?1 IS NULL OR r.project_id=?1) AND (?3 IS NULL OR r.state=?3)
     ORDER BY r.id LIMIT ?4";

/// The first `limit` rules shown at `now`, by id, of `project` or of
/// every project and in `state` or in any; a negative `limit` reads all.
pub fn some(
    c: &Connection,
    (project, state): (Option<i64>, Option<State>),
    now: i64,
    limit: i64,
) -> Result<Vec<Stored>> {
    let rows: Vec<Columns> = c
        .prepare_cached(&format!("{SHOWN} {SOME}"))?
        .query_map(
            params![project, now, state.map(State::as_str), limit],
            columns,
        )?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter().map(|row| stored(c, row)).collect()
}

/// A row of [`SHOWN`] before its text is parsed.
struct Columns {
    id: i64,
    project: i64,
    slug: String,
    name: String,
    state: String,
    kind: String,
    condition: String,
    severity: String,
    max_per_hour: u32,
    times: [Option<i64>; 4],
    created_at: i64,
    created_by: String,
}

fn columns(r: &Row<'_>) -> rusqlite::Result<Columns> {
    Ok(Columns {
        id: r.get(0)?,
        project: r.get(1)?,
        slug: r.get(2)?,
        name: r.get(3)?,
        state: r.get(4)?,
        kind: r.get(5)?,
        condition: r.get(6)?,
        severity: r.get(7)?,
        max_per_hour: r.get(8)?,
        created_at: r.get(9)?,
        created_by: r.get(10)?,
        times: [r.get(11)?, r.get(12)?, r.get(13)?, r.get(14)?],
    })
}

/// The rule of `row`, parsed as it was checked when it was stored, with
/// its targets by channel id.
fn stored(c: &Connection, row: Columns) -> Result<Stored> {
    let id = row.id;
    let bad = |what: &str, why: String| {
        anyhow::anyhow!("rule {id} has a stored {what} Davy cannot read: {why}")
    };
    let params: Params = serde_json::from_str(&row.condition)
        .with_context(|| format!("rule {id} has a stored condition Davy cannot read"))?;
    let targets: Vec<i64> = c
        .prepare_cached("SELECT channel_id FROM rule_targets WHERE rule_id=?1 ORDER BY channel_id")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let rule = Rule {
        name: Name::parse(&row.name).map_err(|e| bad("name", e))?,
        condition: Condition::parse(&row.kind, params).map_err(|e| bad("condition", e))?,
        targets: Targets::parse(targets).map_err(|e| bad("target", e))?,
        severity: Severity::parse(&row.severity).map_err(|e| bad("severity", e))?,
        max_per_hour: row.max_per_hour,
        state: State::parse(&row.state).map_err(|e| bad("state", e))?,
    };
    let [expires_at, evaluated_at, cut_at, capped_at] = row.times;
    Ok(Stored {
        id,
        project: row.project,
        slug: row.slug,
        rule,
        created_at: row.created_at,
        created_by: row.created_by,
        expires_at,
        evaluated_at,
        cut_at,
        capped_at,
    })
}

/// Adds `rule` to the project `slug` as `by` at `now`, and gives its id,
/// or why not: the project is unknown or being removed, it holds as many
/// rules, `log.count` rules or span rules as a project may, or a target is
/// no channel or a channel of another project.
pub fn add(
    c: &Connection,
    slug: &str,
    rule: &Rule,
    by: &str,
    now: i64,
) -> Result<std::result::Result<i64, String>> {
    let project = match crate::store::live_project(c, slug)? {
        Ok(project) => project,
        Err(why) => return Ok(Err(why)),
    };
    let kind = rule.condition.kind();
    if let Err(why) = room(c, (project, slug), kind)? {
        return Ok(Err(why));
    }
    if let Err(why) = tellable(c, (project, slug), kind, rule.targets.ids())? {
        return Ok(Err(why));
    }
    insert(c, project, rule, by, now).map(Ok)
}

/// Adds `rule` to `project` as `by` at `now`, and gives its id. It checks
/// nothing: [`add`] does, and a draft made over MCP has a limit of its own.
pub(super) fn insert(c: &Connection, project: i64, rule: &Rule, by: &str, now: i64) -> Result<i64> {
    c.prepare_cached(
        "INSERT INTO rules(project_id, name, state, kind, condition, severity, max_per_hour, created_at, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .execute(params![
        project,
        rule.name.as_str(),
        rule.state.as_str(),
        rule.condition.kind().as_str(),
        serde_json::to_string(&rule.condition.params())?,
        rule.severity.as_str(),
        rule.max_per_hour,
        now,
        by,
    ])?;
    let id = c.last_insert_rowid();
    set_targets(c, id, rule.targets.ids())?;
    Ok(id)
}

/// The rules of project ?1 that count toward its limits, and among them
/// the `log.count` rules and the span rules, through `rules_project`:
/// every rule but a draft made over MCP, which only such a draft has an
/// expiry. Those drafts have a limit of their own, so an agent never takes
/// a person's room.
pub(super) const COUNTED: &str = "SELECT count(*), count(CASE WHEN kind='log.count' THEN 1 END),
       count(CASE WHEN kind IN ('span.latency', 'span.error_rate') THEN 1 END) FROM rules
     WHERE project_id=?1 AND expires_at IS NULL";

/// Whether `project`, whose slug is `slug`, has room for one more rule of
/// `kind` that counts, see [`COUNTED`].
fn room(
    c: &Connection,
    (project, slug): (i64, &str),
    kind: super::condition::Kind,
) -> Result<std::result::Result<(), String>> {
    let (rules, log_counts, spans): (i64, i64, i64) = c
        .prepare_cached(COUNTED)?
        .query_row([project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(super::room(
        slug,
        usize::try_from(rules)?,
        (usize::try_from(log_counts)?, usize::try_from(spans)?),
        kind,
    ))
}

/// Whether a rule of `kind` of `project`, whose slug is `slug`, may tell
/// each of `ids`: a confirmed channel of that project or of every project,
/// and no tracker for a rule without an issue to open.
pub fn tellable(
    c: &Connection,
    (project, slug): (i64, &str),
    kind: super::condition::Kind,
    ids: &[i64],
) -> Result<std::result::Result<(), String>> {
    for &id in ids {
        let owner: Option<(Option<i64>, Option<String>, bool, String)> = c
            .prepare_cached(
                "SELECT ch.project_id, p.slug, ch.confirmed_at IS NOT NULL, ch.kind FROM channels ch
                 LEFT JOIN projects p ON p.id=ch.project_id WHERE ch.id=?1",
            )?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        match owner {
            None => return Ok(Err(format!("no channel {id}"))),
            Some((.., tracker))
                if !kind.has_issue() && (tracker == "github" || tracker == "linear") =>
            {
                let name = if tracker == "github" {
                    "GitHub"
                } else {
                    "Linear"
                };
                return Ok(Err(format!(
                    "channel {id} opens issues in {name}, so it takes rules about issues: {} has no issue to open",
                    kind.as_str()
                )));
            }
            Some((Some(of), other, ..)) if of != project => {
                let other = other.unwrap_or_else(|| format!("project {of}"));
                return Ok(Err(format!(
                    "channel {id} belongs to {other}, and the rule to {slug}"
                )));
            }
            Some((_, _, false, _)) => {
                return Ok(Err(format!(
                    "channel {id} waits for its recipient to confirm it: davy channel confirm {id} confirms it"
                )));
            }
            Some(_) => {}
        }
    }
    Ok(Ok(()))
}

fn set_targets(c: &Connection, id: i64, ids: &[i64]) -> Result<()> {
    c.prepare_cached("DELETE FROM rule_targets WHERE rule_id=?1")?
        .execute([id])?;
    for channel in ids {
        c.prepare_cached("INSERT INTO rule_targets(rule_id, channel_id) VALUES (?1, ?2)")?
            .execute(params![id, channel])?;
    }
    Ok(())
}

/// What rule `id` would tell once live, from a draft or a paused rule:
/// `to` when it is given, else the channels it tells now. Refused for no
/// such rule, a live one, no channel at all, and a channel it may not
/// tell, see [`tellable`].
pub fn live_targets(
    c: &Connection,
    id: i64,
    to: Option<&Targets>,
    now: i64,
) -> Result<std::result::Result<(Stored, Targets), String>> {
    let Some(found) = get(c, id, now)? else {
        return Ok(Err(format!("no rule {id}")));
    };
    if found.rule.state == State::Live {
        return Ok(Err(format!("rule {id} is live already")));
    }
    // A paused rule with an expiry is a draft whose removal stopped half
    // way, see [`resume`]: some of its firings may be gone, so it goes on
    // being removed rather than live with a part of its history.
    if found.rule.state == State::Paused && found.expires_at.is_some() {
        return Ok(Err(half_removed(id)));
    }
    if found.expires_at.is_some() {
        let project = (found.project, found.slug.as_str());
        if let Err(why) = room(c, project, found.rule.condition.kind())? {
            return Ok(Err(why));
        }
    }
    let targets = to.cloned().unwrap_or_else(|| found.rule.targets.clone());
    if targets.ids().is_empty() {
        return Ok(Err(format!(
            "rule {id} tells no channel: name one with --to CHANNEL"
        )));
    }
    if let Err(why) = tellable(
        c,
        (found.project, &found.slug),
        found.rule.condition.kind(),
        targets.ids(),
    )? {
        return Ok(Err(why));
    }
    Ok(Ok((found, targets)))
}

/// Makes rule `id` live with `to`, or with the channels it tells, see
/// [`live_targets`]. It keeps who made it, and a draft no longer expires.
/// The firings its draft has open close without a word, so the next pass
/// that reads the rule over its threshold opens one that is sent. Gives
/// the rule as it was.
pub fn make_live(
    c: &Connection,
    id: i64,
    to: Option<&Targets>,
    now: i64,
) -> Result<std::result::Result<Stored, String>> {
    let (found, targets) = match live_targets(c, id, to, now)? {
        Ok(found) => found,
        Err(why) => return Ok(Err(why)),
    };
    set_targets(c, id, targets.ids())?;
    c.prepare_cached("UPDATE rules SET state='live', expires_at=NULL WHERE id=?1")?
        .execute([id])?;
    c.prepare_cached(CLOSE_DRAFTS)?.execute(params![id, now])?;
    Ok(Ok(found))
}

/// Closes the open draft firings of rule `?1` at `?2`, through the index
/// of open firings, so weeks of closed drafts are not walked.
pub(crate) const CLOSE_DRAFTS: &str =
    "UPDATE rule_firings INDEXED BY rule_firings_open SET closed_at=?2
     WHERE rule_id=?1 AND closed_at IS NULL AND outcome='draft'";

/// Pauses live rule `id` at `now`, closing its open firings, as a paused
/// rule is not evaluated. Gives the rule as it was and how many PagerDuty
/// resolves a full outbox dropped.
pub fn pause(
    c: &Connection,
    id: i64,
    now: i64,
) -> Result<std::result::Result<(Stored, usize), String>> {
    let Some(found) = get(c, id, now)? else {
        return Ok(Err(format!("no rule {id}")));
    };
    match found.rule.state {
        State::Live => {}
        State::Paused => return Ok(Err(format!("rule {id} is paused already"))),
        State::Draft => {
            return Ok(Err(format!(
                "rule {id} is a draft, which sends nothing: davy rule remove {id} removes it"
            )));
        }
    }
    let dropped = paused(c, id, now)?;
    Ok(Ok((found, dropped)))
}

/// Pauses rule `id`, closing its firings and queueing the PagerDuty resolves
/// of those it told. Gives how many of those a full outbox dropped.
fn paused(c: &Connection, id: i64, now: i64) -> Result<usize> {
    let dropped = crate::alert::pagerduty::closing(c, id, now)?;
    c.prepare_cached("UPDATE rules SET state='paused' WHERE id=?1")?
        .execute([id])?;
    c.prepare_cached(
        "UPDATE rule_firings SET closed_at=?2 WHERE rule_id=?1 AND closed_at IS NULL",
    )?
    .execute(params![id, now])?;
    Ok(dropped)
}

/// Makes paused rule `id` live again with the channels it tells. Gives the
/// rule as it was.
pub fn resume(c: &Connection, id: i64, now: i64) -> Result<std::result::Result<Stored, String>> {
    let Some(found) = get(c, id, now)? else {
        return Ok(Err(format!("no rule {id}")));
    };
    match found.rule.state {
        // Only a draft made over MCP has an expiry, so this is one whose removal
        // stopped half way: live, it would expire and its agent could
        // take it back.
        State::Paused if found.expires_at.is_some() => Ok(Err(half_removed(id))),
        State::Paused if found.rule.targets.ids().is_empty() => Ok(Err(format!(
            "rule {id} tells no channel: davy rule live {id} --to CHANNEL makes it live"
        ))),
        State::Paused => {
            c.prepare_cached("UPDATE rules SET state='live' WHERE id=?1")?
                .execute([id])?;
            Ok(Ok(found))
        }
        State::Live => Ok(Err(format!("rule {id} is live already"))),
        State::Draft => Ok(Err(format!(
            "rule {id} is a draft: davy rule live {id} makes it live"
        ))),
    }
}

/// Why a draft whose removal stopped half way is neither resumed nor made
/// live.
fn half_removed(id: i64) -> String {
    format!("rule {id} is a draft whose removal stopped half way: davy rule remove {id} goes on")
}

/// Starts to remove rule `id`: pauses it, so no pass adds a firing while
/// [`delete_some`] deletes them, and keeps its expiry, so the sweep still
/// finds a draft whose removal stopped half way. Gives the rule as it was
/// and how many PagerDuty resolves a full outbox dropped.
pub fn removing(
    c: &Connection,
    id: i64,
    now: i64,
) -> Result<std::result::Result<(Stored, usize), String>> {
    let Some(found) = get(c, id, now)? else {
        return Ok(Err(format!("no rule {id}")));
    };
    let dropped = paused(c, id, now)?;
    Ok(Ok((found, dropped)))
}

/// A batch of up to ?2 firings of rule ?1, found through
/// `rule_firings_rule`. The ids are picked in a derived table, as the
/// sweeps of `src/removal/sweep.rs` pick theirs.
pub(super) const FIRINGS_OF: &str = "DELETE FROM rule_firings WHERE id IN
     (SELECT * FROM (SELECT id FROM rule_firings WHERE rule_id=?1 LIMIT ?2))";
/// A batch of up to ?2 firings closed before ?1, through
/// `rule_firings_closed`.
pub(super) const CLOSED: &str = "DELETE FROM rule_firings WHERE id IN
     (SELECT * FROM (SELECT id FROM rule_firings WHERE closed_at<?1 LIMIT ?2))";

/// Deletes a batch of the firings of rule `id`, and once none is left the
/// rule with its targets. Whether the rule is gone.
pub fn delete_some(c: &Connection, id: i64) -> Result<bool> {
    let gone = firings_of(c, id, SWEEP_BATCH)? < SWEEP_BATCH;
    if gone {
        forget(c, id)?;
    }
    Ok(gone)
}

/// Deletes rule `id` and its targets, once it has no firing left.
fn forget(c: &Connection, id: i64) -> Result<()> {
    c.prepare_cached("DELETE FROM rule_targets WHERE rule_id=?1")?
        .execute([id])?;
    c.prepare_cached("DELETE FROM rules WHERE id=?1")?
        .execute([id])?;
    Ok(())
}

/// Deletes up to `limit` firings of rule `id` and gives how many.
fn firings_of(c: &Connection, id: i64, limit: i64) -> Result<i64> {
    let deleted = c.prepare_cached(FIRINGS_OF)?.execute(params![id, limit])?;
    Ok(i64::try_from(deleted)?)
}

/// Takes channel `channel` out of every rule at `now`, before the channel
/// goes, and gives the rules shown at `now` it was taken from, by id. A
/// live one it was the last target of is paused, as a live rule tells at
/// least one channel. A rule not shown, an expired draft or one of a
/// project being removed, only loses the target, as the sweeps delete it.
pub fn without_channel(c: &Connection, channel: i64, now: i64) -> Result<Vec<Untold>> {
    let rules: Vec<(i64, String, String, String)> = c
        .prepare_cached(
            "SELECT r.id, p.slug, r.name, r.state FROM rule_targets t
             JOIN rules r ON r.id=t.rule_id JOIN projects p ON p.id=r.project_id
             WHERE t.channel_id=?1 AND (r.expires_at IS NULL OR r.expires_at>?2)
             AND r.project_id NOT IN (SELECT id FROM removed_projects) ORDER BY r.id",
        )?
        .query_map(params![channel, now], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    c.prepare_cached("DELETE FROM rule_targets WHERE channel_id=?1")?
        .execute([channel])?;
    let mut untold = Vec::with_capacity(rules.len());
    for (id, slug, name, state) in rules {
        let alone: bool = c
            .prepare_cached("SELECT NOT EXISTS(SELECT 1 FROM rule_targets WHERE rule_id=?1)")?
            .query_row([id], |r| r.get(0))?;
        let pause = alone && state == State::Live.as_str();
        if pause {
            // The channel this rule told alone is gone already, so it has no
            // PagerDuty resolve left to drop.
            paused(c, id, now)?;
        }
        untold.push(Untold {
            id,
            slug,
            name,
            paused: pause,
        });
    }
    Ok(untold)
}

/// Deletes, at `at`, up to a batch of firings closed more than
/// [`FIRING_DAYS`] ago, then up to a batch of the firings of drafts past
/// their expiry, and each such draft with its targets once none of its
/// firings is left. A closed firing is found through
/// `rule_firings_closed`; `rules` holds at most 50 rows a project, so the
/// drafts are read from all of it. Only a draft has an expiry, a removal
/// stopped half way included, see [`removing`].
pub fn sweep(c: &Connection, at: i64) -> Result<()> {
    let before = at.saturating_sub(FIRING_DAYS.saturating_mul(86_400_000));
    c.prepare_cached(CLOSED)?
        .execute(params![before, SWEEP_BATCH])?;
    let expired: Vec<i64> = c
        .prepare_cached("SELECT id FROM rules WHERE expires_at<=?1 ORDER BY id LIMIT ?2")?
        .query_map(params![at, SWEEP_BATCH], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut left = SWEEP_BATCH;
    for id in expired {
        let deleted = firings_of(c, id, left)?;
        if deleted == left {
            break;
        }
        left = left.saturating_sub(deleted);
        forget(c, id)?;
    }
    Ok(())
}

/// Sets whether channel `id` hears of issues through its own notices and
/// rules, `all`, or through rules only, `rules`. False when there is no
/// such channel.
pub fn set_issues(c: &Connection, id: i64, rules_only: bool) -> Result<bool> {
    let setting = if rules_only { "rules" } else { "all" };
    Ok(
        c.prepare_cached("UPDATE channels SET issues=?2 WHERE id=?1")?
            .execute(params![id, setting])?
            == 1,
    )
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
