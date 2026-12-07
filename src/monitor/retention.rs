//! Keep the history used by the 30-day uptime views, including incidents
//! that started earlier but overlap the window. Open incidents never expire.
//! The status pages' rollups, closed notices and drafts expire here too.

use crate::status::DAY_MS;
use anyhow::Result;
use rusqlite::{Connection, params};
use std::time::Duration;

/// How long one sweep may spend deleting, across every class. The sweep
/// runs in the one writer thread every 10 s, and ingest waits while it
/// runs, so 100 ms costs at most 1% of the writer's time and a burst a
/// tenth of a second of queue. The rate it buys is in `docs/design.md`,
/// "Bounds" of "Cron check-ins".
pub const BUDGET: Duration = Duration::from_millis(100);
/// Rows one statement deletes. Small enough that one takes milliseconds, so
/// the budget is overrun by at most one round of batches.
const BATCH: i64 = 1000;
/// How long checks and resolved incidents are kept.
pub const KEEP_MS: i64 = 30 * DAY_MS;
const KEEP_STARTS_MS: i64 = 60_000;
/// How long rollups and closed notices of the status pages are kept.
const KEEP_STATUS_MS: i64 = 400 * DAY_MS;
/// How long a draft of a status page is kept.
const KEEP_DRAFTS_MS: i64 = 7 * DAY_MS;

/// Each class: a statement that deletes up to `?2` rows older than `?1`,
/// how long its rows are kept, and whether the rollup of the status pages
/// still reads them, so its cutoff waits for the oldest day still to roll.
const CLASSES: [(&str, i64, bool); 11] = [
    // CROSS JOIN keeps monitors as the outer loop, so each monitor's old
    // rows are a range of checks_monitor_at instead of a scan of every check.
    (
        "DELETE FROM checks WHERE rowid IN (SELECT c.rowid FROM monitors m
         CROSS JOIN checks c ON c.monitor_id=m.id AND c.at<?1 LIMIT ?2)",
        KEEP_MS,
        true,
    ),
    (
        "DELETE FROM incidents WHERE rowid IN (SELECT rowid FROM incidents WHERE resolved_at<?1 LIMIT ?2)",
        KEEP_MS,
        true,
    ),
    (
        "DELETE FROM notifications WHERE rowid IN (SELECT rowid FROM notifications WHERE sent_at<?1 LIMIT ?2)",
        KEEP_MS,
        false,
    ),
    (
        "DELETE FROM notifications WHERE rowid IN (SELECT rowid FROM notifications WHERE failed_at<?1 LIMIT ?2)",
        KEEP_MS,
        false,
    ),
    (
        "DELETE FROM checkin_starts WHERE rowid IN (SELECT s.rowid FROM monitors m
         CROSS JOIN checkin_starts s ON s.monitor_id=m.id AND s.at<?1 LIMIT ?2)",
        KEEP_STARTS_MS,
        false,
    ),
    // An interval goes once a newer one of its monitor took over before
    // the oldest check kept, so no gap the rollup judges falls in it.
    (
        "DELETE FROM monitor_every WHERE (monitor_id,since) IN (SELECT e.monitor_id, e.since
         FROM monitor_every e WHERE EXISTS(SELECT 1 FROM monitor_every n
         WHERE n.monitor_id=e.monitor_id AND n.since>e.since AND n.since<?1) LIMIT ?2)",
        KEEP_MS,
        true,
    ),
    (
        "DELETE FROM status_daily WHERE (monitor_id,day) IN (SELECT d.monitor_id, d.day
         FROM monitors m CROSS JOIN status_daily d ON d.monitor_id=m.id AND d.day<?1/86400000 LIMIT ?2)",
        KEEP_STATUS_MS,
        false,
    ),
    (
        "DELETE FROM status_component_daily WHERE (component_id,day) IN (SELECT d.component_id, d.day
         FROM status_components s CROSS JOIN status_component_daily d
         ON d.component_id=s.id AND d.day<?1/86400000 LIMIT ?2)",
        KEEP_STATUS_MS,
        false,
    ),
    // A notice takes its updates with it.
    (
        "DELETE FROM status_notices WHERE id IN (SELECT id FROM status_notices
         WHERE published_at IS NOT NULL AND ends_at<?1 LIMIT ?2)",
        KEEP_STATUS_MS,
        false,
    ),
    (
        "DELETE FROM status_notices WHERE id IN (SELECT id FROM status_notices
         WHERE published_at IS NULL AND created_at<?1 LIMIT ?2)",
        KEEP_DRAFTS_MS,
        false,
    ),
    (
        "DELETE FROM status_updates WHERE id IN (SELECT id FROM status_updates
         WHERE published_at IS NULL AND created_at<?1 LIMIT ?2)",
        KEEP_DRAFTS_MS,
        false,
    ),
];

/// Deletes the rows that expired by `at` in rounds of one batch per class,
/// until no class has a full batch left or `budget` is spent, see
/// [`crate::retention::turns`]. The rows the rollup reads go no further
/// back than `held`, the start of its oldest day still to roll.
pub fn prune(c: &Connection, at: i64, held: i64, budget: Duration) -> Result<()> {
    crate::retention::turns(CLASSES.len(), budget, |class| {
        let Some((sql, keep, waits)) = CLASSES.get(class) else {
            return Ok(false);
        };
        let mut cutoff = at.saturating_sub(*keep);
        if *waits {
            cutoff = cutoff.min(held);
        }
        let deleted = c.execute(sql, params![cutoff, BATCH])?;
        Ok(i64::try_from(deleted).is_ok_and(|n| n >= BATCH))
    })
}
