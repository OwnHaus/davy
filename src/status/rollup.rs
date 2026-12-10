//! The daily rollup of each monitor behind a component, made by the
//! monitor sweep before the checks and incidents it reads expire. The
//! sweep rolls each closed day that has no row yet, oldest first across
//! all monitors, and the days marked to roll again, within its budget.
//! The deletes of checks and incidents then stop at the last check before
//! the oldest day still to roll, so a day's rows, and the check that
//! judges its first gap, never go before its row is made.

mod fold;
mod live;

pub use fold::{Before, ComponentDay, Input, Rolled, Seen, Span, fold, fold_seen};
pub use live::Folds;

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

/// A monitor with closed days without a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Missing {
    monitor: i64,
    /// The day to roll next.
    next: Day,
    /// The oldest day without a row.
    oldest: Day,
}

/// Rolls the days due at `at` until none is left or `budget` is spent,
/// and returns the cutoff the deletes of checks and incidents take: the
/// earlier of [`KEEP_MS`] before `at` and, for each monitor with a day
/// still to roll, its last check before the oldest such day, or else
/// that day's start. The first batch always runs, so a spent budget still
/// makes progress.
pub fn roll(c: &Connection, at: i64, budget: Duration) -> Result<i64> {
    // A mark older than the days whose rows are all kept would roll a
    // day without its checks, so it is dropped and the day stays.
    c.execute("DELETE FROM status_reroll WHERE day<?1", [kept_day(at).0])?;
    let mut due: BTreeSet<Due> = missing(c, at, None)?
        .into_iter()
        .map(|m| (m.next.0, m.monitor, false))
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
            } else if let Some(m) = missing(c, at, Some(monitor))?.pop() {
                due.insert((m.next.0, monitor, false));
            }
        }
        if due.is_empty() || deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
    }
    let mut held = at.saturating_sub(KEEP_MS);
    if due.iter().any(|(_, _, again)| !again) {
        // The fold of a day reads the monitor's last check before it, so
        // that check stays too.
        let mut last =
            c.prepare_cached("SELECT max(at) FROM checks WHERE monitor_id=?1 AND at<?2")?;
        for m in missing(c, at, None)? {
            let start = m.oldest.start();
            let before: Option<i64> = last.query_row(params![m.monitor, start], |r| r.get(0))?;
            held = held.min(before.unwrap_or(start));
        }
    }
    Ok(held)
}

/// The oldest closed day without a row at `at`, of any monitor behind a
/// component, which `davy doctor` reports when the rollup lags.
pub fn oldest_due(c: &Connection, at: i64) -> Result<Option<Day>> {
    Ok(missing(c, at, None)?.into_iter().map(|m| m.oldest).min())
}

/// The first day of the rows still kept whole at `at`: no delete of
/// checks reaches past [`KEEP_MS`] before it, and each monitor keeps its
/// last check before it, see [`crate::monitor::retention::prune`].
pub(crate) fn kept_day(at: i64) -> Day {
    Day(Day::of(at.saturating_sub(KEEP_MS)).0 + 1)
}

/// The last closed day at `at`.
fn last_closed(at: i64) -> Day {
    Day(Day::of(at.saturating_sub(CLOSE_MS)).0 - 1)
}

/// Each monitor behind a component with a closed day without a row at
/// `at`, or monitor `only` alone, in one statement, as the sweep asks
/// every 10 s. A monitor's days run from the earliest `history_from` of
/// its components, no earlier than the oldest rollup kept. Rows are made
/// upward from the newest, below the oldest when a component with
/// history moved the start earlier, and go when the monitor leaves its
/// last component, so they never have a gap and the oldest and the newest
/// row tell what is missing.
fn missing(c: &Connection, at: i64, only: Option<i64>) -> Result<Vec<Missing>> {
    let mut q = c.prepare_cached(
        "SELECT monitor_id, start,
         (SELECT min(day) FROM status_daily d WHERE d.monitor_id=m.monitor_id AND d.day>=m.start),
         (SELECT max(day) FROM status_daily d WHERE d.monitor_id=m.monitor_id AND d.day>=m.start)
         FROM (SELECT monitor_id, max(min(history_from), ?1) AS start FROM status_components
         WHERE ?2 IS NULL OR monitor_id=?2 GROUP BY monitor_id) m",
    )?;
    let rows = q.query_map(params![Day::of(at).0 - KEEP_DAYS, only], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    let closed = last_closed(at).0;
    let mut out = Vec::new();
    for row in rows {
        let (monitor, start, oldest, newest): (i64, i64, Option<i64>, Option<i64>) = row?;
        let (next, first) = match (oldest, newest) {
            (Some(oldest), Some(_)) if oldest > start => (oldest - 1, start),
            (Some(_), Some(newest)) => (newest + 1, newest + 1),
            _ => (start, start),
        };
        if next <= closed {
            out.push(Missing {
                monitor,
                next: Day(next),
                oldest: Day(first),
            });
        }
    }
    Ok(out)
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
    let mut i = frame(c, monitor, day, now)?;
    i.checks = checks(c, monitor, day)?;
    Ok(i)
}

/// [`input`] without the checks in the day, which are most of its rows.
fn frame(c: &Connection, monitor: i64, day: Day, now: i64) -> Result<Input> {
    let (start, end) = (day.start(), day.end());
    let (kind, created_at, every_s, first): (String, i64, i64, Option<i64>) = c
        .query_row(
            "SELECT kind, created_at, every_s, first_check_at FROM monitors WHERE id=?1",
            [monitor],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .with_context(|| format!("no monitor {monitor}"))?;
    let at = |sql: &str, t: i64| -> Result<Option<i64>> {
        Ok(c.prepare_cached(sql)?
            .query_row(params![monitor, t], |r| r.get(0))?)
    };
    let before = match at(
        "SELECT max(at) FROM checks WHERE monitor_id=?1 AND at<?2",
        start,
    )? {
        Some(t) => Before::Check(t),
        None if first.is_none_or(|first| first >= start) => Before::Never,
        None => Before::Gone,
    };
    let next = at(
        "SELECT min(at) FROM checks WHERE monitor_id=?1 AND at>=?2",
        end,
    )?;
    let mut every: Vec<(i64, i64)> = c
        .prepare_cached(
            "SELECT since, every_s*1000 FROM monitor_every WHERE monitor_id=?1 ORDER BY since",
        )?
        .query_map([monitor], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if every.is_empty() {
        every.push((0, every_s.saturating_mul(1000)));
    }
    let incidents = c
        .prepare_cached(
            "SELECT started_at, resolved_at FROM incidents WHERE monitor_id=?1 AND started_at<?3
             AND (resolved_at IS NULL OR resolved_at>?2)",
        )?
        .query_map(params![monitor, start, end], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Input {
        day,
        now,
        created_at,
        http: matches!(kind.as_str(), "http" | "tcp" | "dns"),
        before,
        checks: Vec::new(),
        next,
        every,
        incidents,
        components: windows(c, monitor, day)?,
    })
}

/// The times of monitor `monitor`'s checks in day `day`.
fn checks(c: &Connection, monitor: i64, day: Day) -> Result<Vec<i64>> {
    let mut q =
        c.prepare_cached("SELECT at FROM checks WHERE monitor_id=?1 AND at>=?2 AND at<?3")?;
    let rows = q.query_map(params![monitor, day.start(), day.end()], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Each component on monitor `monitor` with the windows of its published
/// maintenance that touch day `day`.
fn windows(c: &Connection, monitor: i64, day: Day) -> Result<Vec<(i64, Vec<Span>)>> {
    let components: Vec<i64> = c
        .prepare_cached("SELECT id FROM status_components WHERE monitor_id=?1 ORDER BY id")?
        .query_map([monitor], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut q = c.prepare_cached(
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
