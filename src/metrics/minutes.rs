//! The metric writer's state: accumulators per series, bounds and open
//! minute, written as minute rows when a minute closes, with the hour rows
//! of a closed hour and the minute marks. Every clock is a parameter, unix
//! nanoseconds. See "Writer and memory" under "Metrics" in docs/design.md.

use super::{
    HashKey, Point, Value,
    cumulative::{AHEAD, Batch},
    days::{self, Days, first_of, note},
    held::Held,
    hours::{self, Dropped, Folded},
    row::{self, Row},
    store::{self, Doc, Segment, hour_of},
};
use crate::time::{DAY_NS, day_of, midnight};
use anyhow::Result;
use jiff::civil::Date;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

#[path = "minutes_marks.rs"]
mod marks;
pub use marks::Refusals;
#[path = "minutes_unwritten.rs"]
mod unwritten;

/// The bytes the accumulators hold at most.
pub const ACCUMULATORS: usize = 32 << 20;
/// The bytes the open segments' maps hold at most.
pub const MAPS: usize = 16 << 20;
const MINUTE: i64 = 60;
/// How long after its end a minute closes.
pub const CLOSE_AFTER: i64 = 60;
/// How old a point may be, unix seconds: the window of "Writer and
/// memory".
pub const BEHIND: i64 = 48 * 3_600;
/// The days before the window whose hot segments a start ends at most,
/// newest first.
pub const OLD_DAYS: usize = 31;
const NS: i64 = 1_000_000_000;
/// What an accumulator costs besides its row: its key and its slot.
const SLOT: usize = 2 * size_of::<((u64, u64), Row)>() - size_of::<Row>();

/// The writer's bounds on memory.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub accumulators: usize,
    pub maps: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            accumulators: ACCUMULATORS,
            maps: MAPS,
        }
    }
}

/// One open minute, its rows by the writer's series and bounds ids of
/// [`Held`].
struct Minute {
    /// When it is written, unix seconds.
    due: i64,
    rows: HashMap<(u64, u64), Row>,
}

/// The writer's state.
pub struct State {
    days: Days,
    key: HashKey,
    held: Held,
    minutes: BTreeMap<i64, Minute>,
    bytes: usize,
    limits: Limits,
    /// When the server began serving, unix seconds, and when the writer
    /// took no points: stopped at the disk floor, or not run at all.
    started: i64,
    gaps: Vec<(i64, Option<i64>)>,
    /// When the writer last ran: a batch, a tick or a reading of the disk.
    seen: i64,
    /// The last minute whose server mark was decided.
    marked_through: i64,
    /// The first minute of each day before `marked_through` whose server
    /// mark waits for its day to stop failing, while it is in the window.
    unmarked: BTreeMap<Date, i64>,
    /// The minutes in the window whose refusals were not all held: none
    /// gets the server's mark. See [`State::withhold`].
    withheld: BTreeSet<i64>,
    /// The days that failed since the last tick: a batch writes none of
    /// their minutes, so each is tried again once a tick, not once a batch.
    failing: BTreeSet<Date>,
    /// The most bytes the accumulators held, for the tests.
    #[cfg(test)]
    peak: usize,
    /// The rows dropped as no segment could take them, for the tests.
    #[cfg(test)]
    dropped: u64,
}

impl State {
    /// The state of the metric directory `root` at `now`: the hot
    /// segments of the days before the window ended, of at most the
    /// [`OLD_DAYS`] newest days that have one, the last hot segment of
    /// each day of the window opened, and every closed hour of it with
    /// minute rows and no marker built and committed, before any point is
    /// taken. A day before the window that fails to end is reported and
    /// left for the next start; one inside the window stops the start.
    /// The last server mark of each day of the window, in its hot segment
    /// or its newest ended one, is marked through, so a clock that stepped
    /// back across a restart marks no minute the run before marked.
    pub fn start(root: &Path, key: HashKey, limits: Limits, now: i64) -> Result<Self> {
        let secs = now.div_euclid(NS);
        let mut state = Self {
            days: Days::new(root.to_path_buf(), key.clone()),
            key,
            held: Held::default(),
            minutes: BTreeMap::new(),
            bytes: 0,
            limits,
            started: secs,
            gaps: Vec::new(),
            seen: secs,
            marked_through: secs.div_euclid(MINUTE) * MINUTE - MINUTE,
            unmarked: BTreeMap::new(),
            withheld: BTreeSet::new(),
            failing: BTreeSet::new(),
            #[cfg(test)]
            peak: 0,
            #[cfg(test)]
            dropped: 0,
        };
        let window = window_days(secs);
        state.end_old(root, window[0])?;
        let mut last = None;
        for day in window {
            if hot(root, day)? {
                last = last.max(state.days.segment(day)?.last_mark);
            }
            last = last.max(store::last_ended_mark(root, day)?);
        }
        state.days.build_closed(secs).1?;
        state.days.commit().1?;
        state.marked_through = state.marked_through.max(last.unwrap_or(i64::MIN));
        Ok(state)
    }

    /// Ends the hot segments of the newest [`OLD_DAYS`] days before
    /// `first`, the window's first day: their hours all closed, so ending
    /// builds them, and no point of theirs is taken again. One that fails
    /// is reported and skipped.
    fn end_old(&mut self, root: &Path, first: Date) -> Result<()> {
        let mut old = Vec::new();
        for day in days::on_disk(root)?.into_iter().rev() {
            if day >= first || old.len() >= OLD_DAYS {
                continue;
            }
            match hot(root, day) {
                Ok(true) => old.push(day),
                Ok(false) => {}
                Err(e) => skipped(day, &e),
            }
        }
        for day in old {
            if let Err(e) = self.days.end(day) {
                skipped(day, &e);
            }
        }
        Ok(())
    }

    /// The open segment of `day`, for reads.
    pub fn segment(&self, day: Date) -> Option<&Segment> {
        self.days.get(day)
    }

    /// The bytes the accumulators hold.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Adds the points of `batch` to their minutes at `now`. A point for a
    /// minute already written opens it again, to be written at the next
    /// tick. Past the accumulators' bound, checked before the first point
    /// and after each, the oldest minutes are written, and committed once
    /// the batch is in.
    pub fn add(&mut self, batch: &Batch, now: i64) -> Result<()> {
        self.add_on(batch, &|| now)
    }

    /// [`State::add`] on `clock`, read as it starts and as it ends, so a
    /// long write at the bound is not a gap of the writer's. At the bound
    /// a minute of a day that failed since the last tick is dropped, see
    /// [`State::drop_minute`], before the oldest minute is written, so a
    /// day that keeps failing never starves the others and is tried again
    /// once a tick.
    pub fn add_on(&mut self, batch: &Batch, clock: &dyn Fn() -> i64) -> Result<()> {
        let now = clock();
        let secs = now.div_euclid(NS);
        self.seen(now);
        let mut noisy = batch.noisy.iter().peekable();
        let (mut failed, mut first) = (std::mem::take(&mut self.failing), None);
        let mut wrote = false;
        self.make_way(secs, &mut failed, &mut first, &mut wrote);
        for (i, point) in batch.points.iter().enumerate() {
            let loud = noisy.next_if_eq(&&i).is_some();
            self.add_point(point, loud, secs);
            self.make_way(secs, &mut failed, &mut first, &mut wrote);
        }
        if wrote {
            let (lost, committed) = self.days.commit();
            note(&mut first, committed);
            failed.extend(lost);
        }
        self.failing = failed;
        self.busy_until(clock().div_euclid(NS));
        first_of(first)
    }

    /// Until the accumulators are within their bound at `now`, unix
    /// seconds: drops the oldest open minute of a day in `failed`, else
    /// writes the oldest open minute, its day joining `failed` if it fails.
    fn make_way(
        &mut self,
        now: i64,
        failed: &mut BTreeSet<Date>,
        first: &mut Option<anyhow::Error>,
        wrote: &mut bool,
    ) {
        while self.bytes > self.limits.accumulators {
            let failing = (failed.iter()).find_map(|day| self.minutes_of(*day).first().copied());
            if let Some(at) = failing {
                self.drop_minute(at);
            } else if let Some(&oldest) = self.minutes.keys().next() {
                self.write_each(&[oldest], now, failed, first);
                *wrote = true;
            } else {
                break;
            }
        }
    }

    fn add_point(&mut self, point: &Point, noisy: bool, now: i64) {
        let mut ids = None;
        for (minute, share) in row::shares(point) {
            if minute + MINUTE + BEHIND <= now {
                continue;
            }
            let key = match ids {
                Some(key) => key,
                None => *ids.insert(self.hold(point, noisy)),
            };
            self.accumulate(minute, key, &share, now);
        }
    }

    /// The writer's ids of `point`'s series and bounds, the bytes of new
    /// ones counted.
    fn hold(&mut self, point: &Point, noisy: bool) -> (u64, u64) {
        let (series, a) = self.held.series(point, &self.key, noisy);
        let (bounds, b) = match &point.value {
            Value::Buckets(buckets) => self.held.bounds(buckets.bounds()),
            _ => (0, 0),
        };
        self.bytes += a + b;
        (series, bounds)
    }

    fn accumulate(&mut self, minute: i64, key: (u64, u64), share: &Row, now: i64) {
        let open = self.minutes.entry(minute).or_insert_with(|| Minute {
            due: (minute + MINUTE + CLOSE_AFTER).max(now),
            rows: HashMap::new(),
        });
        if let Some(row) = open.rows.get_mut(&key) {
            let was = row.weight();
            row.merge(share);
            self.bytes = self.bytes + row.weight() - was;
        } else {
            // The clone's weight, not the share's: a clone's vectors hold
            // no spare capacity, and the write subtracts what it holds.
            let row = share.clone();
            self.bytes += SLOT + row.weight();
            open.rows.insert(key, row);
            self.held.hold(key.0);
            if key.1 != 0 {
                self.held.hold(key.1);
            }
        }
        #[cfg(test)]
        {
            self.peak = self.peak.max(self.bytes);
        }
    }

    /// Forgets minute `at`, written: the bytes of its rows and of the
    /// series and bounds no other minute holds are given back.
    fn forget(&mut self, at: i64) {
        let Some(minute) = self.minutes.remove(&at) else {
            return;
        };
        for (&(series, bounds), row) in &minute.rows {
            self.bytes -= SLOT + row.weight() + self.held.release(series);
            if bounds != 0 {
                self.bytes -= self.held.release(bounds);
            }
        }
    }

    /// Makes room to open `day`: the day written least recently is
    /// written, skipped when in `failed`, and closed, closed even when its
    /// write fails, so its minutes stay for the next write. Failures go
    /// into `failed` and `first`: a day whose close fails lost what it took
    /// since its last commit, so no step after marks it.
    fn make_room(
        &mut self,
        day: Date,
        now: i64,
        failed: &mut BTreeSet<Date>,
        first: &mut Option<anyhow::Error>,
    ) {
        if !self.days.full_without(day) {
            return;
        }
        let Some(old) = self.days.least_used() else {
            return;
        };
        self.write_each(&self.minutes_of(old), now, failed, first);
        if let Err(e) = self.days.close(old) {
            failed.insert(old);
            first.get_or_insert(e.context(format!("closing the metrics of {old}")));
        }
    }

    fn minutes_of(&self, day: Date) -> Vec<i64> {
        let from = midnight(day).div_euclid(NS);
        self.minutes
            .range(from..from + DAY_NS / NS)
            .map(|(m, _)| *m)
            .collect()
    }

    /// Ends every open segment as the maps reached their bound: every
    /// hour with minute rows is built, and the next row of each day,
    /// the open minutes' included, goes into a new segment. A day in
    /// `failed` is only closed, to give its maps back; a day that fails to
    /// end or close joins it, its failure kept in `first`. No day stays
    /// open.
    fn roll(&mut self, failed: &mut BTreeSet<Date>, first: &mut Option<anyhow::Error>) {
        for day in self.days.days() {
            let gone = if failed.contains(&day) {
                self.days.close(day)
            } else {
                self.days.end(day)
            };
            if let Err(e) = gone {
                let what = if failed.contains(&day) {
                    "closing"
                } else {
                    "ending"
                };
                failed.insert(day);
                first.get_or_insert(e.context(format!("{what} the metrics of {day}")));
            }
        }
    }

    /// Ends `day`'s hot segment, as the cold turn does, after writing its
    /// minutes at `now`: its next row goes into a new segment with ids
    /// from 1. A day not open, closed to make room, is ended from disk.
    pub fn end(&mut self, day: Date, now: i64) -> Result<()> {
        self.write(&self.minutes_of(day), now.div_euclid(NS))?;
        self.days.end(day)
    }

    /// Writes `minutes` at `now`, unix seconds: their rows, and for an
    /// hour already closed or built the fold of those rows as hour rows,
    /// with the hour's marker when its segment has none. A minute is
    /// forgotten once its hour's rows are written, so one that fails stays
    /// for the next write. A day that fails is skipped and every other
    /// day written; the first failure is returned. The segments roll when
    /// their maps reach their bound, between two minutes.
    fn write(&mut self, minutes: &[i64], now: i64) -> Result<()> {
        let mut first = None;
        self.write_each(minutes, now, &mut BTreeSet::new(), &mut first);
        first_of(first)
    }

    /// [`State::write`], skipping the days in `failed`, adding to it the
    /// days that fail, and keeping the first failure in `first`.
    fn write_each(
        &mut self,
        minutes: &[i64],
        now: i64,
        failed: &mut BTreeSet<Date>,
        first: &mut Option<anyhow::Error>,
    ) {
        let mut groups: BTreeMap<(Date, i64), Vec<i64>> = BTreeMap::new();
        for &m in minutes {
            if self.minutes.contains_key(&m) {
                let group = groups.entry((day_of(m * NS), hour_of(m)));
                group.or_default().push(m);
            }
        }
        for ((day, hour), group) in groups {
            let mut left = &group[..];
            while !left.is_empty() && !failed.contains(&day) {
                if self.days.map_bytes() >= self.limits.maps {
                    // The roll may fail `day` itself.
                    self.roll(failed, first);
                    continue;
                }
                self.make_room(day, now, failed, first);
                match self.write_group(day, hour, left, now) {
                    Ok(went) => left = &left[went..],
                    Err(e) => {
                        failed.insert(day);
                        first.get_or_insert(e.context(format!("writing the metrics of {day}")));
                    }
                }
            }
        }
    }

    /// Writes the minutes `group` of hour `hour` of `day` in order, at
    /// least one, until the maps reach their bound. How many it went
    /// through. Each project with rows in a minute it went through is
    /// staged in the segment, see [`Segment::stage`], as the minute is
    /// forgotten before the rows are committed.
    fn write_group(&mut self, day: Date, hour: i64, group: &[i64], now: i64) -> Result<usize> {
        let others = self.days.map_bytes() - self.days.get(day).map_or(0, |s| s.map_bytes);
        let segment = self.days.segment(day)?;
        // A built hour takes its late rows' fold, whatever the clock says:
        // a segment built early as it ended, or a clock that stepped back.
        let closed = hours::closed(hour, now) || segment.marked.contains(&hour);
        if closed {
            hours::ready(segment, hour)?;
        }
        let mut folded = Folded::new();
        let mut dropped = Dropped::default();
        let mut went = 0;
        for at in group {
            went += 1;
            let Some(minute) = self.minutes.get(at) else {
                continue;
            };
            let mut rows: Vec<_> = minute.rows.iter().collect();
            rows.sort_unstable_by_key(|(k, _)| **k);
            for (&(series, bounds), row) in rows {
                let ids = self.held.ids(segment, series, bounds);
                let added = ids.and_then(|(series, bounds)| {
                    segment.add_row(Doc::Minute, *at, series, bounds, row)?;
                    Ok((series, bounds))
                });
                match added {
                    Ok(key) if closed => hours::fold(&mut folded, key, row),
                    Ok(_) => {}
                    Err(e) => dropped.note(segment, Err(e))?,
                }
            }
            if others + segment.map_bytes >= self.limits.maps {
                break;
            }
        }
        dropped.add(hours::write(segment, hour, &folded)?);
        #[cfg(test)]
        {
            self.dropped += dropped.rows;
        }
        dropped.report();
        for at in &group[..went] {
            if let Some(minute) = self.minutes.get(at) {
                for project in projects(&self.held, minute) {
                    segment.stage((*at, project), 1);
                }
            }
        }
        for at in &group[..went] {
            self.forget(*at);
        }
        Ok(went)
    }

    /// What the writer does every few seconds at `now`: builds the hours
    /// that closed, writes the minutes that closed with their marks and
    /// the refusals of their minutes, commits, ends the days past the
    /// window, one that failed to at the next tick, and drops the minutes
    /// past it that are still unwritten. A day that fails stops no other:
    /// each step runs for every healthy day, and the first failure is
    /// returned after. A day that failed in a step is skipped by the steps
    /// after until the next tick: no mark goes into it, so no minute is
    /// marked without its rows, and it is not ended.
    pub fn tick(&mut self, refusals: &Refusals, now: i64) -> Result<()> {
        self.tick_on(refusals, &|| now)
    }

    /// [`State::tick`] on `clock`, read as it starts and as it ends, so a
    /// long tick is not a gap of the writer's.
    pub fn tick_on(&mut self, refusals: &Refusals, clock: &dyn Fn() -> i64) -> Result<()> {
        let now = clock();
        let secs = now.div_euclid(NS);
        self.seen(now);
        self.withhold(refusals, secs);
        let (built, first) = self.days.build_closed(secs);
        let (mut failed, mut first) = (built.into_iter().collect(), first.err());
        let due: Vec<i64> = self
            .minutes
            .iter()
            .filter(|(_, m)| m.due <= secs)
            .map(|(at, _)| *at)
            .collect();
        self.write_each(&due, secs, &mut failed, &mut first);
        self.marks(secs, &mut failed, &mut first);
        let before = secs - MINUTE - CLOSE_AFTER + 1;
        self.commit_with(refusals, (before, secs), &mut failed, &mut first);
        // Ended, not only closed, so no start ends it again. Its minutes
        // were all due, so written above unless the day failed.
        for day in self.days.touched() {
            if midnight(day).div_euclid(NS) + DAY_NS / NS + BEHIND > secs {
                continue;
            }
            if !failed.contains(&day)
                && let Err(e) = self.days.end(day)
            {
                failed.insert(day);
                first.get_or_insert(e);
            }
        }
        self.expire(secs);
        self.failing = failed;
        self.busy_until(clock().div_euclid(NS));
        first_of(first)
    }

    /// Writes the refusals of the minutes before `before`, unix seconds,
    /// as marks at `now`, and commits every day. The refusals include
    /// what the writer lost, see [`Days::take_lost`], while its minute is
    /// in the window: a refused request for each project with a row in a
    /// minute dropped unwritten or in rows a segment dropped before its
    /// commit, so no such minute reads as the project's zeros, the
    /// refusal marks that segment lost, and its server marks, written
    /// again unless withheld: the rows of their minute it lost come back
    /// as refusals beside them. A count of a day in `failed`, or whose
    /// mark failed, is lost again, for the next tick. The days that fail
    /// go into `failed`, the first failure into `first`.
    fn commit_with(
        &mut self,
        refusals: &Refusals,
        (before, now): (i64, i64),
        failed: &mut BTreeSet<Date>,
        first: &mut Option<anyhow::Error>,
    ) {
        let mut lost = self.days.take_lost();
        lost.retain(|((m, _), _)| m + MINUTE + BEHIND > now);
        refusals.put_back(lost);
        self.withhold(refusals, now);
        for ((minute, project), n) in refusals.drain(before) {
            let day = day_of(minute * NS);
            let refused = (project != 0).then_some(n);
            if refused.is_none() && self.withheld.contains(&minute) {
                continue;
            }
            if failed.contains(&day) {
                self.days.lose([((minute, project), n)]);
            } else if let Err(e) = self.mark((project, minute), refused, now, failed, first) {
                failed.insert(day);
                first.get_or_insert(e);
                self.days.lose([((minute, project), n)]);
            }
        }
        let (lost, committed) = self.days.commit();
        note(first, committed);
        failed.extend(lost);
    }

    /// Writes a minute mark, see [`Segment::add_mark`], at `now`, into a
    /// day the caller found not in `failed`. What failed in making room
    /// for its day, which stops no mark, goes into `failed` and `first`.
    fn mark(
        &mut self,
        (project, minute): (i64, i64),
        refused: Option<u64>,
        now: i64,
        failed: &mut BTreeSet<Date>,
        first: &mut Option<anyhow::Error>,
    ) -> Result<()> {
        let day = day_of(minute * NS);
        self.make_room(day, now, failed, first);
        self.days.segment(day)?.add_mark(project, minute, refused)
    }

    /// A clean stop at `now`: every open minute written, every refusal
    /// counted, committed and closed, each day however another fared.
    /// Minutes whose close the writer did not see get no server mark.
    /// What a day that failed here lost is left unread in [`Days`], as a
    /// crash leaves it: its minutes lose their rows and marks, as "A
    /// crash" under "Metrics" in docs/design.md trades.
    pub fn stop(mut self, refusals: &Refusals, now: i64) -> Result<()> {
        let secs = now.div_euclid(NS);
        let (mut failed, mut first) = (BTreeSet::new(), None);
        let all: Vec<i64> = self.minutes.keys().copied().collect();
        self.write_each(&all, secs, &mut failed, &mut first);
        self.commit_with(refusals, (i64::MAX, secs), &mut failed, &mut first);
        for day in self.days.days() {
            note(&mut first, self.days.close(day));
        }
        first_of(first)
    }
}

/// The projects with rows in `minute`.
fn projects(held: &Held, minute: &Minute) -> BTreeSet<i64> {
    (minute.rows.keys())
        .filter_map(|(series, _)| held.project(*series))
        .collect()
}

/// Whether `day` under `root` has a hot segment.
fn hot(root: &Path, day: Date) -> Result<bool> {
    let segments = store::segments(root, day)?;
    Ok(segments.iter().any(|(_, ended)| !ended))
}

/// Reports a day before the window whose hot segment a start could not
/// end: it stays for the next start.
fn skipped(day: Date, e: &anyhow::Error) {
    crate::self_report::warn(
        "metric writer",
        format_args!("the metrics of {day} not ended, left for the next start: {e:#}"),
    );
}

/// The days the window touches at `now`, unix seconds: from [`BEHIND`]
/// back to [`AHEAD`] on, so a clock that stepped back across midnight
/// opens the day it marked last.
fn window_days(now: i64) -> Vec<Date> {
    let mut days = vec![day_of((now - BEHIND) * NS)];
    let mut at = midnight(days[0]) + DAY_NS;
    while at <= now * NS + AHEAD {
        days.push(day_of(at));
        at += DAY_NS;
    }
    days
}

#[cfg(test)]
#[path = "minutes_tests.rs"]
mod tests;
