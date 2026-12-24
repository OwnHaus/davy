//! The cap on new issues per project per hour. A sender with a project's
//! key decides the fingerprint, so without it every event could open an
//! issue: a row that stays until retention, a new-issue alert on every
//! channel, and an issue list nobody can read.
//!
//! The counts live in `issue_caps`, written in the transaction that opens
//! the issue: a batch that rolls back takes its counts back with it, a
//! restart keeps them, and `project_status` reads them. The first event
//! the cap keeps out in an hour queues an `issue.cap` notice, and the
//! writer warns once the batch is stored.

use crate::{
    alert::{IssueCap, Notice},
    event::{ErrorEvent, Timestamp},
    grouping::Grouping,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

/// The default of `--max-new-issues-per-hour`. A deploy that breaks a busy
/// app opens tens of new issues in its first hour, a broken grouping a few
/// hundred; a sender over this opens issues no person reads.
pub const DEFAULT_PER_HOUR: u32 = 1_000;
/// The client report reason of an event that would have opened an issue
/// past the cap.
pub const OVER_CAP: &str = "davy_issue_cap";
/// One row per project: the hour of receipt it last counted in, the
/// issues it opened and the events the cap dropped in that hour, and the
/// cap that applied.
pub const MIGRATION: &str = "CREATE TABLE issue_caps(project_id INTEGER PRIMARY KEY REFERENCES projects(id), hour INTEGER NOT NULL, opened INTEGER NOT NULL, dropped INTEGER NOT NULL, per_hour INTEGER NOT NULL);";
/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP TABLE issue_caps;";
const HOUR_MS: i64 = 3_600_000;

pub struct NewIssues {
    per_hour: u32,
    /// What to warn of once the batch that counted it is stored.
    pub(super) reached: Vec<String>,
    /// Set by every server: the writer decides the rules of an event that
    /// opens or reopens an issue, see src/rules/writer.rs. It rides here
    /// as this is the writer's state that reaches `store::add`. Tests of
    /// other things leave it unset.
    pub(super) rules: Option<crate::rules::writer::OnEvents>,
}
impl NewIssues {
    pub fn new(per_hour: u32) -> Self {
        Self {
            per_hour,
            reached: Vec::new(),
            rules: None,
        }
    }
    /// The same, deciding rules on events with `rules`.
    #[must_use]
    pub fn with_rules(self, rules: crate::rules::writer::OnEvents) -> Self {
        Self {
            rules: Some(rules),
            ..self
        }
    }
    /// Warns of each project that reached the cap in the batch just
    /// stored.
    pub(super) fn stored(&mut self) {
        for warning in self.reached.drain(..) {
            crate::self_report::warn("issues", warning);
        }
    }
    /// Forgets what the batch that rolled back would have warned of.
    pub(super) fn rolled_back(&mut self) {
        self.reached.clear();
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
/// whatever the cap. The hour is the server's clock, not the event's
/// timestamp, which the sender sets.
pub(super) fn open(
    c: &Connection,
    project: i64,
    g: &Grouping,
    e: &ErrorEvent,
    issues: &mut NewIssues,
) -> Result<Option<bool>> {
    let hour = e.received_at.div_euclid(HOUR_MS) * HOUR_MS;
    if !room(c, project, hour, issues.per_hour)? {
        let count: Option<i64> = c
            .query_row(
                "SELECT event_count FROM issues WHERE project_id=?1 AND grouping_version=?2 AND fingerprint=?3",
                params![project, g.version, g.fingerprint],
                |r| r.get(0),
            )
            .optional()?;
        let kept = count.is_some_and(|n| n > 0);
        if !kept {
            let (dropped, counted) =
                count_one(c, project, hour, issues.per_hour, Counted::Dropped)?;
            if dropped == 1 {
                reached(c, project, counted, e.received_at, issues)?;
            }
        }
        return Ok(kept.then_some(false));
    }
    // An id is never used twice, so a link sent for an issue that expired
    // does not lead to another, see src/retention/errors.rs.
    let created = c.execute("INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,culprit,level,status,first_seen,last_seen,event_count) VALUES (max(coalesce((SELECT max(id) FROM issues),0),coalesce((SELECT id FROM id_floor WHERE name='issues'),0))+1,?1,?2,?3,?4,?5,?6,'unresolved',?7,?7,0) ON CONFLICT(project_id,grouping_version,fingerprint) DO NOTHING", params![project,g.version,g.fingerprint,g.title,g.culprit,e.level.as_str(),e.timestamp])? == 1;
    // An issue with no event left waits only for its feedback to be
    // unlinked, so the error starts it again as a new issue would start.
    let revived = !created && c.execute("UPDATE issues SET title=?4,culprit=?5,level=?6,status='unresolved',resolved_in_release=NULL,resolved_at=NULL,regressed_at=NULL,first_seen=?7,last_seen=?7 WHERE project_id=?1 AND grouping_version=?2 AND fingerprint=?3 AND event_count=0", params![project,g.version,g.fingerprint,g.title,g.culprit,e.level.as_str(),e.timestamp])? == 1;
    if created || revived {
        count_one(c, project, hour, issues.per_hour, Counted::Opened)?;
    }
    Ok(Some(created || revived))
}

/// What the cap did to a project in the current hour of receipt, as
/// `project_status` shows it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ThisHour {
    /// The cap that applied, the server's `--max-new-issues-per-hour`.
    pub per_hour: i64,
    /// Issues the project opened or started again in the hour.
    pub opened: i64,
    /// Error events not stored because they would have opened another.
    pub dropped: i64,
    /// The start of the next hour, when the count starts again.
    pub resets_at: String,
}

/// What the cap did to `project` in the hour it counts in at `now`, `None`
/// in an hour it opened no issue and lost no event. That is the hour of
/// `now`, or the next one after a clock stepped back across the hour, see
/// [`count_one`].
pub fn this_hour(c: &Connection, project: i64, now: Timestamp) -> Result<Option<ThisHour>> {
    let hour = now.div_euclid(HOUR_MS) * HOUR_MS;
    Ok(c.query_row(
        "SELECT per_hour,opened,dropped,hour FROM issue_caps
         WHERE project_id=?1 AND hour BETWEEN ?2 AND ?2+?3",
        params![project, hour, HOUR_MS],
        |r| {
            Ok(ThisHour {
                per_hour: r.get(0)?,
                opened: r.get(1)?,
                dropped: r.get(2)?,
                resets_at: crate::time::rfc3339_ms(r.get::<_, i64>(3)? + HOUR_MS),
            })
        },
    )
    .optional()?)
}

/// Queues the notice that `project` reached the cap in `hour`, and the
/// warning the writer gives once the batch is stored.
fn reached(
    c: &Connection,
    project: i64,
    hour: Timestamp,
    at: Timestamp,
    issues: &mut NewIssues,
) -> Result<()> {
    let cap = IssueCap {
        per_hour: i64::from(issues.per_hour),
        resets_at: crate::time::rfc3339_ms(hour + HOUR_MS),
    };
    let slug: String = c.query_row("SELECT slug FROM projects WHERE id=?1", [project], |r| {
        r.get(0)
    })?;
    issues.reached.push(format!(
        "project {slug:?} reached the cap of {} new issues an hour, so errors that would open another are not stored until {}",
        cap.per_hour, cap.resets_at
    ));
    crate::alert::store::notify(c, project, &Notice::IssueCap(cap), at)
}

/// Whether `project` may open another issue in `hour`.
fn room(c: &Connection, project: i64, hour: Timestamp, per_hour: u32) -> Result<bool> {
    let counted: Option<(i64, i64)> = c
        .query_row(
            "SELECT hour,opened FROM issue_caps WHERE project_id=?1",
            [project],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(counted.is_none_or(|(at, opened)| stale(at, hour) || opened < i64::from(per_hour)))
}

/// Whether the count of the row of `at` no longer applies in `hour`: it is
/// of an earlier hour, or of one more than an hour ahead, which only a
/// clock that stepped forward and back again wrote. Within an hour ahead
/// the row still counts, so a clock stepping back across the hour cannot
/// open a second hour's issues.
fn stale(at: Timestamp, hour: Timestamp) -> bool {
    at < hour || at > hour + HOUR_MS
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Counted {
    Opened,
    Dropped,
}

/// Counts one issue opened or one event dropped in `hour`, and returns the
/// events dropped so far and the hour they count in. A [`stale`] row
/// starts again from none in `hour`; a clock that stepped back by up to an
/// hour counts in the hour the row has.
fn count_one(
    c: &Connection,
    project: i64,
    hour: Timestamp,
    per_hour: u32,
    what: Counted,
) -> Result<(i64, Timestamp)> {
    let opened = i64::from(what == Counted::Opened);
    Ok(c.query_row(
        "INSERT INTO issue_caps(project_id,hour,opened,dropped,per_hour) VALUES (?1,?2,?3,1-?3,?4)
         ON CONFLICT(project_id) DO UPDATE SET
           opened=CASE WHEN excluded.hour>hour OR hour>excluded.hour+?5 THEN excluded.opened ELSE opened+excluded.opened END,
           dropped=CASE WHEN excluded.hour>hour OR hour>excluded.hour+?5 THEN excluded.dropped ELSE dropped+excluded.dropped END,
           hour=CASE WHEN hour>excluded.hour+?5 THEN excluded.hour ELSE max(hour,excluded.hour) END,
           per_hour=excluded.per_hour
         RETURNING dropped,hour",
        params![project, hour, opened, per_hour, HOUR_MS],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

#[cfg(test)]
#[path = "new_issues_tests.rs"]
mod tests;
