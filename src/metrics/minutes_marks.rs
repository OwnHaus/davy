//! The minute marks: the server's, for every minute it took points from
//! its first second to its last, and a project's, with the requests it
//! had refused in the minute. See "Writer and memory" under "Metrics" in
//! docs/design.md.

use super::{BEHIND, CLOSE_AFTER, MINUTE, NS, State};
use crate::time::day_of;
use jiff::civil::Date;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
};

/// How long after the last time it ran the writer is taken to have not
/// run between, unix seconds: it runs every second while it takes points,
/// so only a stopped process, a machine asleep or a clock that stepped
/// forward leaves this much.
pub const GAP: i64 = 90;
/// The minutes and projects the refusals hold at most: past it a new one
/// is not counted, and its minute gets no server mark, so a writer that
/// died never grows them without bound and the minute reads as a gap.
pub const REFUSED_KEYS: usize = 1 << 16;

/// Refused metric requests by minute, unix seconds, and project: the HTTP
/// layer counts them beside the queue, so a full queue still reports
/// them, and the writer writes them as marks when the minute closes.
/// Project 0, which no request has, holds a server mark a segment lost,
/// written again as the server's.
#[derive(Clone, Default)]
pub struct Refusals(Arc<Mutex<Refused>>);

#[derive(Default)]
struct Refused {
    by: BTreeMap<(i64, i64), u64>,
    /// The first minute not drained yet: a count for an earlier one, as a
    /// clock that stepped back gives, goes into it, so no minute is
    /// marked twice.
    floor: i64,
    /// The minutes with a count not held past [`REFUSED_KEYS`], until the
    /// writer takes them, at most as many.
    over: BTreeSet<i64>,
}

impl Refused {
    fn add(&mut self, key: (i64, i64), n: u64) {
        if self.by.len() < REFUSED_KEYS || self.by.contains_key(&key) {
            *self.by.entry(key).or_default() += n;
        } else if self.over.insert(key.0) && self.over.len() > REFUSED_KEYS {
            self.over.pop_first();
        }
    }
}

impl Refusals {
    /// Counts one refused request of `project` at `now`, unix nanoseconds.
    pub fn count(&self, project: i64, now: i64) {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let minute = (now.div_euclid(NS * MINUTE) * MINUTE).max(map.floor);
        map.add((minute, project), 1);
    }

    /// Takes the counts of the minutes that started before `before`, unix
    /// seconds.
    pub fn drain(&self, before: i64) -> Vec<((i64, i64), u64)> {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let later = map.by.split_off(&(before, i64::MIN));
        let next = before.saturating_add(MINUTE - 1).div_euclid(MINUTE) * MINUTE;
        map.floor = map.floor.max(next);
        std::mem::replace(&mut map.by, later).into_iter().collect()
    }

    /// Puts back `counts` a tick drained and could not write, under the
    /// minutes they were counted in, for the next tick.
    pub fn put_back(&self, counts: Vec<((i64, i64), u64)>) {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for (key, n) in counts {
            map.add(key, n);
        }
    }

    /// Takes the minutes with a count not held past [`REFUSED_KEYS`].
    fn take_over(&self) -> BTreeSet<i64> {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut map.over)
    }

    /// The minutes and projects counted, for the tests.
    #[cfg(test)]
    pub fn keys(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by
            .len()
    }
}

impl State {
    /// The server is not serving yet: no minute gets its mark until
    /// [`State::serving`].
    pub fn not_serving(&mut self) {
        self.started = i64::MAX;
    }

    /// The server began serving at `now`: every whole minute after gets
    /// its mark. Rounded up to the second, so a bind at 12:05:00.7 leaves
    /// 12:05 unmarked.
    pub fn serving(&mut self, now: i64) {
        self.started = up(now);
    }

    /// Says whether the writer takes points at `now`: it stops at the
    /// disk floor, so no minute it stopped in gets the server's mark. A
    /// stop begins at the second it came in and ends at the second after,
    /// so one that ends at 12:05:00.7 leaves 12:05 unmarked.
    pub fn taking(&mut self, taking: bool, now: i64) {
        self.seen(now);
        let (secs, up) = (now.div_euclid(NS), up(now));
        match (taking, self.gaps.last_mut()) {
            (false, Some((_, None))) | (true, None) => {}
            (false, _) => self.gaps.push((secs, None)),
            (true, Some((from, end))) => {
                end.get_or_insert(up.max(*from));
            }
        }
    }

    /// Notes that the writer ran at `now`, unix nanoseconds. More than
    /// [`GAP`] after the time before is a gap, as no point was taken
    /// between, from the second of the run before to the second after
    /// this one. A clock that steps back is taken as it is: no minute is
    /// marked twice, as the marks only go forward.
    pub(super) fn seen(&mut self, now: i64) {
        let secs = now.div_euclid(NS);
        let stopped = matches!(self.gaps.last(), Some((_, None)));
        if secs - self.seen > GAP && !stopped {
            self.gaps.push((self.seen, Some(up(now))));
        }
        self.seen = secs;
    }

    /// Notes that a batch or a tick that began at the last
    /// [`State::seen`] ran until `now`, unix seconds: the writer was busy,
    /// not stopped, so however long it took is no gap.
    pub(super) fn busy_until(&mut self, now: i64) {
        self.seen = now;
    }

    /// Writes the server's mark of every minute that closed by `now`,
    /// unix seconds, that the writer took points for from its first
    /// second to its last. A minute of a day in `failed`, whose rows may
    /// not be written yet, or whose mark fails, which joins it, is skipped
    /// and kept in `unmarked`: the minutes of the other days go on, and its
    /// day is marked from there at the next tick that finds it whole, while
    /// the minute is in the window. Failures go into `first`.
    pub(super) fn marks(
        &mut self,
        now: i64,
        failed: &mut BTreeSet<Date>,
        first: &mut Option<anyhow::Error>,
    ) {
        self.catch_up(now, failed, first);
        let mut minute = (self.marked_through + MINUTE).max(now - BEHIND);
        minute = minute.div_euclid(MINUTE) * MINUTE;
        while minute + MINUTE + CLOSE_AFTER <= now {
            let day = day_of(minute * NS);
            if !failed.contains(&day)
                && self.took_whole(minute)
                && let Err(e) = self.mark((0, minute), None, now, failed, first)
            {
                failed.insert(day);
                first.get_or_insert(e);
            }
            if failed.contains(&day) {
                self.unmarked.entry(day).or_insert(minute);
            }
            self.marked_through = minute;
            minute += MINUTE;
        }
        let kept = (self.unmarked.values().map(|m| m - MINUTE)).fold(self.marked_through, i64::min);
        self.gaps
            .retain(|(_, end)| end.is_none_or(|end| end > kept));
    }

    /// Marks the minutes kept in `unmarked` of the days not in `failed`, up
    /// to `marked_through`, as [`State::marks`] would have, and forgets
    /// those past the window at `now`, unix seconds.
    fn catch_up(
        &mut self,
        now: i64,
        failed: &mut BTreeSet<Date>,
        first: &mut Option<anyhow::Error>,
    ) {
        let window = (now - BEHIND).div_euclid(MINUTE) * MINUTE;
        for (day, from) in std::mem::take(&mut self.unmarked) {
            let mut minute = from.max(window);
            while !failed.contains(&day)
                && minute <= self.marked_through
                && day_of(minute * NS) == day
            {
                if self.took_whole(minute)
                    && let Err(e) = self.mark((0, minute), None, now, failed, first)
                {
                    failed.insert(day);
                    first.get_or_insert(e);
                    break;
                }
                minute += MINUTE;
            }
            if minute <= self.marked_through && day_of(minute * NS) == day {
                self.unmarked.insert(day, minute);
            }
        }
    }

    /// Keeps the minutes whose refusals were not all held, see
    /// [`REFUSED_KEYS`], while they are in the window at `now`, unix
    /// seconds: none gets the server's mark, so each reads as a gap.
    pub(super) fn withhold(&mut self, refusals: &Refusals, now: i64) {
        self.withheld.append(&mut refusals.take_over());
        let window = (now - BEHIND).div_euclid(MINUTE) * MINUTE;
        self.withheld = self.withheld.split_off(&window);
    }

    fn took_whole(&self, minute: i64) -> bool {
        self.started <= minute
            && !self.withheld.contains(&minute)
            && self
                .gaps
                .iter()
                .all(|(from, to)| *from >= minute + MINUTE || to.is_some_and(|to| to <= minute))
    }
}

/// `now`, unix nanoseconds, rounded up to the second.
fn up(now: i64) -> i64 {
    now.saturating_add(NS - 1).div_euclid(NS)
}
