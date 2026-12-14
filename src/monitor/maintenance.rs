//! Maintenance windows, which hold the down alerts of the monitors they
//! cover ("Maintenance windows" in `docs/design.md`). A window is one span,
//! or runs that start at each minute a crontab matches and last a length.
//!
//! Everything here is pure. Times go in and out as Unix milliseconds, the
//! unit the store keeps.

use super::schedule::{Crontab, Zone};
use crate::event::Timestamp;
use crate::status::Text;
use std::{fmt, time::Duration};

/// The windows a data directory holds, not counting a window of listed
/// monitors with none left.
pub const MAX_WINDOWS: i64 = 100;
/// The monitors one window lists.
pub const MAX_MONITORS: usize = 100;
pub const MAX_NOTE: usize = 200;
/// The longest one-off window.
pub const MAX_ONCE: Duration = Duration::from_hours(7 * 24);
/// How far ahead of now a one-off window may start: two years, as one
/// further ahead is a typo of its year more often than a plan.
pub const MAX_AHEAD: Duration = Duration::from_hours(730 * 24);
/// The longest hold. Runs of a recurring window merge, so without it a row
/// that `fits` would refuse, an hourly run 24 hours long, holds for days.
pub const MAX_HOLD: Duration = MAX_ONCE;
/// The shortest and the longest run of a recurring window.
pub const LENGTH: (Duration, Duration) = (Duration::from_mins(1), Duration::from_hours(24));
/// `fits` reads the runs of this many days ahead, and at most `FIT_RUNS`.
const FIT_DAYS: i64 = 400;
const FIT_RUNS: usize = 10_000;
/// How many later runs one run takes in as they overlap it. A window that
/// `fits` overlaps only on a DST night, so a few would do, and the bound
/// keeps a stored window from costing more than a day of minutes.
const MERGED_RUNS: usize = 1440;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub id: i64,
    pub scope: Scope,
    pub when: When,
    pub note: Option<Note>,
    /// The status maintenance notice that announced it. Only `--announce`
    /// sets it, which is step 14 of the plan, so this build never does.
    pub notice: Option<i64>,
}

/// A window's note: [`Text`] on one line, as it ends up in a ledger
/// summary and a list of windows that are read a line at a time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note(Text<MAX_NOTE>);

impl Note {
    pub fn parse(s: &str) -> Result<Self, String> {
        // U+2028 and U+2029 are not control characters, yet they break
        // the line in a terminal or an editor all the same.
        if s.chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(
                "a note is one line, without a line break, a tab or another control character"
                    .to_owned(),
            );
        }
        Text::parse(s).map(Self)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// What a window covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// These monitors, by id.
    Monitors(Vec<i64>),
    /// Every monitor of the project, those added later included.
    Project(i64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum When {
    /// One span, `from` to `until`.
    Once { from: Timestamp, until: Timestamp },
    /// A run at each minute `cron` matches in `zone`, for `length`. No run
    /// that starts at or before `cut_at` counts, which is how `end` ends the
    /// run in progress.
    Every {
        cron: Crontab,
        zone: Zone,
        length: Duration,
        cut_at: Option<Timestamp>,
    },
}

/// Two runs of a recurring window that start no further apart than its length,
/// so it would always be active or nearly so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overlap {
    pub first: Timestamp,
    pub second: Timestamp,
}

impl fmt::Display for Overlap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the runs at {} and {}",
            crate::time::rfc3339_ms(self.first),
            crate::time::rfc3339_ms(self.second)
        )
    }
}

/// A span as `2026-12-13T02:00:00Z to 2026-12-13T04:00:00Z`.
#[must_use]
pub fn span_text((from, until): (Timestamp, Timestamp)) -> String {
    format!(
        "{} to {}",
        crate::time::rfc3339_ms(from),
        crate::time::rfc3339_ms(until)
    )
}

/// The span of a one-off window, or the schedule of a recurring one as
/// `cron 0 3 * * SUN Europe/Prague for 1h`, which quotes the crontab, as
/// one such as `*/20 9-17 * * 1-5` reads no shorter in words.
impl fmt::Display for When {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Once { from, until } => f.write_str(&span_text((*from, *until))),
            Self::Every {
                cron, zone, length, ..
            } => write!(
                f,
                "cron {} {} for {}",
                cron.as_str(),
                zone.name(),
                super::schedule::span(*length)
            ),
        }
    }
}

impl Window {
    /// The run active at `at`, from the first that started by `at` and ends
    /// after it, with each later run that starts before the end so far
    /// counted as one run to the later end. `None` when no run is active.
    #[must_use]
    pub fn run_at(&self, at: Timestamp) -> Option<(Timestamp, Timestamp)> {
        self.when.run_at(at)
    }

    /// The run active at `now`, or else the next one.
    #[must_use]
    pub fn next(&self, now: Timestamp) -> Option<(Timestamp, Timestamp)> {
        self.when.next(now)
    }
}

impl When {
    /// [`Window::run_at`].
    #[must_use]
    pub fn run_at(&self, at: Timestamp) -> Option<(Timestamp, Timestamp)> {
        match self {
            Self::Once { from, until } => (*from <= at && at < *until).then_some((*from, *until)),
            Self::Every {
                cron,
                zone,
                length,
                cut_at,
            } => {
                let len = millis(*length);
                // A run that started by `at - len` ended by `at`, so the
                // first run after that is the one, if it started by `at`.
                let mut starts = Starts::new(cron, zone, *cut_at, at.saturating_sub(len));
                let first = starts.next().filter(|s| *s <= at)?;
                Some((first, starts.merged(first.saturating_add(len), len)))
            }
        }
    }

    /// [`Window::next`].
    #[must_use]
    pub fn next(&self, now: Timestamp) -> Option<(Timestamp, Timestamp)> {
        if let Some(run) = self.run_at(now) {
            return Some(run);
        }
        match self {
            Self::Once { from, until } => (now < *from).then_some((*from, *until)),
            Self::Every {
                cron,
                zone,
                length,
                cut_at,
            } => {
                let len = millis(*length);
                let mut starts = Starts::new(cron, zone, *cut_at, now);
                let first = starts.next()?;
                Some((first, starts.merged(first.saturating_add(len), len)))
            }
        }
    }
}

/// An alert held: until when, and by which window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    pub by: i64,
    pub until: Timestamp,
}

/// What `windows`, those that cover a monitor, hold of an incident that
/// opens at `at`: the run active then that ends last, by the window with
/// the lowest id on a tie, and for at most `MAX_HOLD`. `None` when no run
/// is active.
#[must_use]
pub fn hold(windows: &[Window], at: Timestamp) -> Option<Hold> {
    let last = at.saturating_add(millis(MAX_HOLD));
    windows
        .iter()
        .filter_map(|w| {
            w.run_at(at).map(|(_, until)| Hold {
                by: w.id,
                until: until.min(last),
            })
        })
        .min_by_key(|h| (std::cmp::Reverse(h.until), h.by))
}

/// Refuses `length` for runs of `cron` in `zone` when two runs of the next
/// 400 days after `now`, at most 10,000 of them, start no further apart
/// than `length`, and names the first two. The gaps are read on the wall clock, as
/// the crontab names wall-clock minutes, so the night a DST change brings
/// two runs closer does not refuse a window, and its runs overlap that
/// night only.
pub fn fits(cron: &Crontab, zone: &Zone, length: Duration, now: Timestamp) -> Result<(), Overlap> {
    let len = millis(length);
    let utc = Zone::utc();
    // The wall clock of `zone` read as UTC, so the gaps of `cron` in UTC
    // are its gaps on the wall clock.
    let Some(wall) = jiff_at(now).and_then(|now| utc.instant(zone.civil(now))) else {
        return Ok(());
    };
    let end = wall.as_millisecond().saturating_add(FIT_DAYS * 86_400_000);
    let mut starts = Starts::new(cron, &utc, None, wall.as_millisecond());
    let Some(mut last) = starts.next() else {
        return Ok(());
    };
    for start in starts.take(FIT_RUNS - 1) {
        if start > end {
            break;
        }
        if start.saturating_sub(last) <= len {
            let real = |wall: Timestamp| {
                jiff_at(wall)
                    .and_then(|w| zone.instant(utc.civil(w)))
                    .map_or(wall, jiff::Timestamp::as_millisecond)
            };
            return Err(Overlap {
                first: real(last),
                second: real(start),
            });
        }
        last = start;
    }
    Ok(())
}

/// The starts of the runs of a crontab after a time, in order. A run that
/// starts at or before `cut` is skipped.
struct Starts<'a> {
    cron: &'a Crontab,
    zone: &'a Zone,
    after: Timestamp,
}

impl<'a> Starts<'a> {
    fn new(cron: &'a Crontab, zone: &'a Zone, cut: Option<Timestamp>, after: Timestamp) -> Self {
        Self {
            cron,
            zone,
            after: cut.map_or(after, |cut| after.max(cut)),
        }
    }

    /// The end of a run that ends at `end` with each later run that starts
    /// before the end so far, as overlapping runs count as one.
    fn merged(&mut self, mut end: Timestamp, len: Timestamp) -> Timestamp {
        for start in self.by_ref().take(MERGED_RUNS) {
            if start >= end {
                break;
            }
            end = start.saturating_add(len);
        }
        end
    }
}

impl Iterator for Starts<'_> {
    type Item = Timestamp;

    fn next(&mut self) -> Option<Timestamp> {
        let start = self.cron.next(self.zone, jiff_at(self.after)?)?;
        self.after = start.as_millisecond();
        Some(self.after)
    }
}

fn jiff_at(ms: Timestamp) -> Option<jiff::Timestamp> {
    jiff::Timestamp::from_millisecond(ms).ok()
}

/// How many ids a line names before it counts the rest.
const NAMED: usize = 5;

/// `ids` as `4, 7`, or past five as `1, 2, 3, 4, 5 and 2 more`, for a line
/// that stays one line however many monitors or incidents there are.
#[must_use]
pub fn named(ids: &[i64]) -> String {
    let named: Vec<String> = ids.iter().take(NAMED).map(i64::to_string).collect();
    match ids.len().saturating_sub(NAMED) {
        0 => named.join(", "),
        more => format!("{} and {more} more", named.join(", ")),
    }
}

/// `d` in milliseconds, saturated to what a [`Timestamp`] holds.
pub(super) fn millis(d: Duration) -> Timestamp {
    Timestamp::try_from(d.as_millis()).unwrap_or(Timestamp::MAX)
}
