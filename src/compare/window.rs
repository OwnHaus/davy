//! The window of a comparison: whole UTC hours, so errors and sessions,
//! which are stored per hour, cover the same time as spans.

use crate::time::{self, HOUR_NS};
use jiff::civil::Date;

/// The longest window, the 90 days `release_sessions` and `release_users`
/// keep.
pub const MAX_DAYS: u64 = 90;
/// The most hours a window covers: [`MAX_DAYS`] and the hour they start
/// in, so `since: "90d"` is taken at any minute, and so is the window it
/// answers when given back.
pub const MAX_HOURS: u64 = MAX_DAYS * 24 + 1;
/// `since` when the call names none, as `release_health` defaults.
pub const DEFAULT_SINCE: &str = "7d";

/// Whole UTC hours, from the start of `since`'s hour to the end of the
/// hour `until` falls in, or `until` itself when it starts an hour, at
/// least 1 hour. Times are unix nanoseconds, the start included and the
/// end not. A window given back as `since` and `until` is the same window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    since: i64,
    until: i64,
}

impl Window {
    /// `since` and `until` as every tool takes them, a duration back from
    /// `now` or an RFC 3339 time, by default [`DEFAULT_SINCE`] and now.
    /// The limit is of the whole hours, after `since` is floored and
    /// `until` raised.
    pub fn parse(since: Option<&str>, until: Option<&str>, now: i64) -> Result<Self, String> {
        let since_text = since.unwrap_or(DEFAULT_SINCE);
        let until_text = until.unwrap_or("0s");
        let since = time::instant(since_text, now)?;
        let until = time::instant(until_text, now)?;
        if until < since {
            return Err(format!(
                "until {} is before since {}, and a comparison covers 1 hour to {MAX_DAYS} days",
                time::rfc3339(until),
                time::rfc3339(since)
            ));
        }
        // Hours since the epoch: the first, and the one after the last.
        let first = since.div_euclid(HOUR_NS);
        let raised = until.div_euclid(HOUR_NS) + i64::from(until.rem_euclid(HOUR_NS) != 0);
        let end = raised.max(first + 1);
        let out_of_range = |s: &str| format!("{s:?} is out of range");
        let window = Self {
            since: first
                .checked_mul(HOUR_NS)
                .ok_or_else(|| out_of_range(since_text))?,
            until: end
                .checked_mul(HOUR_NS)
                .ok_or_else(|| out_of_range(until_text))?,
        };
        let hours = window.hours();
        if hours > MAX_HOURS {
            return Err(format!(
                "the window is {hours} hours, and a comparison covers at most {MAX_HOURS}: {MAX_DAYS} days and the hour they start in"
            ));
        }
        Ok(window)
    }

    /// The start of the first hour.
    pub fn since(&self) -> i64 {
        self.since
    }

    /// The end of the last hour, not in the window.
    pub fn until(&self) -> i64 {
        self.until
    }

    /// The hours of the window, 1 to [`MAX_HOURS`].
    pub fn hours(&self) -> u64 {
        // In hours, as nanoseconds from 1677 to 2262 overflow an i64.
        (self.until / HOUR_NS - self.since / HOUR_NS).unsigned_abs()
    }

    /// The window from `at`, unix nanoseconds, raised to the start of the
    /// next hour unless it starts one, when that is later than `since`, so
    /// a source that keeps nothing older reads whole hours it keeps. None
    /// when that is `until` or later, as the source keeps none of the
    /// window.
    pub fn starting(&self, at: i64) -> Option<Self> {
        let next = i64::from(at.rem_euclid(HOUR_NS) != 0);
        let raised = at
            .div_euclid(HOUR_NS)
            .saturating_add(next)
            .saturating_mul(HOUR_NS);
        let since = self.since.max(raised);
        (since < self.until).then_some(Self {
            since,
            until: self.until,
        })
    }

    /// The UTC days the window touches, first and last, over which users
    /// are counted, as they are stored per day.
    pub fn users_days(&self) -> (Date, Date) {
        (time::day_of(self.since), time::day_of(self.until - 1))
    }
}

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
