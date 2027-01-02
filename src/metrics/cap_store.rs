//! Where the series cap is kept: each project's own in
//! `projects.metric_series`, the server's default in `server_defaults`,
//! and what the book counted each day in `metric_days`. See "The cap"
//! under "Metrics" in docs/design.md.

use super::cap::{Book, Caps, DEFAULT_SERIES, Day};
use anyhow::Result;
use jiff::civil::Date;
use rusqlite::{Connection, OptionalExtension as _, params};
use std::{sync::Arc, time::Duration};

/// The row of `server_defaults` that holds `davy serve --metric-series`.
const DEFAULT_NAME: &str = "metric_series";

/// Records the series cap `davy serve --metric-series` started with, for
/// `davy project quota` to show.
pub fn record_default(c: &Connection, cap: u32) -> Result<()> {
    c.execute(
        "INSERT INTO server_defaults(name, value) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET value=excluded.value",
        params![DEFAULT_NAME, cap],
    )?;
    Ok(())
}

/// The series cap the last `davy serve` started with, and
/// [`DEFAULT_SERIES`] before any server recorded one.
pub fn default(c: &Connection) -> Result<u32> {
    let value: Option<Option<i64>> = c
        .query_row(
            "SELECT value FROM server_defaults WHERE name=?1",
            [DEFAULT_NAME],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value
        .flatten()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(DEFAULT_SERIES))
}

/// The own series cap of `project`, `None` for the server's default.
pub fn project(c: &Connection, project: i64) -> Result<Option<u32>> {
    let cap: Option<i64> = c.query_row(
        "SELECT metric_series FROM projects WHERE id=?1",
        [project],
        |r| r.get(0),
    )?;
    Ok(cap.and_then(|n| u32::try_from(n).ok()))
}

/// Sets the own series cap of `project`, `None` for the server's default.
/// The column's check keeps it within the cap's bounds.
pub fn set(c: &Connection, project: i64, cap: Option<u32>) -> Result<()> {
    c.execute(
        "UPDATE projects SET metric_series=?2 WHERE id=?1",
        params![project, cap],
    )?;
    Ok(())
}

/// The caps in force: the server's `default`, and each project's own,
/// with the slugs the warning names projects by.
pub fn caps(c: &Connection, default: Option<u32>) -> Result<Caps> {
    let mut caps = Caps {
        default,
        ..Caps::default()
    };
    let mut q = c.prepare_cached("SELECT id, slug, metric_series FROM projects")?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
        ))
    })?;
    for row in rows {
        let (id, slug, cap) = row?;
        if let Some(cap) = cap.and_then(|n| u32::try_from(n).ok()) {
            caps.projects.insert(id, cap);
        }
        caps.slugs.insert(id, slug);
    }
    Ok(caps)
}

/// Reads the caps into `book` every `period`, as a change of `davy
/// project quota --metric-series` reaches a running server.
pub async fn reload_every(c: Connection, book: Arc<Book>, default: u32, period: Duration) {
    let mut ticks = tokio::time::interval(period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        match caps(&c, Some(default)) {
            Ok(caps) => book.set_caps(caps),
            Err(e) => crate::self_report::warn("metrics", format_args!("caps not read: {e:#}")),
        }
    }
}

/// Adds what the book counted to `metric_days`: the series and names a
/// project keeps are the most it kept, the other counts add up. A
/// project being removed or deleted since is skipped, so a flush after
/// the removal sweep puts back no row it took.
pub fn write_days(c: &Connection, days: &[(Date, i64, Day)]) -> Result<()> {
    let mut q = c.prepare_cached(
        "INSERT INTO metric_days(day, project_id, series, names, overflow, refused,
           points, bytes, rows, skipped, baselines, filtered)
         SELECT ?1, id, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12 FROM projects
         WHERE id=?2 AND id NOT IN (SELECT id FROM removed_projects)
         ON CONFLICT(day, project_id) DO UPDATE SET
           series=max(series, excluded.series),
           names=max(names, excluded.names),
           overflow=overflow + excluded.overflow,
           refused=refused + excluded.refused,
           points=points + excluded.points,
           bytes=bytes + excluded.bytes,
           rows=rows + excluded.rows,
           skipped=skipped + excluded.skipped,
           baselines=baselines + excluded.baselines,
           filtered=filtered + excluded.filtered",
    )?;
    for (day, project, d) in days {
        let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        q.execute(params![
            day.to_string(),
            project,
            n(d.series),
            n(d.names),
            n(d.overflow),
            n(d.refused),
            n(d.points),
            n(d.bytes),
            n(d.rows),
            n(d.skipped),
            n(d.baselines),
            n(d.filtered),
        ])?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "cap_store_tests.rs"]
mod tests;
