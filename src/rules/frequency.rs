//! The read of an `issue.frequency` rule: which issues of its project had
//! at least `threshold` events in the window that ends at `now`. See "The
//! evaluator" in docs/design.md.

use crate::event::{Level, Timestamp};
use rusqlite::{Connection, OptionalExtension, params};

/// The issues a pass reads at most per rule. One more is asked for, so a
/// read knows it was capped.
pub const MAX_CANDIDATES: usize = 200;
/// The candidates a read asks for: one more than it reads.
const ASKED: i64 = 201;
const HOUR_MS: Timestamp = 3_600_000;
/// How far past a pass's `now` an issue may be last seen and still be a
/// candidate. The time of an error event is the client's and is not
/// clamped, so without a bound issues seen far ahead would take every
/// candidate's place; logs and spans are taken up to 24 h ahead too.
pub const AHEAD_MS: Timestamp = 24 * HOUR_MS;

/// What a frequency rule read, each issue with its count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Read {
    /// The issues at the threshold or over it, each with the threshold as
    /// its count: the exact count stops there.
    pub over: Vec<(i64, i64)>,
    /// The issues under it, each with its count: the exact one when the
    /// read asked for it, else the hourly sum, which is at least that.
    pub under: Vec<(i64, i64)>,
    /// More than [`MAX_CANDIDATES`] issues had an event in the window, so
    /// the newest were read.
    pub capped: bool,
}

/// The condition of a frequency rule.
#[derive(Clone, Copy, Debug)]
pub struct Frequency {
    pub threshold: u32,
    /// The window in milliseconds.
    pub window_ms: i64,
    pub level: Option<Level>,
}

/// Reads rule `rule` of `project` with `f` at `now`: the project's
/// unresolved issues last seen inside the window, or up to [`AHEAD_MS`]
/// after it, newest first and [`MAX_CANDIDATES`] at most, and the issues the rule's open firings
/// name. The hourly sum of each spares the exact count of every issue it
/// shows under the threshold; `exact` counts those too, for
/// `davy rule test`.
pub fn read(
    c: &Connection,
    (rule, project): (i64, i64),
    f: Frequency,
    now: Timestamp,
    exact: bool,
) -> rusqlite::Result<Read> {
    let since = now - f.window_ms;
    let mut ids: Vec<i64> = c
        .prepare_cached(CANDIDATES)?
        .query_map(
            params![project, since, levels(f.level), ASKED, now + AHEAD_MS],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let capped = ids.len() > MAX_CANDIDATES;
    ids.truncate(MAX_CANDIDATES);
    let open: Vec<i64> = c
        .prepare_cached(OPEN_ISSUES)?
        .query_map([rule], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in open {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let mut read = Read {
        capped,
        ..Read::default()
    };
    let threshold = i64::from(f.threshold);
    for id in ids {
        let sum = hourly(c, id, since, now)?;
        let value = if sum >= threshold || exact {
            count(c, id, since, now, threshold)?
        } else {
            sum
        };
        if value >= threshold {
            read.over.push((id, value));
        } else {
            read.under.push((id, value));
        }
    }
    Ok(read)
}

/// The events of issue `id` in the hours `since` to `now` touch: at least
/// the events of the window.
fn hourly(c: &Connection, id: i64, since: Timestamp, now: Timestamp) -> rusqlite::Result<i64> {
    c.prepare_cached(HOURLY)?.query_row(
        params![
            id,
            since.div_euclid(HOUR_MS) * HOUR_MS,
            now.div_euclid(HOUR_MS) * HOUR_MS
        ],
        |r| r.get(0),
    )
}

/// The events of issue `id` from `since` to `now`, counted up to `limit`.
fn count(
    c: &Connection,
    id: i64,
    since: Timestamp,
    now: Timestamp,
    limit: i64,
) -> rusqlite::Result<i64> {
    c.prepare_cached(EXACT)?
        .query_row(params![id, since, now, limit], |r| r.get(0))
}

/// `,fatal,error,` for `error`: the issue levels at `min` or above, as
/// [`CANDIDATES`] matches them, or None for every level.
pub(super) fn levels(min: Option<Level>) -> Option<String> {
    let min = min?;
    let mut out = String::from(",");
    for l in [
        Level::Fatal,
        Level::Error,
        Level::Warning,
        Level::Info,
        Level::Debug,
    ] {
        out.push_str(l.as_str());
        out.push(',');
        if l == min {
            break;
        }
    }
    Some(out)
}

/// The issue's title, culprit and level, and whether it is unresolved,
/// for a notice. None for an issue retention deleted.
pub fn issue(c: &Connection, id: i64) -> rusqlite::Result<Option<(crate::alert::Issue, bool)>> {
    c.prepare_cached("SELECT title, culprit, level, status='unresolved' FROM issues WHERE id=?1")?
        .query_row([id], |r| {
            Ok((
                crate::alert::Issue {
                    id,
                    title: r.get(0)?,
                    culprit: r.get(1)?,
                    level: r.get(2)?,
                    release: None,
                },
                r.get(3)?,
            ))
        })
        .optional()
}

/// The unresolved issues of project `?1` last seen from `?2` to `?5`
/// whose level is in `?3`, newest first, `?4` at most, through
/// `issues_project_sorts`.
pub(crate) const CANDIDATES: &str = "SELECT id FROM issues INDEXED BY issues_project_sorts
     WHERE project_id=?1 AND status='unresolved' AND last_seen>=?2 AND last_seen<=?5
       AND (?3 IS NULL OR instr(?3, ','||level||',')>0)
     ORDER BY last_seen DESC LIMIT ?4";

/// The issues the open firings of rule `?1` name.
pub(crate) const OPEN_ISSUES: &str =
    "SELECT issue_id FROM rule_firings INDEXED BY rule_firings_open
     WHERE rule_id=?1 AND coalesce(issue_id, 0)<>0 AND closed_at IS NULL";

/// The hourly counts of issue `?1` from hour `?2` to hour `?3`.
pub(crate) const HOURLY: &str =
    "SELECT coalesce(sum(count), 0) FROM issue_hourly WHERE issue_id=?1 AND hour>=?2 AND hour<=?3";

/// The events of issue `?1` from `?2` to `?3`, up to `?4`, read from
/// `events_issue_timestamp` alone.
pub(crate) const EXACT: &str = "SELECT count(*) FROM (SELECT 1 FROM events
     WHERE issue_id=?1 AND timestamp>=?2 AND timestamp<=?3 LIMIT ?4)";

#[cfg(test)]
#[path = "frequency_tests.rs"]
mod tests;
