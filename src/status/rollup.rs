//! The daily rollup of each monitor behind a component, made by the
//! monitor sweep before the checks and incidents it reads expire. The
//! sweep rolls each closed day that has no row yet, oldest first across
//! all monitors, and the days marked to roll again, within its budget.
//! The deletes of checks and incidents then stop at the oldest day still
//! to roll, so a day's rows never go before its row is made.

mod fold;

pub use fold::{Before, ComponentDay, Input, Rolled, Span, fold};

use super::Day;
use crate::monitor::retention::KEEP_MS;
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// How long one sweep may spend rolling. The deletes have a budget of
/// their own after it.
pub const BUDGET: Duration = Duration::from_millis(50);
/// Monitor days one batch rolls before the budget is looked at.
const BATCH: usize = 10;
/// How long after its end a day is closed: past the 60 s check timeout
/// and any queue the writer drains, so a check stamped 23:59:50 and
/// stored at 00:00:20 lands in its day.
pub const CLOSE_MS: i64 = 5 * 60_000;
/// How long rollups are kept.
pub const KEEP_DAYS: i64 = 400;

/// A monitor day to roll, ordered by day: `(day, monitor, again)`, where
/// `again` marks a day that has a row and was marked to roll again.
type Due = (i64, i64, bool);

/// Rolls the days due at `at` until none is left or `budget` is spent,
/// and returns the cutoff the deletes of checks and incidents take: the
/// earlier of [`KEEP_MS`] before `at` and the start of the oldest day
/// still to roll. The first batch always runs, so a spent budget still
/// makes progress.
pub fn roll(c: &Connection, at: i64, budget: Duration) -> Result<i64> {
    // A mark older than the days whose rows are all kept would roll a
    // day without its checks, so it is dropped and the day stays.
    c.execute("DELETE FROM status_reroll WHERE day<?1", [kept_day(at).0])?;
    let mut due: BTreeSet<Due> = first_due(c, at)?
        .into_iter()
        .map(|(day, monitor)| (day.0, monitor, false))
        .collect();
    due.extend(marks(c, at)?.into_iter().map(|(day, m)| (day, m, true)));
    let deadline = Instant::now().checked_add(budget);
    loop {
        for _ in 0..BATCH {
            let Some((day, monitor, again)) = due.pop_first() else {
                break;
            };
            write(c, monitor, Day(day), at)?;
            if again {
                c.execute(
                    "DELETE FROM status_reroll WHERE monitor_id=?1 AND day=?2",
                    params![monitor, day],
                )?;
            } else if let Some(next) = next_due(c, monitor, at)? {
                due.insert((next.0, monitor, false));
            }
        }
        if due.is_empty() || deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
    }
    let oldest = due.iter().filter(|(_, _, again)| !again).map(|d| d.0).min();
    let keep = at.saturating_sub(KEEP_MS);
    Ok(oldest.map_or(keep, |day| keep.min(Day(day).start())))
}

/// The oldest closed day without a row at `at`, of any monitor behind a
/// component, which `davy doctor` reports when the rollup lags.
pub fn oldest_due(c: &Connection, at: i64) -> Result<Option<Day>> {
    Ok(first_due(c, at)?.into_iter().map(|(day, _)| day).min())
}

/// The first day of the rows still kept whole at `at`: no delete of
/// checks reaches past [`KEEP_MS`] before it.
fn kept_day(at: i64) -> Day {
    Day(Day::of(at.saturating_sub(KEEP_MS)).0 + 1)
}

/// The last closed day at `at`.
fn last_closed(at: i64) -> Day {
    Day(Day::of(at.saturating_sub(CLOSE_MS)).0 - 1)
}

/// The oldest closed day without a row of each monitor behind a
/// component, from the earliest `history_from` of its components and no
/// earlier than the oldest rollup kept.
fn first_due(c: &Connection, at: i64) -> Result<Vec<(Day, i64)>> {
    let monitors: Vec<i64> = c
        .prepare("SELECT DISTINCT monitor_id FROM status_components")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(monitors.len());
    for monitor in monitors {
        if let Some(day) = next_due(c, monitor, at)? {
            out.push((day, monitor));
        }
    }
    Ok(out)
}

/// The oldest closed day without a row of monitor `monitor` at `at`.
/// Rows are made oldest first, so they run without a gap from the start
/// to the newest, unless a component with history moved the start
/// earlier; only then are the rows walked for the gap.
fn next_due(c: &Connection, monitor: i64, at: i64) -> Result<Option<Day>> {
    let from: Option<i64> = c.query_row(
        "SELECT min(history_from) FROM status_components WHERE monitor_id=?1",
        [monitor],
        |r| r.get(0),
    )?;
    let Some(from) = from else {
        return Ok(None);
    };
    let start = from.max(Day::of(at).0 - KEEP_DAYS);
    let (rows, newest): (i64, Option<i64>) = c.query_row(
        "SELECT count(*), max(day) FROM status_daily WHERE monitor_id=?1 AND day>=?2",
        params![monitor, start],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let next = match newest {
        None => start,
        Some(newest) if rows == newest - start + 1 => newest + 1,
        Some(_) => c.query_row(
            "SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM status_daily WHERE monitor_id=?1 AND day=?2)
             THEN ?2 ELSE (SELECT min(d.day)+1 FROM status_daily d WHERE d.monitor_id=?1 AND d.day>=?2
             AND NOT EXISTS(SELECT 1 FROM status_daily e WHERE e.monitor_id=?1 AND e.day=d.day+1)) END",
            params![monitor, start],
            |r| r.get(0),
        )?,
    };
    Ok((next <= last_closed(at).0).then_some(Day(next)))
}

/// The closed days marked to roll again at `at`. A day a clock that ran
/// ahead rolled early waits until it is closed again.
fn marks(c: &Connection, at: i64) -> Result<Vec<(i64, i64)>> {
    let mut q = c.prepare("SELECT day, monitor_id FROM status_reroll WHERE day<=?1")?;
    let rows = q.query_map([last_closed(at).0], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Folds day `day` of monitor `monitor` at `at` and stores its row, and a
/// row for each component that maintenance touched that day.
fn write(c: &Connection, monitor: i64, day: Day, at: i64) -> Result<()> {
    let r = read(c, monitor, day, at)?;
    c.execute(
        "INSERT OR REPLACE INTO status_daily(monitor_id,day,unseen_ms,down_ms) VALUES(?1,?2,?3,?4)",
        params![monitor, day.0, r.unseen_ms, r.down_ms],
    )?;
    for d in r.components {
        if d.touched {
            c.execute(
                "INSERT OR REPLACE INTO status_component_daily(component_id,day,maint_ms,maint_down_ms)
                 VALUES(?1,?2,?3,?4)",
                params![d.component, day.0, d.maint_ms, d.maint_down_ms],
            )?;
        } else {
            c.execute(
                "DELETE FROM status_component_daily WHERE component_id=?1 AND day=?2",
                params![d.component, day.0],
            )?;
        }
    }
    Ok(())
}

/// The fold of day `day` of monitor `monitor` as stored at `now`, which
/// counts only the part of today that has passed.
pub fn read(c: &Connection, monitor: i64, day: Day, now: i64) -> Result<Rolled> {
    Ok(fold(&input(c, monitor, day, now)?))
}

/// What the fold of day `day` of monitor `monitor` reads, at `now`.
fn input(c: &Connection, monitor: i64, day: Day, now: i64) -> Result<Input> {
    let (start, end) = (day.start(), day.end());
    let (kind, created_at, every_s): (String, i64, i64) = c
        .query_row(
            "SELECT kind, created_at, every_s FROM monitors WHERE id=?1",
            [monitor],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .with_context(|| format!("no monitor {monitor}"))?;
    let at = |sql: &str, t: i64| -> Result<Option<i64>> {
        Ok(c.query_row(sql, params![monitor, t], |r| r.get(0))?)
    };
    let before = match at(
        "SELECT max(at) FROM checks WHERE monitor_id=?1 AND at<?2",
        start,
    )? {
        Some(t) => Before::Check(t),
        // A monitor younger than any delete of checks lost none.
        None if created_at >= now.saturating_sub(KEEP_MS) => Before::Never,
        None => Before::Gone,
    };
    let checks = c
        .prepare("SELECT at FROM checks WHERE monitor_id=?1 AND at>=?2 AND at<?3")?
        .query_map(params![monitor, start, end], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let next = at(
        "SELECT min(at) FROM checks WHERE monitor_id=?1 AND at>=?2",
        end,
    )?;
    let mut every: Vec<(i64, i64)> = c
        .prepare(
            "SELECT since, every_s*1000 FROM monitor_every WHERE monitor_id=?1 ORDER BY since",
        )?
        .query_map([monitor], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if every.is_empty() {
        every.push((0, every_s.saturating_mul(1000)));
    }
    let incidents = c
        .prepare(
            "SELECT started_at, resolved_at FROM incidents WHERE monitor_id=?1 AND started_at<?3
             AND (resolved_at IS NULL OR resolved_at>?2)",
        )?
        .query_map(params![monitor, start, end], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Input {
        day,
        now,
        created_at,
        http: kind == "http",
        before,
        checks,
        next,
        every,
        incidents,
        components: windows(c, monitor, day)?,
    })
}

/// Each component on monitor `monitor` with the windows of its published
/// maintenance that touch day `day`.
fn windows(c: &Connection, monitor: i64, day: Day) -> Result<Vec<(i64, Vec<Span>)>> {
    let components: Vec<i64> = c
        .prepare("SELECT id FROM status_components WHERE monitor_id=?1 ORDER BY id")?
        .query_map([monitor], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut q = c.prepare(
        "SELECT n.starts_at, n.ends_at FROM status_notices n
         JOIN status_notice_components x ON x.notice_id=n.id
         WHERE x.component_id=?1 AND n.kind='maintenance' AND n.published_at IS NOT NULL
         AND n.ends_at IS NOT NULL AND n.starts_at<?3 AND n.ends_at>?2",
    )?;
    let mut out = Vec::with_capacity(components.len());
    for component in components {
        let spans = q
            .query_map(params![component, day.start(), day.end()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        out.push((component, spans));
    }
    Ok(out)
}

#[cfg(test)]
#[path = "fold_tests.rs"]
mod fold_tests;

#[cfg(test)]
#[path = "rollup_tests.rs"]
mod tests;
