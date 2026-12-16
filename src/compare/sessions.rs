//! The sessions and users of a comparison, from `release_sessions` and
//! `release_users`, summed as `release_health` sums them.

use super::{
    Window,
    errors::{count, widen},
    sqlite::{Column, Targets},
    view::Users,
};
use crate::time;
use rusqlite::{Connection, ToSql, params};

/// What a cohort's session rows hold over the days read.
#[derive(Clone, Debug, Default)]
pub(super) struct SessionTally {
    pub(super) started: u64,
    pub(super) errored: u64,
    pub(super) crashed: u64,
    pub(super) abnormal: u64,
    /// The first and last hour with a row, unix milliseconds.
    pub(super) hours: Option<(i64, i64)>,
}

impl SessionTally {
    /// Adds the tallies of one day to the totals, cohort by cohort.
    pub(super) fn merge(totals: &mut [Self], day: &[Self]) {
        for (t, d) in totals.iter_mut().zip(day) {
            t.started += d.started;
            t.errored += d.errored;
            t.crashed += d.crashed;
            t.abnormal += d.abnormal;
            t.hours = widen(t.hours, d.hours);
        }
    }
}

/// The session rows of the projects of `targets` from `from` to `to`,
/// unix milliseconds, the end not included, per cohort. One statement per
/// project, by the primary key.
pub(super) fn day(
    c: &Connection,
    targets: &Targets,
    projects: &[i64],
    (from, to): (i64, i64),
) -> rusqlite::Result<Vec<SessionTally>> {
    let mut out = vec![SessionTally::default(); targets.cohorts.len()];
    let mut q = c.prepare_cached(
        "SELECT hour, release, environment, started, errored, crashed, abnormal
         FROM release_sessions WHERE project_id=?1 AND hour>=?2 AND hour<?3",
    )?;
    for &project in projects {
        let mut rows = q.query(params![project, from, to])?;
        while let Some(r) = rows.next()? {
            let Some(i) = targets.cohort(project, r.get_ref(1)?.as_str()?, r.get_ref(2)?.as_str()?)
            else {
                continue;
            };
            let hour: i64 = r.get(0)?;
            let t = &mut out[i];
            t.started += count(r.get(3)?);
            t.errored += count(r.get(4)?);
            t.crashed += count(r.get(5)?);
            t.abnormal += count(r.get(6)?);
            t.hours = widen(t.hours, Some((hour, hour)));
        }
    }
    Ok(out)
}

/// Each cohort's users over the days the window touches, none for a
/// cohort without one. A user counts once however many days and releases
/// they came back on. One distinct count per cohort, which the list of
/// days lets SQLite read by the primary key, a day at a time.
pub(super) fn users(
    c: &Connection,
    targets: &Targets,
    window: &Window,
) -> rusqlite::Result<Vec<Option<Users>>> {
    let (first, last) = window.users_days();
    let (first, last) = (
        time::midnight(first) / 1_000_000,
        time::midnight(last) / 1_000_000,
    );
    let mut q = c.prepare_cached(match targets.column {
        Column::Release => USERS_OF_RELEASE,
        Column::Environment => USERS_OF_ENVIRONMENT,
        Column::Project => USERS_OF_PROJECT,
    })?;
    targets
        .cohorts
        .iter()
        .map(|(project, value)| {
            let all: [&dyn ToSql; 4] = [&first, &last, project, value];
            // A whole project matches no value, so it binds one fewer.
            let bound = if targets.column == Column::Project {
                &all[..3]
            } else {
                &all[..]
            };
            let (users, errored, crashed): (i64, i64, i64) =
                q.query_row(bound, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(Users::of(count(users), count(errored), count(crashed)))
        })
        .collect()
}

/// The users of a release: `?1` and `?2` the first and last day in unix
/// milliseconds, `?3` the project and `?4` the release. Bit 2 of `flags`
/// is errored and bit 4 crashed.
const USERS_OF_RELEASE: &str = "WITH RECURSIVE d(day) AS (SELECT ?1 UNION ALL SELECT day+86400000 FROM d WHERE day<?2)
SELECT count(DISTINCT user), count(DISTINCT CASE WHEN flags&6 THEN user END), count(DISTINCT CASE WHEN flags&4 THEN user END)
FROM release_users WHERE day IN d AND project_id=?3 AND release=?4";
/// [`USERS_OF_RELEASE`] of an environment.
const USERS_OF_ENVIRONMENT: &str = "WITH RECURSIVE d(day) AS (SELECT ?1 UNION ALL SELECT day+86400000 FROM d WHERE day<?2)
SELECT count(DISTINCT user), count(DISTINCT CASE WHEN flags&6 THEN user END), count(DISTINCT CASE WHEN flags&4 THEN user END)
FROM release_users WHERE day IN d AND project_id=?3 AND environment=?4";
/// [`USERS_OF_RELEASE`] of a whole project, without `?4`.
const USERS_OF_PROJECT: &str = "WITH RECURSIVE d(day) AS (SELECT ?1 UNION ALL SELECT day+86400000 FROM d WHERE day<?2)
SELECT count(DISTINCT user), count(DISTINCT CASE WHEN flags&6 THEN user END), count(DISTINCT CASE WHEN flags&4 THEN user END)
FROM release_users WHERE day IN d AND project_id=?3";
