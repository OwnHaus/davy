//! Holding and releasing the `monitor.down` of an incident that opens
//! inside a maintenance window ("Maintenance windows" in `docs/design.md`).
//! The hold is decided once, as the incident opens, and released by time,
//! so the release never reads the window again.

use super::maintenance::{Hold, MAX_HOLD, hold};
use crate::alert::{self, Incident, Notice, Released};
use crate::event::Timestamp;
use anyhow::Result;
use rusqlite::{Connection, params};
use std::time::Duration;

/// The most held alerts one sweep sends. The rest go at the next sweep,
/// 10 s later.
const RELEASED: i64 = 1000;

/// How far past the longest hold a hold may end before the sweep takes it
/// for one set by a clock that ran ahead, and releases it.
const SLACK: Duration = Duration::from_hours(24);

/// The open incidents whose hold ended by `?1`, or ends after `?3`, which
/// only a clock that ran ahead sets, at most `?2`. Both ranges are read
/// through the partial index `incidents_held`, which holds only held
/// incidents.
pub(super) const DUE: &str =
    "SELECT m.project_id,i.id,i.monitor_id,m.name,i.reason,i.held_by,i.started_at
     FROM incidents i JOIN monitors m ON m.id=i.monitor_id
     WHERE (i.held_until<=?1 OR i.held_until>?3) AND i.resolved_at IS NULL
     ORDER BY i.held_until,i.id LIMIT ?2";

/// Moves the hold of the incidents window `?1` still holds at `?2`.
pub(super) const MOVED: &str =
    "UPDATE incidents SET held_until=?3 WHERE held_until>?2 AND held_by=?1";

/// What the windows that cover `monitor` hold of an incident that opens at
/// `at`, read in the transaction that opens it.
pub(super) fn of(c: &Connection, monitor: i64, at: Timestamp) -> Result<Option<Hold>> {
    let windows = super::maintenance_store::covering(c, monitor, at)?;
    Ok(hold(&windows, at))
}

/// Sends the `monitor.down` of each incident whose hold ended by `at`,
/// oldest first, and marks it sent. A sweep that runs late, or after the
/// next run of a recurring window began, sends the same alerts. An alert
/// a full channel would drop stays held for the next sweep, so a large
/// release fills the outbox as it drains and loses none.
pub(super) fn release(c: &Connection, at: Timestamp) -> Result<()> {
    type Due = (i64, Incident, Option<i64>, Timestamp);
    let ahead = Timestamp::try_from((MAX_HOLD + SLACK).as_millis())
        .map_or(Timestamp::MAX, |far| at.saturating_add(far));
    let due: Vec<Due> = c
        .prepare(DUE)?
        .query_map(params![at, RELEASED, ahead], |r| {
            let incident = Incident {
                id: r.get(1)?,
                monitor: r.get(2)?,
                name: r.get(3)?,
                reason: r.get(4)?,
                started_at: r.get(6)?,
                released: None,
            };
            Ok((r.get(0)?, incident, r.get(5)?, r.get(6)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut sent = c.prepare("UPDATE incidents SET held_until=NULL WHERE id=?1")?;
    for (project, incident, by, started_at) in due {
        let id = incident.id;
        let notice = held_down(incident, by, started_at);
        if !alert::store::room(c, project, &notice)? {
            continue;
        }
        sent.execute([id])?;
        alert::store::notify(c, project, &notice, at)?;
    }
    Ok(())
}

/// The `monitor.down` of `incident`, held by window `by` since
/// `started_at`.
pub(super) fn held_down(incident: Incident, by: Option<i64>, started_at: Timestamp) -> Notice {
    Notice::MonitorDown(Incident {
        released: by.map(|by| Released { by, started_at }),
        ..incident
    })
}

/// Moves the hold of each incident window `id` still holds at `now` to
/// `until`: the new end of its run after an edit, or `now` when it ends or
/// goes, so the next sweep with room sends them. An incident whose
/// hold already ended keeps it, as the sweep sends it next.
pub(super) fn moved(c: &Connection, id: i64, now: Timestamp, until: Timestamp) -> Result<()> {
    c.execute(MOVED, params![id, now, until])?;
    Ok(())
}

/// Decides again the hold of the incident of `monitor` still held at `now`,
/// as the monitor moves to another project: the windows that cover it now
/// hold it, or none does and the next sweep sends its alert.
pub(super) fn moved_monitor(c: &Connection, monitor: i64, now: Timestamp) -> Result<()> {
    let (by, until) = of(c, monitor, now)?.map_or((None, now), |h| (Some(h.by), h.until));
    c.execute(
        "UPDATE incidents SET held_by=coalesce(?2,held_by),held_until=?3
         WHERE monitor_id=?1 AND resolved_at IS NULL AND held_until>?4",
        params![monitor, by, until, now],
    )?;
    Ok(())
}
