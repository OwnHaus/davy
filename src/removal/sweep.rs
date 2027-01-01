//! [`sweep`] deletes what is left of each project being removed, in
//! batches that each find their rows through an index, so a batch costs
//! the same however large the tables are, and [`forget`] deletes its row
//! once nothing is left (`docs/design.md`, "Removing a project").

use crate::{alert, monitor, self_report};
use anyhow::Result;
use rusqlite::{Connection, ErrorCode, OptionalExtension as _, params};
use std::time::{Duration, Instant};

/// How a table's rows of one project are found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lead {
    /// Through an index or a primary key that starts with `project_id`.
    Project,
    /// Through a primary key that starts with `day`: the days the table
    /// holds are walked one lookup each, and each day is one lookup of
    /// `day=? AND project_id=?`. These tables keep a bounded number of
    /// days, so the walk costs well under a millisecond. An index that
    /// starts with `project_id` would cost ingest: on `release_users` it
    /// tripled the time to insert rows and doubled the file, see
    /// `docs/design.md`.
    Day,
}

/// A table [`sweep`] empties of a project.
pub(crate) struct Owned {
    pub table: &'static str,
    pub lead: Lead,
    /// The columns a batch deletes by: the primary key, or `rowid`.
    pub key: &'static str,
    /// What else a row must match before a batch deletes it.
    pub only: &'static str,
}

const fn owned(table: &'static str, lead: Lead, key: &'static str) -> Owned {
    Owned {
        table,
        lead,
        key,
        only: "",
    }
}

/// The tables [`sweep`] empties of a project. The error sweep deletes
/// `events` and `user_feedback`, and [`sweep`] deletes `issues`,
/// `monitors`, `channels` and `rules` on their own, so with those this is every
/// table with a `project_id` column, which a test checks. A row of
/// `log_days` goes once retention cut its logs, so it stays while logs
/// ingest counted for the project are on the disk, and a row of
/// `trace_days` once retention cut its spans. A row of `metric_days`
/// goes at once: until metric retention marks `cut` (step 9 of the
/// metrics plan in docs/design.md, which puts back `AND t.cut=1` here and
/// `r.metrics_cut=1` in `GONE`), none is ever cut, and waiting would keep
/// a removed project forever. The triggers on `events`
/// empty `event_hourly` as the error sweep deletes the events, so its
/// batches find nothing unless a row was left behind.
pub(crate) const OWNED: [Owned; 21] = [
    owned("releases", Lead::Project, "rowid"),
    owned(
        "client_reports",
        Lead::Day,
        "day, project_id, reason, category",
    ),
    owned(
        "release_sessions",
        Lead::Project,
        "project_id, hour, release, environment",
    ),
    owned(
        "event_hourly",
        Lead::Project,
        "project_id, hour, release, environment, issue_id",
    ),
    owned(
        "release_users",
        Lead::Day,
        "day, project_id, release, environment, user",
    ),
    owned("session_seen", Lead::Project, "project_id, sid"),
    owned("usage_daily", Lead::Day, "day, project_id, signal"),
    Owned {
        only: " AND t.cut=1",
        ..owned("log_days", Lead::Day, "day, project_id")
    },
    Owned {
        only: " AND t.cut=1",
        ..owned("trace_days", Lead::Day, "day, project_id")
    },
    owned("metric_days", Lead::Day, "day, project_id"),
    owned("discarded_daily", Lead::Day, "day, project_id"),
    owned("searches", Lead::Project, "rowid"),
    owned("search_days", Lead::Day, "day, project_id"),
    owned("drop_rules", Lead::Project, "rowid"),
    owned("drop_daily", Lead::Day, "day, rule_id, live"),
    owned(
        "quota_alerts",
        Lead::Day,
        "day, project_id, signal, kind, quota",
    ),
    owned("refused_requests", Lead::Day, "day, project_id, reason"),
    owned("issue_caps", Lead::Project, "project_id"),
    owned("notifications", Lead::Project, "rowid"),
    owned(
        "expiry_warnings",
        Lead::Project,
        "project_id, what, subject, stage",
    ),
    owned("maintenance", Lead::Project, "rowid"),
];
/// The most rows of one table [`sweep`] deletes in one batch.
pub const BATCH: i64 = 1_000;
/// How long one [`sweep`] deletes, at most, past its first batch of each
/// table, for all projects being removed together.
pub const BUDGET: Duration = Duration::from_millis(100);
/// How long a project that got stuck waits before [`sweep`] and [`forget`]
/// try again. Each try of [`forget`] checks every table that points at
/// `projects`, and some have no index by project.
const RETRY_MS: i64 = 3_600_000;

/// The tables with a `project_id` column that [`sweep`] does not batch,
/// each with an index that starts with it.
const OTHERS: [&str; 6] = [
    "events",
    "issues",
    "user_feedback",
    "monitors",
    "channels",
    "rules",
];

/// The projects being removed that have no event and no user feedback
/// left, which the error sweep deletes first, and that did not get stuck
/// since ?1.
const READY: &str = "SELECT r.id FROM removed_projects r JOIN projects p ON p.id=r.id
     WHERE (r.stuck_at IS NULL OR r.stuck_at<=?1)
     AND NOT EXISTS(SELECT 1 FROM events WHERE project_id=r.id)
     AND NOT EXISTS(SELECT 1 FROM user_feedback WHERE project_id=r.id)
     ORDER BY r.id";
/// The first monitor of project ?1, and the first channel with no notice
/// waiting to go out: a PagerDuty channel stays until it has sent the
/// resolves the removal queued, or they failed for good, see
/// `crate::alert::resolves::project_removed`.
const MONITOR: &str = "SELECT id FROM monitors WHERE project_id=?1 LIMIT 1";
const CHANNEL: &str = "SELECT id FROM channels ch WHERE project_id=?1
     AND NOT EXISTS(SELECT 1 FROM notifications n WHERE n.channel_id=ch.id
       AND n.sent_at IS NULL AND n.failed_at IS NULL) LIMIT 1";
/// A batch of each kind of row that points at monitor ?1, which its
/// delete would cascade to in one go.
const MONITOR_ROWS: [&str; 3] = [
    "DELETE FROM checks WHERE rowid IN (SELECT rowid FROM checks WHERE monitor_id=?1 LIMIT ?2)",
    "DELETE FROM checkin_starts WHERE rowid IN (SELECT rowid FROM checkin_starts WHERE monitor_id=?1 LIMIT ?2)",
    "DELETE FROM incidents WHERE id IN (SELECT id FROM incidents WHERE monitor_id=?1 LIMIT ?2)",
];
/// A batch of the notifications of channel ?1.
const CHANNEL_ROWS: &str = "DELETE FROM notifications WHERE id IN (SELECT id FROM notifications WHERE channel_id=?1 LIMIT ?2)";
/// The first alert rule of project ?1, a batch of its firings, and what
/// goes once none is left: its targets, then the rule.
const RULE: &str = "SELECT id FROM rules WHERE project_id=?1 LIMIT 1";
const RULE_ROWS: &str =
    "DELETE FROM rule_firings WHERE id IN (SELECT id FROM rule_firings WHERE rule_id=?1 LIMIT ?2)";
const RULE_GONE: [&str; 2] = [
    "DELETE FROM rule_targets WHERE rule_id=?1",
    "DELETE FROM rules WHERE id=?1",
];
const ISSUES: &str = "SELECT id FROM issues WHERE project_id=?1 LIMIT ?2";
/// What goes with issue ?1 before the issue: [`issues`] runs these in turn.
const ISSUE_ROWS: [&str; 8] = [
    "UPDATE user_feedback SET issue_id=NULL WHERE issue_id=?1",
    "DELETE FROM rule_firings WHERE issue_id=?1",
    "DELETE FROM issue_links WHERE issue_id=?1",
    "DELETE FROM issue_link_rounds WHERE issue_id=?1",
    "DELETE FROM issue_hourly WHERE issue_id=?1",
    "DELETE FROM issue_days WHERE issue_id=?1",
    "DELETE FROM issue_tags WHERE issue_id=?1",
    "DELETE FROM latest_payloads WHERE issue_id=?1",
];
const ISSUE: &str = "DELETE FROM issues WHERE id=?1";
const FLOOR: &str = "INSERT INTO id_floor(name, id) VALUES ('issues', ?1)
     ON CONFLICT DO UPDATE SET id=max(id, excluded.id)";
/// The projects being removed whose row may go: a full log retention pass
/// cut their logs, a full trace retention pass cut their spans, and they
/// did not get stuck since ?1.
const GONE: &str = "SELECT r.id FROM removed_projects r JOIN projects p ON p.id=r.id
     WHERE r.logs_cut=1 AND r.traces_cut=1 AND (r.stuck_at IS NULL OR r.stuck_at<=?1)
     ORDER BY r.id";
const FORGET: &str = "DELETE FROM projects WHERE id=?1";
const UNSTUCK: &str = "UPDATE removed_projects SET stuck=NULL, stuck_at=NULL WHERE id=?1";
const STUCK: &str = "SELECT stuck FROM removed_projects WHERE id=?1";
const MARK_STUCK: &str = "UPDATE removed_projects SET stuck=?2, stuck_at=?3 WHERE id=?1";

/// `SELECT what` over the rows of `o` of project ?1 that also match
/// `only`, found as [`Lead`] says.
fn rows(o: &Owned, what: &str, only: &str) -> String {
    let t = o.table;
    match o.lead {
        Lead::Project => format!("SELECT {what} FROM {t} t WHERE t.project_id=?1{only}"),
        Lead::Day => format!(
            "WITH RECURSIVE days(day) AS (SELECT min(day) FROM {t}
             UNION ALL SELECT (SELECT min(day) FROM {t} WHERE day>days.day) FROM days WHERE days.day IS NOT NULL)
             SELECT {what} FROM days JOIN {t} t ON t.day=days.day AND t.project_id=?1{only}"
        ),
    }
}

/// Deletes up to [`BATCH`] rows of `o` of project ?1. The rows are picked
/// in a derived table: SQLite 3.55 plans a row value `IN` a plain
/// subquery as a scan of the whole table, and `IN` a derived table as a
/// search of its primary key.
fn batch_sql(o: &Owned) -> String {
    let key = o.key;
    let picked: Vec<String> = key.split(", ").map(|k| format!("t.{k}")).collect();
    format!(
        "DELETE FROM {} WHERE ({key}) IN (SELECT * FROM ({} LIMIT ?2))",
        o.table,
        rows(o, &picked.join(", "), o.only)
    )
}

fn exists_sql(o: &Owned) -> String {
    format!("SELECT EXISTS({})", rows(o, "1", ""))
}

/// The rows of `o` project `id` has.
pub(super) fn count(c: &Connection, o: &Owned, id: i64) -> Result<i64> {
    Ok(c.prepare_cached(&rows(o, "count(*)", ""))?
        .query_row([id], |r| r.get(0))?)
}

fn exists_other(t: &str) -> String {
    format!("SELECT EXISTS(SELECT 1 FROM {t} WHERE project_id=?1)")
}

/// Every statement [`sweep`], [`forget`] and [`count`] run, for a test that
/// each reads through an index, but the delete of a project's row, which
/// [`forget`] runs alone.
#[cfg(test)]
pub(super) fn statements() -> Vec<String> {
    let mut all: Vec<String> = [
        READY,
        MONITOR,
        CHANNEL,
        CHANNEL_ROWS,
        RULE,
        RULE_ROWS,
        ISSUES,
    ]
    .into_iter()
    .chain(MONITOR_ROWS)
    .chain(RULE_GONE)
    .chain(ISSUE_ROWS)
    .chain([
        ISSUE,
        FLOOR,
        GONE,
        UNSTUCK,
        STUCK,
        MARK_STUCK,
        super::UNSENT,
    ])
    .map(str::to_owned)
    .collect();
    for o in &OWNED {
        all.extend([batch_sql(o), exists_sql(o), rows(o, "count(*)", "")]);
    }
    all.extend(OTHERS.map(exists_other));
    all
}

/// Deletes what is left of each project being removed whose events and
/// user feedback the error sweep has deleted, on the writer thread at each
/// sweep at `at`, within [`BUDGET`] for all of them. It runs in a savepoint
/// of the sweep's transaction: a failure is reported and rolled back alone,
/// so it fails neither the rest of the sweep nor the jobs batched with it,
/// and the next sweep tries again.
pub fn sweep(c: &Connection, at: i64) -> Result<()> {
    c.execute_batch("SAVEPOINT removal")?;
    match batches(c, at) {
        Ok(()) => c.execute_batch("RELEASE removal")?,
        Err(e) => {
            self_report::warn(
                "sweep",
                format_args!("removed projects not swept, tried again at the next sweep: {e:#}"),
            );
            c.execute_batch("ROLLBACK TO removal; RELEASE removal")?;
        }
    }
    Ok(())
}

fn batches(c: &Connection, at: i64) -> Result<()> {
    let ready: Vec<i64> = c
        .prepare_cached(READY)?
        .query_map([at.saturating_sub(RETRY_MS)], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let start = Instant::now();
    for id in ready {
        let Some(budget) = BUDGET.checked_sub(start.elapsed()) else {
            break;
        };
        finish(c, id, budget, at)?;
    }
    Ok(())
}

/// Deletes batches of project `id` for `budget`.
fn finish(c: &Connection, id: i64, budget: Duration, at: i64) -> Result<()> {
    let mut stuck = None;
    crate::retention::turns(OWNED.len() + 4, budget, |class| {
        Ok(
            match (OWNED.get(class), class.saturating_sub(OWNED.len())) {
                (Some(o), _) => batch(c, o, id)?,
                (None, 0) => monitor(c, id)?,
                (None, 1) => channel(c, id)?,
                (None, 2) => rule(c, id)?,
                (None, _) => issues(c, id, &mut stuck)?,
            },
        )
    })?;
    if let Some(why) = stuck {
        mark_stuck(c, id, &why, at)?;
    }
    Ok(())
}

/// Deletes the row of the first project being removed that indexed
/// lookups prove holds nothing, and whose logs a full log retention pass
/// cut, at `at`. One project at most: the delete makes SQLite check every
/// table that points at `projects`, and some have no index by project, so
/// the writer runs it in a transaction of its own, not in a batch with
/// ingest. Whether a row went.
pub fn forget(c: &Connection, at: i64) -> Result<bool> {
    let gone: Vec<i64> = c
        .prepare_cached(GONE)?
        .query_map([at.saturating_sub(RETRY_MS)], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in gone {
        if holds(c, id)? {
            continue;
        }
        return match c.execute(FORGET, [id]) {
            Ok(_) => {
                c.prepare_cached(UNSTUCK)?.execute([id])?;
                Ok(true)
            }
            // A table this module does not know still points at the project.
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == ErrorCode::ConstraintViolation =>
            {
                let why = format!(
                    "rows in {} point at the project",
                    holders(c, "projects", id)?
                );
                mark_stuck(c, id, &why, at)?;
                Ok(false)
            }
            Err(e) => Err(e.into()),
        };
    }
    Ok(false)
}

/// Deletes up to [`BATCH`] rows of `o` of project `id`. Whether the batch
/// was full, so more may be left.
fn batch(c: &Connection, o: &Owned, id: i64) -> Result<bool> {
    let n = c
        .prepare_cached(&batch_sql(o))?
        .execute(params![id, BATCH])?;
    Ok(full(n))
}

fn full(n: usize) -> bool {
    i64::try_from(n).is_ok_and(|n| n >= BATCH)
}

/// Whether any table still holds a row of project `id`, each looked up
/// through an index.
fn holds(c: &Connection, id: i64) -> Result<bool> {
    for o in &OWNED {
        if c.prepare_cached(&exists_sql(o))?
            .query_row([id], |r| r.get(0))?
        {
            return Ok(true);
        }
    }
    for t in OTHERS {
        if c.prepare_cached(&exists_other(t))?
            .query_row([id], |r| r.get(0))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Deletes a batch of the checks, check-in starts and incidents of one
/// monitor of project `id`, and the monitor once none is left. Whether
/// there was a monitor, so more may be left.
fn monitor(c: &Connection, id: i64) -> Result<bool> {
    let Some(m) = c
        .prepare_cached(MONITOR)?
        .query_row([id], |r| r.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(false);
    };
    let mut more = false;
    for sql in MONITOR_ROWS {
        more |= full(c.prepare_cached(sql)?.execute(params![m, BATCH])?);
    }
    if !more {
        monitor::store::remove(c, m)?;
    }
    Ok(true)
}

/// Deletes a batch of the notifications of one channel of project `id`
/// that has none waiting to go out, and the channel once none is left.
/// Whether there was such a channel.
fn channel(c: &Connection, id: i64) -> Result<bool> {
    let Some(ch) = c
        .prepare_cached(CHANNEL)?
        .query_row([id], |r| r.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(false);
    };
    if !full(
        c.prepare_cached(CHANNEL_ROWS)?
            .execute(params![ch, BATCH])?,
    ) {
        alert::store::remove(c, ch)?;
    }
    Ok(true)
}

/// Deletes a batch of the firings of one alert rule of project `id`, and
/// the rule with its targets once none is left. Whether there was a rule.
/// It runs before the issues: a firing points at its issue.
fn rule(c: &Connection, id: i64) -> Result<bool> {
    let Some(rule) = c
        .prepare_cached(RULE)?
        .query_row([id], |r| r.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(false);
    };
    if !full(c.prepare_cached(RULE_ROWS)?.execute(params![rule, BATCH])?) {
        for sql in RULE_GONE {
            c.prepare_cached(sql)?.execute([rule])?;
        }
    }
    Ok(true)
}

/// Deletes up to [`BATCH`] issues of project `id`, which the error sweep
/// left as a discard mark or user feedback kept them, with their hourly
/// and daily counts, tags and payload rows, and keeps the highest id in
/// `id_floor`, as retention does, so no issue takes one of their ids. An
/// issue a row of another table still points at stays, and `stuck` says
/// why, rather than fail the writer's batch, ingest included.
fn issues(c: &Connection, id: i64, stuck: &mut Option<String>) -> Result<bool> {
    let ids: Vec<i64> = c
        .prepare_cached(ISSUES)?
        .query_map(params![id, BATCH], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut highest = None;
    for &issue in &ids {
        for sql in ISSUE_ROWS {
            c.prepare_cached(sql)?.execute([issue])?;
        }
        match c.prepare_cached(ISSUE)?.execute([issue]) {
            Ok(_) => highest = highest.max(Some(issue)),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == ErrorCode::ConstraintViolation =>
            {
                *stuck = Some(format!(
                    "rows in {} point at its issue {issue}",
                    holders(c, "issues", issue)?
                ));
                break;
            }
            Err(e) => return Err(e.into()),
        }
    }
    if let Some(highest) = highest {
        c.prepare_cached(FLOOR)?.execute([highest])?;
    }
    Ok(stuck.is_none() && full(ids.len()))
}

/// The tables with a row whose foreign key points at row `id` of
/// `parent`. Some have no index on that key, so this runs only after a
/// delete failed, at most once per [`RETRY_MS`] for a project.
fn holders(c: &Connection, parent: &str, id: i64) -> Result<String> {
    let keys: Vec<(String, String)> = c
        .prepare(
            "SELECT s.name, f.\"from\" FROM sqlite_schema s, pragma_foreign_key_list(s.name) f
             WHERE s.type='table' AND f.\"table\"=?1 ORDER BY s.name",
        )?
        .query_map([parent], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut found = Vec::new();
    for (table, column) in keys {
        let sql = format!("SELECT EXISTS(SELECT 1 FROM \"{table}\" WHERE \"{column}\"=?1)");
        if c.query_row(&sql, [id], |r| r.get(0))? {
            found.push(table);
        }
    }
    Ok(found.join(", "))
}

/// Keeps `why` as the reason project `id` is not removed yet, which `davy
/// project remove` shows, and reports it in Davy's own project when it is
/// new. [`sweep`] and [`forget`] try again after [`RETRY_MS`].
fn mark_stuck(c: &Connection, id: i64, why: &str, at: i64) -> Result<()> {
    let before: Option<String> = c.prepare_cached(STUCK)?.query_row([id], |r| r.get(0))?;
    c.prepare_cached(MARK_STUCK)?
        .execute(params![id, why, at])?;
    if before.as_deref() != Some(why) {
        self_report::warn(
            "removal",
            format_args!("project {id} is not removed yet, tried again in an hour: {why}"),
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "sweep_tests.rs"]
mod tests;
