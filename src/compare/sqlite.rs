//! The SQLite half of a comparison: errors from `event_hourly`, sessions
//! from `release_sessions` and users from `release_users`, under one
//! budget. See "Cost bounds" under "Comparing cohorts" in docs/design.md.
//!
//! Errors and sessions are read a UTC day per statement, newest first,
//! and the budget is looked at between days, so a cut leaves whole days
//! unread, the same days of both, and says where they end. Users take
//! one distinct count, which cannot be split by day, so a cut leaves them
//! out. SQLite's progress handler interrupts any statement still running
//! at the deadline. Every statement runs in one read transaction, so the
//! numbers and titles are of one moment.

use super::{
    Dimension, Window, errors,
    errors::ErrorTally,
    sessions,
    sessions::SessionTally,
    view::{Errors, PerSource, Seen, Sessions, Users},
};
use crate::time::{self, DAY_NS, HOUR_NS};
use anyhow::{Result, bail};
use rusqlite::{Connection, ErrorCode};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The budget of the SQLite reads of a comparison.
pub const BUDGET: Duration = Duration::from_secs(1);
/// SQLite virtual machine steps between two looks of the progress handler
/// at the deadline.
const STEPS: i32 = 1_000;

/// The column of the SQLite rows a cohort's value is matched against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
    Release,
    Environment,
    /// Every row of the cohort's project.
    Project,
}

impl Column {
    /// None for a dimension that reads spans only.
    pub fn of(dimension: &Dimension) -> Option<Self> {
        match dimension {
            Dimension::Release => Some(Self::Release),
            Dimension::Environment => Some(Self::Environment),
            Dimension::Project => Some(Self::Project),
            Dimension::Service | Dimension::Attribute(_) => None,
        }
    }
}

/// The cohorts as the SQLite rows are matched: each a project and a value
/// of `column`, in the order of the answer. For [`Column::Project`] the
/// value is the project's slug and each cohort has its own project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Targets {
    pub column: Column,
    pub cohorts: Vec<(i64, String)>,
}

impl Targets {
    /// The projects read, each once, in the order of the cohorts.
    fn projects(&self) -> Vec<i64> {
        let mut out: Vec<i64> = Vec::new();
        for &(p, _) in &self.cohorts {
            if !out.contains(&p) {
                out.push(p);
            }
        }
        out
    }

    /// The cohort a row of `project` with `release` and `environment`
    /// counts in. Values are distinct, so at most one.
    pub(super) fn cohort(&self, project: i64, release: &str, environment: &str) -> Option<usize> {
        self.cohorts.iter().position(|(p, v)| {
            *p == project
                && match self.column {
                    Column::Release => v == release,
                    Column::Environment => v == environment,
                    Column::Project => true,
                }
        })
    }
}

/// What one cohort counted in SQLite.
#[derive(Debug, PartialEq)]
pub struct Counted {
    /// The first and last hour with an event or a session, of the days
    /// read.
    pub seen: Option<Seen>,
    pub errors: Errors,
    pub sessions: Sessions,
    /// None without a user, or when the users read was cut.
    pub users: Option<Users>,
}

/// The SQLite half of a comparison.
#[derive(Debug, PartialEq)]
pub struct Read {
    /// In the order of the targets.
    pub cohorts: Vec<Counted>,
    /// The hours errors and sessions were read over: those of the window,
    /// or from `unscanned_to` to its end where the budget cut them.
    pub hours: u64,
    /// The end of the newest day left unread per source, RFC 3339, where
    /// the budget cut it.
    pub unscanned_to: PerSource,
    /// Whether the budget left the users out of every cohort.
    pub users_cut: bool,
}

impl Read {
    /// What `n` cohorts count where retention keeps none of the window,
    /// so nothing is read: zeros, and no user.
    pub fn nothing(n: usize) -> Self {
        let none = || Counted {
            seen: None,
            errors: Errors::of(0, 0, 0, Vec::new(), 0, Some(0)),
            sessions: Sessions::of(0, 0, 0, 0),
            users: None,
        };
        Self {
            cohorts: (0..n).map(|_| none()).collect(),
            hours: 0,
            unscanned_to: PerSource::default(),
            users_cut: false,
        }
    }
}

/// Whether `budget` from now has passed, for [`read`]. A budget too
/// large to add is a day.
pub fn deadline(budget: Duration) -> impl Fn() -> bool + Send + Sync + 'static {
    let began = Instant::now();
    let at = began
        .checked_add(budget)
        .unwrap_or_else(|| began + Duration::from_hours(24));
    move || Instant::now() >= at
}

/// What the cohorts of `targets` count over `window`, until `passed`
/// says the budget is spent, as [`deadline`] does. It is asked between
/// days and by SQLite's progress handler during a statement. `c` is a
/// connection of `query::open_snapshot`; its progress handler is set for
/// the read and cleared after it.
pub fn read(
    c: &mut Connection,
    targets: &Targets,
    window: &Window,
    passed: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<Read> {
    let passed: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(passed);
    let armed = Arc::new(AtomicBool::new(true));
    let handler = {
        let (passed, armed) = (Arc::clone(&passed), Arc::clone(&armed));
        move || armed.load(Ordering::Relaxed) && passed()
    };
    c.progress_handler(STEPS, Some(handler))?;
    let read = snapshot(c, targets, window, &*passed, &armed);
    c.progress_handler(0, None::<fn() -> bool>)?;
    read
}

/// `f` on `c` until `passed` says the budget is spent, as [`deadline`]
/// does: `Ok(None)` when it was spent before `f` began or SQLite's
/// progress handler stopped a statement of `f` at it. The handler is set
/// for `f` and cleared after it.
pub fn within<T>(
    c: &mut Connection,
    passed: impl Fn() -> bool + Send + 'static,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<Option<T>> {
    if passed() {
        return Ok(None);
    }
    c.progress_handler(STEPS, Some(passed))?;
    let done = stopped(f(c));
    c.progress_handler(0, None::<fn() -> bool>)?;
    Ok(done?)
}

/// [`read`] in one read transaction. `armed` turns the progress handler
/// off for the titles, a lookup by id each, which are read however late.
fn snapshot(
    c: &mut Connection,
    targets: &Targets,
    window: &Window,
    passed: &dyn Fn() -> bool,
    armed: &AtomicBool,
) -> Result<Read> {
    let tx = c.transaction()?;
    let mut days = counts(&tx, targets, window, passed)?;
    armed.store(false, Ordering::Relaxed);
    // A cut leaves other cohorts' events of an issue unread, and two
    // projects never share one.
    let compared = days.unscanned_to.errors.is_none() && targets.column != Column::Project;
    let mut cohorts = Vec::with_capacity(targets.cohorts.len());
    for (i, (e, s)) in days.errors.iter().zip(&days.sessions).enumerate() {
        let started = s.started;
        cohorts.push(Counted {
            seen: seen(e.hours, s.hours),
            errors: Errors::of(
                e.events,
                e.errors,
                e.issues(),
                errors::top_issues(&tx, &days.errors, i, compared)?,
                days.hours,
                Some(started),
            ),
            sessions: Sessions::of(started, s.errored, s.crashed, s.abnormal),
            users: days.users.as_mut().and_then(|u| u[i].take()),
        });
    }
    tx.commit()?;
    Ok(Read {
        cohorts,
        hours: days.hours,
        unscanned_to: days.unscanned_to,
        users_cut: days.users.is_none(),
    })
}

/// What the statements counted per cohort, and where each source was cut.
struct Tallies {
    errors: Vec<ErrorTally>,
    sessions: Vec<SessionTally>,
    /// The hours of the days read.
    hours: u64,
    unscanned_to: PerSource,
    /// Each cohort's users, none without a user; none at all when the
    /// read was interrupted.
    users: Option<Vec<Option<Users>>>,
}

/// Errors and sessions a day at a time, newest first, then the users. A
/// day counts only when both sources read it whole, so both cover the
/// same days and `per_1k_sessions` divides counts of the same hours.
fn counts(
    c: &Connection,
    targets: &Targets,
    window: &Window,
    passed: &dyn Fn() -> bool,
) -> Result<Tallies> {
    let n = targets.cohorts.len();
    let mut t = Tallies {
        errors: (0..n).map(|_| ErrorTally::default()).collect(),
        sessions: vec![SessionTally::default(); n],
        hours: 0,
        unscanned_to: PerSource::default(),
        users: None,
    };
    let projects = targets.projects();
    for (from, to) in days(window) {
        let ms = (from / 1_000_000, to / 1_000_000);
        let read = if passed() {
            None
        } else if let Some(errors) = interrupted(errors::day(c, targets, &projects, ms))? {
            interrupted(sessions::day(c, targets, &projects, ms))?.map(|s| (errors, s))
        } else {
            None
        };
        let Some((errors, sessions)) = read else {
            let cut = Some(time::rfc3339(to));
            t.unscanned_to.errors.clone_from(&cut);
            t.unscanned_to.sessions = cut;
            break;
        };
        ErrorTally::merge(&mut t.errors, errors);
        SessionTally::merge(&mut t.sessions, &sessions);
        t.hours += u64::try_from((to - from) / HOUR_NS).unwrap_or(0);
    }
    t.users = interrupted(sessions::users(c, targets, window))?;
    Ok(t)
}

/// The first and last hour of either source, RFC 3339.
fn seen(errors: Option<(i64, i64)>, sessions: Option<(i64, i64)>) -> Option<Seen> {
    let (first, last) = match (errors, sessions) {
        (Some(e), Some(s)) => (e.0.min(s.0), e.1.max(s.1)),
        (Some(h), None) | (None, Some(h)) => h,
        (None, None) => return None,
    };
    Some(Seen {
        from: time::rfc3339_ms(first),
        to: time::rfc3339_ms(last),
    })
}

/// `Ok(None)` when the progress handler stopped the statement at the
/// deadline.
fn interrupted<T>(r: rusqlite::Result<T>) -> Result<Option<T>> {
    stopped(r).or_else(|e| bail!("reading the counts of a comparison: {e}"))
}

/// `Ok(None)` when the progress handler stopped the statement, the
/// error as it is otherwise.
fn stopped<T>(r: rusqlite::Result<T>) -> rusqlite::Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::OperationInterrupted) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The UTC days of `window`, newest first, each as its start and end in
/// unix nanoseconds, cut to the window.
fn days(window: &Window) -> impl Iterator<Item = (i64, i64)> {
    let since = window.since();
    let mut end = window.until();
    std::iter::from_fn(move || {
        (end > since).then(|| {
            let start = ((end - 1).div_euclid(DAY_NS) * DAY_NS).max(since);
            let day = (start, end);
            end = start;
            day
        })
    })
}

#[cfg(test)]
#[path = "sqlite_tests.rs"]
mod tests;
