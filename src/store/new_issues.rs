//! The cap on new issues per project per hour. A sender with a project's
//! key decides the fingerprint, so without it every event could open an
//! issue: a row that stays until retention, a new-issue alert on every
//! channel, and an issue list nobody can read.
//!
//! The writer thread keeps the counts in memory: it is the only one that
//! opens issues, and a restart that forgets them lets a project open at
//! most the cap again in that hour.

use crate::{
    event::{ErrorEvent, Timestamp},
    grouping::Grouping,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

/// The default of `--max-new-issues-per-hour`. A deploy that breaks a busy
/// app opens tens of new issues in its first hour, a broken grouping a few
/// hundred; a sender over this opens issues no person reads.
pub const DEFAULT_PER_HOUR: u32 = 1_000;
/// The client report reason of an event that would have opened an issue
/// past the cap.
pub const OVER_CAP: &str = "davy_issue_cap";
const HOUR_MS: i64 = 3_600_000;

#[derive(Clone)]
pub struct NewIssues {
    per_hour: u32,
    /// The hour of receipt each project last opened an issue in, and how
    /// many it opened in it.
    opened: HashMap<i64, (i64, u32)>,
}
impl NewIssues {
    pub fn new(per_hour: u32) -> Self {
        Self {
            per_hour,
            opened: HashMap::new(),
        }
    }
    /// Whether `project` may open another issue at `received_at`. The hour
    /// is the server's clock, not the event's timestamp, which the sender
    /// sets.
    pub fn room(&self, project: i64, received_at: Timestamp) -> bool {
        match self.opened.get(&project) {
            Some(&(hour, n)) => hour < received_at.div_euclid(HOUR_MS) || n < self.per_hour,
            None => true,
        }
    }
    /// Counts an issue `project` opened at `received_at`.
    pub fn opened(&mut self, project: i64, received_at: Timestamp) {
        let hour = received_at.div_euclid(HOUR_MS);
        let entry = self.opened.entry(project).or_insert((hour, 0));
        if entry.0 < hour {
            *entry = (hour, 0);
        }
        entry.1 = entry.1.saturating_add(1);
    }
}
impl Default for NewIssues {
    fn default() -> Self {
        Self::new(DEFAULT_PER_HOUR)
    }
}

/// Opens the issue of `g` for `e` when it has none, or starts it again
/// when it has no event left. Returns whether it did, and `None` when the
/// cap kept it from doing so: an issue that has events takes the event
/// whatever the cap.
pub(super) fn open(
    c: &Connection,
    project: i64,
    g: &Grouping,
    e: &ErrorEvent,
    issues: &mut NewIssues,
) -> Result<Option<bool>> {
    if !issues.room(project, e.received_at) {
        let count: Option<i64> = c
            .query_row(
                "SELECT event_count FROM issues WHERE project_id=?1 AND grouping_version=?2 AND fingerprint=?3",
                params![project, g.version, g.fingerprint],
                |r| r.get(0),
            )
            .optional()?;
        return Ok(count.is_some_and(|n| n > 0).then_some(false));
    }
    // An id is never used twice, so a link sent for an issue that expired
    // does not lead to another, see src/retention/errors.rs.
    let created = c.execute("INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,culprit,level,status,first_seen,last_seen,event_count) VALUES (max(coalesce((SELECT max(id) FROM issues),0),coalesce((SELECT id FROM id_floor WHERE name='issues'),0))+1,?1,?2,?3,?4,?5,?6,'unresolved',?7,?7,0) ON CONFLICT(project_id,grouping_version,fingerprint) DO NOTHING", params![project,g.version,g.fingerprint,g.title,g.culprit,e.level.as_str(),e.timestamp])? == 1;
    // An issue with no event left waits only for its feedback to be
    // unlinked, so the error starts it again as a new issue would start.
    let revived = !created && c.execute("UPDATE issues SET title=?4,culprit=?5,level=?6,status='unresolved',resolved_in_release=NULL,resolved_at=NULL,regressed_at=NULL,first_seen=?7,last_seen=?7 WHERE project_id=?1 AND grouping_version=?2 AND fingerprint=?3 AND event_count=0", params![project,g.version,g.fingerprint,g.title,g.culprit,e.level.as_str(),e.timestamp])? == 1;
    if created || revived {
        issues.opened(project, e.received_at);
    }
    Ok(Some(created || revived))
}

#[cfg(test)]
#[path = "new_issues_tests.rs"]
mod tests;
