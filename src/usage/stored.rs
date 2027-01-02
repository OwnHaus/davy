//! What Davy stores, counted where it cannot be rebuilt later: raw bytes of
//! the logs per index day and project with the pairs retention cut, and
//! SQLite's size once a day (`docs/design.md`, "What is counted: stored
//! logs, cut pairs, SQLite size").

use super::{Count, KEEP_DAYS, PRUNE_ROWS, forecast::StoreDay};
use crate::{
    logs::store::log_days::{Flush, Mark},
    removal, time,
};
use anyhow::Result;
use jiff::{ToSpan as _, civil::Date};
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashMap;

pub const MIGRATION: &str = "CREATE TABLE log_days(day TEXT NOT NULL, project_id INTEGER NOT NULL REFERENCES projects(id), records INTEGER NOT NULL, bytes INTEGER NOT NULL, cut INTEGER NOT NULL DEFAULT 0 CHECK(cut IN (0, 1)), PRIMARY KEY(day, project_id)) WITHOUT ROWID;
CREATE TABLE store_days(day TEXT PRIMARY KEY, at INTEGER NOT NULL, bytes INTEGER NOT NULL, events INTEGER NOT NULL) WITHOUT ROWID;";
/// Undoes [`MIGRATION`], for tests that run the migrations again.
#[cfg(test)]
pub const UNDO: &str = "DROP TABLE log_days; DROP TABLE store_days;";

/// The `firsts` row of when counting started. `First` does not name it, so
/// the setup page does not show it.
const COUNTING_START: &str = "log_days";

fn narrow(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Where a [`Flush`] is counted: the table of index days, its column of
/// records, and the column of `removed_projects` a clean pass sets.
struct Table {
    days: &'static str,
    records: &'static str,
    cut: &'static str,
}

const LOGS: Table = Table {
    days: "log_days",
    records: "records",
    cut: "logs_cut",
};

const TRACES: Table = Table {
    days: "trace_days",
    records: "spans",
    cut: "traces_cut",
};

const METRICS: Table = Table {
    days: "metric_days",
    records: "points",
    cut: "metrics_cut",
};

/// Applies `flush` in its order: each segment's counts, then its marks. A
/// project being removed keeps its counts: they are the logs still on the
/// disk, and its row waits until retention cut them. A project gone since
/// it was counted is skipped: log retention keeps its id at 0 days for
/// good, see src/removal.rs.
pub fn write(c: &Connection, flush: &Flush) -> rusqlite::Result<()> {
    if let Some(at) = flush.start {
        c.execute(
            "INSERT OR IGNORE INTO firsts(what, at) VALUES (?1, ?2)",
            (COUNTING_START, at),
        )?;
    }
    write_to(c, flush, &LOGS)?;
    crate::drops::write(c, &flush.drops)
}

/// [`write`] for spans, into `trace_days` and `traces_cut`. The trace
/// writer counts no start and no drops.
pub fn write_traces(c: &Connection, flush: &Flush) -> rusqlite::Result<()> {
    write_to(c, flush, &TRACES).map(drop)
}

/// [`write`] for metrics: the marks of what metric retention cut, into
/// `metric_days` and `metrics_cut`. Their counts come from the series
/// book, see src/metrics/cap_store.rs, so a flush of them holds no row.
/// A day a project only had refused or dropped points holds nothing on
/// the disk for retention to cut, so a [`Mark::Pass`] also marks every
/// row of the projects it vouches for cut.
/// The update runs only when a pass vouched for a project it had not
/// vouched for yet: a removed project stores no more points, so its rows
/// are all there by then, and a pass every minute scans no table.
pub fn write_metrics(c: &Connection, flush: &Flush) -> rusqlite::Result<()> {
    if write_to(c, flush, &METRICS)? > 0 {
        c.execute(
            "UPDATE metric_days SET cut=1 WHERE cut=0
             AND project_id IN (SELECT id FROM removed_projects WHERE metrics_cut=1)",
            [],
        )?;
    }
    Ok(())
}

/// Applies `flush` to `t`, and gives how many removed projects its
/// [`Mark::Pass`] marks vouched for.
fn write_to(c: &Connection, flush: &Flush, t: &Table) -> rusqlite::Result<usize> {
    let (days, records) = (t.days, t.records);
    let mut add = c.prepare_cached(&format!(
        "INSERT INTO {days}(day, project_id, {records}, bytes)
         SELECT ?1, id, ?3, ?4 FROM projects WHERE id=?2
         ON CONFLICT(day, project_id) DO UPDATE
         SET {records}={records}+excluded.{records}, bytes=bytes+excluded.bytes"
    ))?;
    let mut vouched = 0;
    for s in &flush.segments {
        for r in &s.rows {
            add.execute((
                r.day.to_string(),
                r.project,
                narrow(r.count.records),
                narrow(r.count.bytes),
            ))?;
        }
        for m in &s.marks {
            let marked = mark(c, m, t)?;
            if let Mark::Pass(_) = m {
                vouched += marked;
            }
        }
    }
    Ok(vouched)
}

/// Sets `cut` on the rows `m` names. A cut row stays cut.
fn mark(c: &Connection, m: &Mark, t: &Table) -> rusqlite::Result<usize> {
    let list = |ids: &[i64]| serde_json::Value::from(ids).to_string();
    let (days, cut) = (t.days, t.cut);
    match m {
        Mark::Only(day, ids) => c.execute(
            &format!(
                "UPDATE {days} SET cut=1 WHERE day=?1 AND cut=0
                 AND project_id IN (SELECT value FROM json_each(?2))"
            ),
            (day.to_string(), list(ids)),
        ),
        Mark::AllBut(day, ids) => c.execute(
            &format!(
                "UPDATE {days} SET cut=1 WHERE day=?1 AND cut=0
                 AND project_id NOT IN (SELECT value FROM json_each(?2))"
            ),
            (day.to_string(), list(ids)),
        ),
        Mark::Absent(present) => {
            let present: Vec<String> = present.iter().map(Date::to_string).collect();
            c.execute(
                &format!(
                    "UPDATE {days} SET cut=1 WHERE cut=0
                     AND day NOT IN (SELECT value FROM json_each(?1))"
                ),
                [serde_json::Value::from(present).to_string()],
            )
        }
        // Every record of a project removed [`removal::LATE_MS`] before
        // the pass's day began arrived on a day before it, which the pass
        // cut.
        Mark::Pass(day) => c.execute(
            &format!("UPDATE removed_projects SET {cut}=1 WHERE {cut}=0 AND removed_at<?1"),
            [(time::midnight(*day) / 1_000_000).saturating_sub(removal::LATE_MS)],
        ),
    }
}

/// Prunes and samples in a savepoint of the sweep's transaction. A failure
/// is printed and rolled back alone, so it fails neither the rest of the
/// sweep nor the jobs batched with it, every 10 s.
pub fn sweep(c: &Connection, at_ms: i64) -> rusqlite::Result<()> {
    c.execute_batch("SAVEPOINT stored")?;
    match prune(c, at_ms).and_then(|()| sample(c, at_ms)) {
        Ok(()) => c.execute_batch("RELEASE stored"),
        Err(e) => {
            crate::self_report::warn(
                "sweep",
                format_args!("log_days and store_days not pruned or sampled: {e}"),
            );
            c.execute_batch("ROLLBACK TO stored; RELEASE stored")
        }
    }
}

/// Writes SQLite's live size and the events kept at `at_ms`, unless the
/// day of `at_ms` has its sample.
pub fn sample(c: &Connection, at_ms: i64) -> rusqlite::Result<()> {
    let day = time::day_of(at_ms.saturating_mul(1_000_000)).to_string();
    let sampled = c
        .query_row("SELECT 1 FROM store_days WHERE day=?1", [&day], |_| Ok(()))
        .optional()?;
    if sampled.is_some() {
        return Ok(());
    }
    let pragma = |name: &str| c.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0));
    let live = pragma("page_count")?.saturating_sub(pragma("freelist_count")?);
    let bytes = live.saturating_mul(pragma("page_size")?);
    // The index holds event_count, so the sum reads no row of issues.
    let events: i64 = c.query_row(
        "SELECT coalesce(sum(event_count), 0) FROM issues INDEXED BY issues_status_sorts",
        [],
        |r| r.get(0),
    )?;
    c.execute(
        "INSERT INTO store_days(day, at, bytes, events) VALUES (?1, ?2, ?3, ?4)",
        (day, at_ms, bytes, events),
    )?;
    Ok(())
}

/// Deletes up to `?2` cut days up to `?1` of `days`.
/// The rows are picked in a derived table, which SQLite searches by its
/// primary key, see `removal::sweep::batch_sql`.
pub(crate) fn prune_sql(days: &str) -> String {
    format!(
        "DELETE FROM {days} WHERE (day, project_id) IN
         (SELECT * FROM (SELECT day, project_id FROM {days} WHERE day<=?1 AND cut=1 LIMIT ?2))"
    )
}

/// Deletes at most `?2` rows of `store_days` of days up to `?1`.
pub(super) const PRUNE_STORE_DAYS: &str = "DELETE FROM store_days WHERE day IN
     (SELECT day FROM store_days WHERE day<=?1 LIMIT ?2)";

/// Deletes the rows of `log_days`, `trace_days` and `store_days` of days
/// other than the [`KEEP_DAYS`] that end on the day of `at_ms`, at most
/// [`PRUNE_ROWS`] of each, as [`super::prune`] does for `usage_daily`, and
/// of `metric_days` too. A row of `log_days`, `trace_days` or
/// `metric_days` goes only once it is cut: its logs, spans or metrics may
/// be kept longer than that.
pub fn prune(c: &Connection, at_ms: i64) -> rusqlite::Result<()> {
    let today = time::day_of(at_ms.saturating_mul(1_000_000));
    if let Ok(cutoff) = today.checked_sub(KEEP_DAYS.days()) {
        let cutoff = cutoff.to_string();
        for days in [LOGS.days, TRACES.days, METRICS.days] {
            c.execute(&prune_sql(days), (&cutoff, PRUNE_ROWS))?;
        }
        c.execute(PRUNE_STORE_DAYS, (&cutoff, PRUNE_ROWS))?;
    }
    Ok(())
}

/// Stored records and raw bytes per project on the index days from `from`
/// to `to`, both included, of one project or of all.
pub fn between(
    c: &Connection,
    from: Date,
    to: Date,
    project: Option<i64>,
) -> Result<HashMap<i64, Count>> {
    between_in(c, &LOGS, (from, to), project)
}

/// [`between`] for spans, from `trace_days`: spans and their weight.
pub fn spans_between(
    c: &Connection,
    from: Date,
    to: Date,
    project: Option<i64>,
) -> Result<HashMap<i64, Count>> {
    between_in(c, &TRACES, (from, to), project)
}

/// Metric points live drop rules dropped per project from the day `from`
/// to the day `to`, both included, of one project or of all, from
/// `metric_days.filtered`: `metrics_filtered` in usage. Received, never
/// stored; points only, as a dropped point's bytes are not counted apart.
pub fn metrics_filtered_between(
    c: &Connection,
    from: Date,
    to: Date,
    project: Option<i64>,
) -> Result<HashMap<i64, u64>> {
    let mut q = c.prepare(
        "SELECT project_id, SUM(filtered) FROM metric_days
         WHERE day>=?1 AND day<=?2 AND (?3 IS NULL OR project_id=?3)
         GROUP BY project_id",
    )?;
    let rows = q.query_map((from.to_string(), to.to_string(), project), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (project, points) = row?;
        out.insert(project, u64::try_from(points).unwrap_or(0));
    }
    Ok(out)
}

fn between_in(
    c: &Connection,
    t: &Table,
    (from, to): (Date, Date),
    project: Option<i64>,
) -> Result<HashMap<i64, Count>> {
    let (days, records) = (t.days, t.records);
    let mut q = c.prepare(&format!(
        "SELECT project_id, SUM({records}), SUM(bytes) FROM {days}
         WHERE day>=?1 AND day<=?2 AND (?3 IS NULL OR project_id=?3)
         GROUP BY project_id"
    ))?;
    let rows = q.query_map((from.to_string(), to.to_string(), project), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let wide = |n: i64| u64::try_from(n).unwrap_or(0);
    let mut out = HashMap::new();
    for row in rows {
        let (project, records, bytes) = row?;
        out.insert(
            project,
            Count {
                records: wide(records),
                bytes: wide(bytes),
            },
        );
    }
    Ok(out)
}

/// Raw bytes per index day and project from `from` on, oldest first: the
/// day, the project's id, the bytes and whether retention cut the pair.
pub fn since(c: &Connection, from: Date) -> Result<Vec<(Date, i64, u64, bool)>> {
    let mut q = c.prepare(
        "SELECT day, project_id, bytes, cut FROM log_days WHERE day>=?1 ORDER BY day, project_id",
    )?;
    let rows = q.query_map([from.to_string()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (day, project, bytes, cut) = row?;
        out.push((
            day.parse()?,
            project,
            u64::try_from(bytes).unwrap_or(0),
            cut,
        ));
    }
    Ok(out)
}

/// The spans `trace_days` counted per index day from `from` on, all
/// projects together, and whether retention cut a project on it, oldest
/// first.
pub fn trace_days(c: &Connection, from: Date) -> Result<Vec<super::forecast::TraceDay>> {
    let mut q = c.prepare(
        "SELECT day, SUM(spans), MAX(cut) FROM trace_days WHERE day>=?1 GROUP BY day ORDER BY day",
    )?;
    let rows = q.query_map([from.to_string()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, bool>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (day, spans, cut) = row?;
        out.push(super::forecast::TraceDay {
            day: day.parse()?,
            spans: u64::try_from(spans).unwrap_or(0),
            cut,
        });
    }
    Ok(out)
}

/// SQLite's size samples of `store_days` from `from` on, oldest first.
pub fn store_days(c: &Connection, from: Date) -> Result<Vec<StoreDay>> {
    let mut q =
        c.prepare("SELECT day, at, bytes, events FROM store_days WHERE day>=?1 ORDER BY day")?;
    let rows = q.query_map([from.to_string()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let wide = |n: i64| u64::try_from(n).unwrap_or(0);
    let mut out = Vec::new();
    for row in rows {
        let (day, at_ms, bytes, events) = row?;
        out.push(StoreDay {
            day: day.parse()?,
            at_ms,
            bytes: wide(bytes),
            events: wide(events),
        });
    }
    Ok(out)
}

/// The error events each project keeps now, by its id. The index holds
/// `event_count` in project order, so the sum reads no row of `issues`.
pub fn events(c: &Connection) -> Result<HashMap<i64, u64>> {
    let mut q = c.prepare(
        "SELECT project_id, coalesce(sum(event_count), 0) FROM issues
         INDEXED BY issues_project_sorts GROUP BY project_id",
    )?;
    let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    let mut out = HashMap::new();
    for row in rows {
        let (project, events) = row?;
        out.insert(project, u64::try_from(events).unwrap_or(0));
    }
    Ok(out)
}

/// When this server started counting raw bytes, ns.
pub fn counted_since(c: &Connection) -> Result<Option<i64>> {
    let at: Option<i64> = c
        .query_row(
            "SELECT at FROM firsts WHERE what=?1",
            [COUNTING_START],
            |r| r.get(0),
        )
        .optional()?;
    Ok(at.map(|ms| ms.saturating_mul(1_000_000)))
}

#[cfg(test)]
#[path = "stored_tests.rs"]
mod tests;
