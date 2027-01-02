//! What `metric_names` and `metric_stats` share: the range a call reads,
//! the days it touches, newest first, their segments opened read-only
//! beside the writer, the budget that cuts a read, and the refusals. See
//! "Queries" under "Metrics" in docs/design.md.

use anyhow::Result;
use jiff::civil::Date;
use std::{
    cell::Cell,
    fmt,
    path::Path,
    time::{Duration, Instant},
};

#[path = "read_open.rs"]
mod open;
pub(crate) use open::bounds_of;
pub use open::{Matched, Opened, RowQuery, SeriesDoc, segments};

/// A read's budget, as `span_stats` has.
pub const BUDGET: Duration = Duration::from_secs(5);
/// The days of minute detail, today's included.
pub const MINUTE_DAYS: i64 = 30;
pub const MINUTE: i64 = 60;
pub const HOUR: i64 = 3_600;
pub const DAY: i64 = 86_400;
/// The most distinct series one read keeps; a read that would pass it
/// stops as the budget stops it.
pub const MAX_SERIES: usize = 1_000_000;
/// A minute closes this long after it ends; see "Writer and memory".
const CLOSE_AFTER: i64 = super::minutes::CLOSE_AFTER;
/// What a read waits past [`CLOSE_AFTER`] for a closed minute's rows to
/// be committed: the writer's tick of 10 s, and as much again twice.
const CLOSE_MARGIN: i64 = 30;

/// A piece of a refusal: Davy's own words, or a sender's text, which a
/// tool marks as such.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Text(String),
    Sent(String),
}

/// A query the read refuses, in words an agent acts on: the tools answer
/// it as a tool error. Its text shows a sender's text quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub Vec<Part>);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for part in &self.0 {
            match part {
                Part::Text(t) => f.write_str(t)?,
                Part::Sent(s) => write!(f, "{s:?}")?,
            }
        }
        Ok(())
    }
}

impl std::error::Error for Refused {}

/// Refuses with `message`, Davy's own words.
pub fn refuse<T>(message: impl Into<String>) -> Result<T> {
    Err(Refused(vec![Part::Text(message.into())]).into())
}

/// When a read stops: a deadline, looked at before each segment opens,
/// before each index segment and after each block of the documents it
/// matches.
#[derive(Debug)]
pub struct Budget {
    until: Option<Instant>,
    /// Looks that find it ahead before every one finds it passed, for a
    /// test that cuts a read after a set number of them.
    checks: Option<Cell<usize>>,
}

impl Budget {
    /// `budget` from `began`; a budget too large to add is a day.
    pub fn new(began: Instant, budget: Duration) -> Self {
        let day = Duration::from_hours(24);
        Self {
            until: Some(began.checked_add(budget).unwrap_or(began + day)),
            checks: None,
        }
    }

    /// A budget that finds itself ahead `n` times, then passed, and
    /// never looks at a clock.
    #[cfg(test)]
    pub fn checks(n: usize) -> Self {
        Self {
            until: None,
            checks: Some(Cell::new(n)),
        }
    }

    /// A budget that never passes, for the small read of a segment's
    /// hour markers, at most 24 a day.
    fn unbounded() -> Self {
        Self {
            until: None,
            checks: None,
        }
    }

    /// Whether it passed.
    pub fn passed(&self) -> bool {
        if let Some(left) = &self.checks {
            let n = left.get();
            left.set(n.saturating_sub(1));
            return n == 0;
        }
        self.until.is_some_and(|until| Instant::now() >= until)
    }

    /// When a request the read makes of an object store must end: the
    /// budget's end, or [`BUDGET`] from now for a budget without one.
    pub(crate) fn deadline(&self) -> Instant {
        self.until.unwrap_or_else(|| Instant::now() + BUDGET)
    }

    /// Runs `f` with half of what is left, then takes what it used from
    /// this one: the first pass of a read leaves the second its share.
    pub fn share<T>(&self, f: impl FnOnce(&Self) -> T) -> T {
        let given = self.checks.as_ref().map(|c| c.get() / 2);
        let half = Self {
            until: self.until.map(|until| {
                let now = Instant::now();
                now + until.saturating_duration_since(now) / 2
            }),
            checks: given.map(Cell::new),
        };
        let out = f(&half);
        if let (Some(me), Some(given), Some(left)) = (&self.checks, given, &half.checks) {
            me.set(me.get().saturating_sub(given.saturating_sub(left.get())));
        }
        out
    }
}

/// The end of the newest minute whose rows are in at `now`, unix
/// seconds: a minute's rows are written when it closes and committed by
/// the writer's next tick, so nothing later is read.
pub fn closed_end(now: i64) -> i64 {
    now.saturating_sub(CLOSE_AFTER + CLOSE_MARGIN)
        .div_euclid(MINUTE)
        .saturating_mul(MINUTE)
}

/// The first second a read reaches at `now` of a project that keeps its
/// metrics `days` days, today's included, as the retention cuts them.
pub fn reach_start(now: i64, days: i64) -> i64 {
    day_start(day_of(now)) - (days.max(1) - 1) * DAY
}

/// The first second of minute detail at `now`.
pub fn minute_start(now: i64) -> i64 {
    day_start(day_of(now)) - (MINUTE_DAYS - 1) * DAY
}

/// The UTC day of `at`, unix seconds.
pub fn day_of(at: i64) -> Date {
    crate::time::day_of(at.saturating_mul(1_000_000_000))
}

/// The first second of `day`.
pub fn day_start(day: Date) -> i64 {
    crate::time::midnight(day) / 1_000_000_000
}

/// The range a call reads at `now`, `(since, until)`: `until` now when
/// left out, `since` `back` seconds before it, both within the reach of
/// `days` and not after now, so no later sum passes `i64`. Refused when
/// `since` is after `until`.
pub fn range(
    (since, until): (Option<i64>, Option<i64>),
    back: i64,
    now: i64,
    days: i64,
) -> Result<(i64, i64)> {
    if let (Some(s), Some(u)) = (since, until)
        && s > u
    {
        return refuse(format!("since {s} is after until {u}"));
    }
    let reach = reach_start(now, days);
    let until = until.unwrap_or(now).clamp(reach, now.max(reach));
    let since = since
        .unwrap_or(until.saturating_sub(back))
        .clamp(reach, until);
    Ok((since, until))
}

/// The days on disk under `root` with a second in `[from, to)`, newest
/// first; none when `from` is not before `to`.
pub fn days(root: &Path, from: i64, to: i64) -> Result<Vec<Date>> {
    if from >= to {
        return Ok(Vec::new());
    }
    let mut all = super::cold::read::days(root)?;
    all.extend(super::days::on_disk(root)?);
    let mut days: Vec<Date> = all
        .into_iter()
        .filter(|d| day_start(*d) < to && day_start(*d) + DAY > from)
        .collect();
    days.reverse();
    Ok(days)
}

/// The key a read tells series apart by: the keyed hash of its canonical
/// encoding under a fixed key, 128 bits, so a read keeps 16 bytes a
/// series, not its key.
pub fn series_hash(key: &super::SeriesKey) -> u128 {
    key.id(0, &super::HashKey::new([0x5e; 32]))
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
