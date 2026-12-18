//! Keep the history used by the 30-day uptime views, including incidents
//! that started earlier but overlap the window. Open incidents never expire.
//! The status pages' rollups, closed notices and drafts expire here too.

use crate::status::{DAY_MS, rollup::kept_day};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, time::Duration};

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

/// Whether the rollup of the status pages reads a class.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rollup {
    /// It does not, so its cutoff is its own.
    No,
    /// It does, so its cutoff waits for the oldest day still to roll.
    Reads,
    /// It does, and its statement keeps each monitor's last row before
    /// `?3`, the start of the oldest day whose checks are kept: a day
    /// rolled again reads the check before it to judge its first gap.
    ReadsBefore,
}

/// Each class: a statement that deletes up to `?2` rows older than `?1`,
/// how long its rows are kept, whether the rollup of the status pages
/// reads them, and whether the statement returns the status page of each
/// row, whose `version` then changes, as the pages' caches are keyed by it,
/// with the end of a published notice, which the page's `changed_at`
/// keeps, so its `updated` does not go back.
pub(super) const CLASSES: [(&str, i64, Rollup, bool); 11] = [
    // CROSS JOIN keeps monitors as the outer loop, so each monitor's old
    // rows are a range of checks_monitor_at instead of a scan of every check.
    // The check kept is one row per monitor, found by the same index.
    (
        "DELETE FROM checks WHERE rowid IN (SELECT c.rowid FROM monitors m
         CROSS JOIN checks c ON c.monitor_id=m.id AND c.at<?1
         WHERE c.rowid IS NOT (SELECT k.rowid FROM checks k WHERE k.monitor_id=m.id AND k.at<?3
         ORDER BY k.at DESC LIMIT 1) LIMIT ?2)",
        KEEP_MS,
        Rollup::ReadsBefore,
        false,
    ),
    (
        "DELETE FROM incidents WHERE rowid IN (SELECT rowid FROM incidents WHERE resolved_at<?1 LIMIT ?2)",
        KEEP_MS,
        Rollup::Reads,
        false,
    ),
    (
        "DELETE FROM notifications WHERE rowid IN (SELECT rowid FROM notifications WHERE sent_at<?1 LIMIT ?2)",
        KEEP_MS,
        Rollup::No,
        false,
    ),
    (
        "DELETE FROM notifications WHERE rowid IN (SELECT rowid FROM notifications WHERE failed_at<?1 LIMIT ?2)",
        KEEP_MS,
        Rollup::No,
        false,
    ),
    (
        "DELETE FROM checkin_starts WHERE rowid IN (SELECT s.rowid FROM monitors m
         CROSS JOIN checkin_starts s ON s.monitor_id=m.id AND s.at<?1 LIMIT ?2)",
        KEEP_STARTS_MS,
        Rollup::No,
        false,
    ),
    // An interval goes once a newer one of its monitor took over before
    // the oldest check kept, the one kept before `?3` too, so no gap the
    // rollup judges falls in it.
    (
        "DELETE FROM monitor_every WHERE (monitor_id,since) IN (SELECT * FROM (SELECT e.monitor_id, e.since
         FROM monitor_every e WHERE EXISTS(SELECT 1 FROM monitor_every n
         WHERE n.monitor_id=e.monitor_id AND n.since>e.since AND n.since<?1 AND n.since<=coalesce(
         (SELECT max(k.at) FROM checks k WHERE k.monitor_id=e.monitor_id AND k.at<?3), ?1)) LIMIT ?2))",
        KEEP_MS,
        Rollup::ReadsBefore,
        false,
    ),
    (
        "DELETE FROM status_daily WHERE (monitor_id,day) IN (SELECT * FROM (SELECT d.monitor_id, d.day
         FROM monitors m CROSS JOIN status_daily d ON d.monitor_id=m.id AND d.day<?1/86400000 LIMIT ?2))",
        KEEP_STATUS_MS,
        Rollup::No,
        false,
    ),
    (
        "DELETE FROM status_component_daily WHERE (component_id,day) IN (SELECT * FROM (SELECT d.component_id, d.day
         FROM status_components s CROSS JOIN status_component_daily d
         ON d.component_id=s.id AND d.day<?1/86400000 LIMIT ?2))",
        KEEP_STATUS_MS,
        Rollup::No,
        false,
    ),
    // A notice takes its updates with it.
    (
        "DELETE FROM status_notices WHERE id IN (SELECT id FROM status_notices
         WHERE published_at IS NOT NULL AND ends_at<?1 LIMIT ?2) RETURNING page_id, ends_at",
        KEEP_STATUS_MS,
        Rollup::No,
        true,
    ),
    (
        "DELETE FROM status_notices WHERE id IN (SELECT id FROM status_notices
         WHERE published_at IS NULL AND created_at<?1 LIMIT ?2) RETURNING page_id, NULL",
        KEEP_DRAFTS_MS,
        Rollup::No,
        true,
    ),
    (
        "DELETE FROM status_updates WHERE id IN (SELECT id FROM status_updates
         WHERE published_at IS NULL AND created_at<?1 LIMIT ?2)
         RETURNING (SELECT page_id FROM status_notices WHERE id=notice_id), NULL",
        KEEP_DRAFTS_MS,
        Rollup::No,
        true,
    ),
];

/// Deletes the rows that expired by `at` in rounds of one batch per class,
/// until no class has a full batch left or `budget` is spent, see
/// [`crate::retention::turns`]. The rows the rollup reads go no further
/// back than `held`, the cutoff [`crate::status::rollup::roll`] returns.
pub fn prune(c: &Connection, at: i64, held: i64, budget: Duration) -> Result<()> {
    crate::retention::turns(CLASSES.len(), budget, |class| {
        let Some(&(sql, keep, rolled, pages)) = CLASSES.get(class) else {
            return Ok(false);
        };
        let mut cutoff = at.saturating_sub(keep);
        if rolled != Rollup::No {
            cutoff = cutoff.min(held);
        }
        let deleted = if rolled == Rollup::ReadsBefore {
            c.execute(sql, params![cutoff, BATCH, kept_day(at).start()])?
        } else if pages {
            let rows: Vec<(i64, Option<i64>)> = c
                .prepare_cached(sql)?
                .query_map(params![cutoff, BATCH], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let deleted = rows.len();
            let mut pages = BTreeMap::new();
            for (page, ended) in rows {
                let last = pages.entry(page).or_insert(ended);
                *last = (*last).max(ended);
            }
            let mut bump = c.prepare_cached(
                "UPDATE status_pages SET version=version+1,
                 changed_at=max(changed_at,coalesce(?2,changed_at)) WHERE id=?1",
            )?;
            for (page, ended) in pages {
                bump.execute(params![page, ended])?;
            }
            deleted
        } else {
            c.execute(sql, params![cutoff, BATCH])?
        };
        Ok(i64::try_from(deleted).is_ok_and(|n| n >= BATCH))
    })
}
