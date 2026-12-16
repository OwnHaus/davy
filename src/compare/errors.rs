//! The errors of a comparison, from `event_hourly`: each cohort's events,
//! errors and issues, the issues with the most events and whether another
//! cohort saw them, and the releases compared when the call names none.

use super::{
    Cohorts, Dimension, Refused,
    sqlite::Targets,
    view::{TOP_ISSUES, TopIssue},
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _, params};
use std::collections::HashMap;

/// What a cohort's error rows hold over the days read.
#[derive(Debug, Default)]
pub(super) struct ErrorTally {
    pub(super) events: u64,
    pub(super) errors: u64,
    /// Events per issue.
    pub(super) by_issue: HashMap<i64, u64>,
    /// The first and last hour with a row, unix milliseconds.
    pub(super) hours: Option<(i64, i64)>,
}

impl ErrorTally {
    /// Adds the tallies of one day to the totals, cohort by cohort.
    pub(super) fn merge(totals: &mut [Self], day: Vec<Self>) {
        for (t, d) in totals.iter_mut().zip(day) {
            t.events += d.events;
            t.errors += d.errors;
            for (issue, n) in d.by_issue {
                *t.by_issue.entry(issue).or_default() += n;
            }
            t.hours = widen(t.hours, d.hours);
        }
    }

    /// The issues with at least one event.
    pub(super) fn issues(&self) -> u64 {
        self.by_issue.len() as u64
    }
}

/// `hours` widened to hold `other` too.
pub(super) fn widen(hours: Option<(i64, i64)>, other: Option<(i64, i64)>) -> Option<(i64, i64)> {
    match (hours, other) {
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
        (a, b) => a.or(b),
    }
}

/// The error rows of the projects of `targets` from `from` to `to`, unix
/// milliseconds, the end not included, per cohort. One statement per
/// project, by the primary key, so it reads only that project's rows of
/// the day.
pub(super) fn day(
    c: &Connection,
    targets: &Targets,
    projects: &[i64],
    (from, to): (i64, i64),
) -> rusqlite::Result<Vec<ErrorTally>> {
    let mut out: Vec<ErrorTally> = (0..targets.cohorts.len())
        .map(|_| ErrorTally::default())
        .collect();
    let mut q = c.prepare_cached(
        "SELECT hour, release, environment, issue_id, events, errors FROM event_hourly
         WHERE project_id=?1 AND hour>=?2 AND hour<?3",
    )?;
    for &project in projects {
        let mut rows = q.query(params![project, from, to])?;
        while let Some(r) = rows.next()? {
            let Some(i) = targets.cohort(project, r.get_ref(1)?.as_str()?, r.get_ref(2)?.as_str()?)
            else {
                continue;
            };
            let hour: i64 = r.get(0)?;
            let events = count(r.get(4)?);
            let t = &mut out[i];
            t.events += events;
            t.errors += count(r.get(5)?);
            *t.by_issue.entry(r.get(3)?).or_default() += events;
            t.hours = widen(t.hours, Some((hour, hour)));
        }
    }
    Ok(out)
}

/// A count SQLite holds as an integer that is never negative.
pub(super) fn count(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// Up to [`TOP_ISSUES`] issues of cohort `i`, the most events first and
/// then the lower id. Each is `only_here` when no other cohort has an
/// event of it, if `compared`; the caller clears it where that cannot be
/// known. Titles are read by id.
pub(super) fn top_issues(
    c: &Connection,
    tallies: &[ErrorTally],
    i: usize,
    compared: bool,
) -> Result<Vec<TopIssue>> {
    let mut ranked: Vec<(i64, u64)> = tallies[i]
        .by_issue
        .iter()
        .map(|(&id, &n)| (id, n))
        .collect();
    ranked.sort_unstable_by_key(|&(id, n)| (std::cmp::Reverse(n), id));
    let mut title = c.prepare_cached("SELECT title FROM issues WHERE id=?1")?;
    let mut out = Vec::with_capacity(TOP_ISSUES);
    for (id, events) in ranked {
        if out.len() == TOP_ISSUES {
            break;
        }
        // The rows of an issue go with its last event, so an issue is
        // only missing when it was deleted after the rows were read; the
        // next one takes its place.
        let Some(title) = title.query_row([id], |r| r.get(0)).optional()? else {
            continue;
        };
        let only_here = compared.then(|| {
            tallies
                .iter()
                .enumerate()
                .all(|(j, t)| j == i || !t.by_issue.contains_key(&id))
        });
        out.push(TopIssue {
            id,
            title,
            events,
            only_here,
        });
    }
    Ok(out)
}

/// The two newest releases of `project` first seen before `until`, unix
/// nanoseconds, the newer first, as [`first_seen`] orders them. `slug`
/// names the project in the refusal, a [`Refused`], when it has fewer
/// than two.
pub fn newest_releases(c: &Connection, project: i64, slug: &str, until: i64) -> Result<Cohorts> {
    let releases: Vec<String> = first_seen(c, project, until, 2)?
        .into_iter()
        .map(|(v, _)| v)
        .collect();
    let refused = |why: String| Err(Refused(why).into());
    match releases.as_slice() {
        [] => refused(format!(
            "{slug} has no release first seen before until, so give values"
        )),
        [one] => refused(format!(
            "{slug} has one release first seen before until, {one:?}, so give values to compare it with"
        )),
        _ => Cohorts::parse(&Dimension::Release, releases).map_err(anyhow::Error::msg),
    }
}

/// The releases of [`first_seen`], each with its first hour of sessions
/// and its first event, newest first.
pub(super) const FIRST_SEEN: &str = "SELECT version, min(at) AS seen FROM (
   SELECT version, first_seen AS at FROM releases
    WHERE project_id=?1 AND first_seen<?2 AND version<>''
   UNION ALL
   SELECT release, min(hour) FROM release_sessions
    WHERE project_id=?1 AND hour<?2 AND release<>'' GROUP BY release)
 GROUP BY version ORDER BY seen DESC, version DESC LIMIT ?3";

/// Up to `limit` releases of `project` first seen before `until`, unix
/// nanoseconds, each with when, unix milliseconds, the newest first. A
/// release is first seen at its `first_seen` in `releases`, when error
/// events of it were first received, or at the start of the first hour of
/// its sessions in `release_sessions`, whichever is earlier, so a release
/// with sessions and no error counts too. So it is first seen at or up to
/// an hour before its first event or session. On the same millisecond the
/// greater version comes first. The empty version, that of events without
/// a release, is none.
///
/// Both tables are read by their primary keys from `project_id`, so the
/// statement reads only the project's rows: its releases, and its
/// sessions' rows, at most 100 release and environment pairs an hour over
/// the 90 days they are kept, which the `GROUP BY` sorts.
pub fn first_seen(
    c: &Connection,
    project: i64,
    until: i64,
    limit: usize,
) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut q = c.prepare_cached(FIRST_SEEN)?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = q.query_map(params![project, until.div_euclid(1_000_000), limit], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    rows.collect()
}

#[cfg(test)]
#[path = "errors_tests.rs"]
mod tests;
