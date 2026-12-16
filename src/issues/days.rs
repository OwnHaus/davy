//! The last [`DAYS`] UTC days of one issue: its events per day and the
//! release with the most of them, for the calendar on the issue page.
//!
//! Grouping `events` per day and release sorts every event of the issue,
//! 1.6 s for 3 million even with a covering index, while the read connection
//! is one mutex every page shares. `issue_days` keeps those groups instead,
//! one row per issue, day and release, and triggers on `events` keep it in
//! step with every insert, delete and change of an event's issue, time or
//! release, retention and project removal included. Timings in
//! docs/design.md, "The 14 weeks of an issue".

use crate::{event::Timestamp, retention::DAY_MS};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;

/// Days of the calendar, 14 weeks, the last one today.
pub const DAYS: usize = 98;

/// The table, filled from the events stored so far, and its triggers. A
/// release of none counts as `''`, as the key may not be null, so an empty
/// release counts as none too. The triggers see plain `INSERT`, `DELETE`
/// and `UPDATE` only: an `INSERT OR REPLACE` into `events` deletes the row
/// it replaces without firing the delete trigger, as `recursive_triggers`
/// is off, so a writer of `events` uses plain statements.
pub const MIGRATION: &str = "CREATE TABLE issue_days(issue_id INTEGER NOT NULL REFERENCES issues(id), day INTEGER NOT NULL, release TEXT NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(issue_id, day, release)) WITHOUT ROWID;
INSERT INTO issue_days SELECT issue_id, timestamp - ((timestamp % 86400000) + 86400000) % 86400000, coalesce(release, ''), count(*) FROM events GROUP BY 1, 2, 3;
CREATE TRIGGER events_days_insert AFTER INSERT ON events BEGIN
INSERT INTO issue_days VALUES(new.issue_id, new.timestamp - ((new.timestamp % 86400000) + 86400000) % 86400000, coalesce(new.release, ''), 1) ON CONFLICT DO UPDATE SET count=count+1;
END;
CREATE TRIGGER events_days_delete AFTER DELETE ON events BEGIN
UPDATE issue_days SET count=count-1 WHERE issue_id=old.issue_id AND day=old.timestamp - ((old.timestamp % 86400000) + 86400000) % 86400000 AND release=coalesce(old.release, '');
DELETE FROM issue_days WHERE issue_id=old.issue_id AND day=old.timestamp - ((old.timestamp % 86400000) + 86400000) % 86400000 AND release=coalesce(old.release, '') AND count<=0;
END;
CREATE TRIGGER events_days_update AFTER UPDATE OF issue_id, timestamp, release ON events BEGIN
UPDATE issue_days SET count=count-1 WHERE issue_id=old.issue_id AND day=old.timestamp - ((old.timestamp % 86400000) + 86400000) % 86400000 AND release=coalesce(old.release, '');
DELETE FROM issue_days WHERE issue_id=old.issue_id AND day=old.timestamp - ((old.timestamp % 86400000) + 86400000) % 86400000 AND release=coalesce(old.release, '') AND count<=0;
INSERT INTO issue_days VALUES(new.issue_id, new.timestamp - ((new.timestamp % 86400000) + 86400000) % 86400000, coalesce(new.release, ''), 1) ON CONFLICT DO UPDATE SET count=count+1;
END;";
/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP TRIGGER events_days_update; DROP TRIGGER events_days_delete; DROP TRIGGER events_days_insert; DROP TABLE issue_days;";

/// One day of the calendar.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct IssueDay {
    pub count: u32,
    /// The release with the most events that day, the first in byte order
    /// among equals, null when no event of the day names one.
    pub release: Option<String>,
}

/// The start of the first of [`DAYS`] UTC days that end with the day of
/// `now`.
#[expect(clippy::cast_possible_wrap, reason = "DAYS is 98")]
pub fn days_from(now: Timestamp) -> Timestamp {
    (now.div_euclid(DAY_MS) - (DAYS as i64 - 1)) * DAY_MS
}

/// Where error retention begins, `cutoff`, when that is after `from`, the
/// start of the calendar: the days before it are deleted, not quiet.
pub fn kept_from(from: Timestamp, cutoff: Timestamp) -> Option<Timestamp> {
    (cutoff > from).then_some(cutoff)
}

/// The [`DAYS`] days of `issue` from `from`, oldest first, in one read of
/// a range of the primary key.
pub fn days(c: &Connection, issue: i64, from: Timestamp) -> Result<Vec<IssueDay>> {
    let mut q = c.prepare_cached(
        "SELECT day, release, count FROM issue_days WHERE issue_id=?1 AND day>=?2 AND day<?3",
    )?;
    let to = from + DAY_MS * i64::try_from(DAYS)?;
    let rows = q.query_map(params![issue, from, to], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, u32>(2)?,
        ))
    })?;
    let mut days = vec![Top::default(); DAYS];
    for row in rows {
        let (day, release, count) = row?;
        if let Some(top) = usize::try_from((day - from) / DAY_MS)
            .ok()
            .and_then(|i| days.get_mut(i))
        {
            top.add(release, count);
        }
    }
    Ok(days.into_iter().map(Top::day).collect())
}

/// A day being folded: its count, and the named release with the most
/// events so far.
#[derive(Clone, Default)]
struct Top {
    count: u32,
    best: Option<(u32, String)>,
}

impl Top {
    fn add(&mut self, release: String, count: u32) {
        self.count = self.count.saturating_add(count);
        if release.is_empty() {
            return;
        }
        let wins = self.best.as_ref().is_none_or(|(most, name)| {
            count > *most || (count == *most && release.as_bytes() < name.as_bytes())
        });
        if wins {
            self.best = Some((count, release));
        }
    }

    fn day(self) -> IssueDay {
        IssueDay {
            count: self.count,
            release: self.best.map(|(_, name)| name),
        }
    }
}

#[cfg(test)]
#[path = "days_tests.rs"]
mod tests;
