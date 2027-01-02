//! The metric writer's open segments: at most [`MAX_OPEN_DAYS`] days,
//! one hot segment each, the one written least recently closed first.
//! See "Writer and memory" under "Metrics" in docs/design.md.

use super::{
    HashKey, hours,
    store::{self, Segment},
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
};

/// Days open at once: the window of 48 hours and a minute touches four
/// UTC days from 23:59 to 24:00, so a batch within the window never closes
/// a day to open another.
pub const MAX_OPEN_DAYS: usize = 4;

struct Open {
    segment: Segment,
    /// When it was last written, by [`Days::clock`].
    used: u64,
}

/// The open segments, by day.
pub struct Days {
    root: PathBuf,
    key: HashKey,
    open: HashMap<Date, Open>,
    clock: u64,
    /// What the writer lost, as refused requests by minute and project,
    /// project 0 a server mark, until [`Days::take_lost`]: what segments
    /// dropped before their commit lost, see [`Segment::pending`], and
    /// what the writer dropped or could not mark, see [`Days::lose`].
    lost: Vec<((i64, i64), u64)>,
    /// The days the writer opened to write and has not ended: each is
    /// ended once it leaves the window, tried again at each tick until it
    /// is, open or not.
    touched: BTreeSet<Date>,
    /// Segments opened and closed, for the tests.
    #[cfg(test)]
    pub opens: usize,
    #[cfg(test)]
    pub closes: usize,
    /// The segments alive, open or not, for the tests.
    #[cfg(test)]
    pub live: Live,
    /// A day whose segment fails to open, for the tests.
    #[cfg(test)]
    pub unopenable: Option<Date>,
}

impl Days {
    pub fn new(root: PathBuf, key: HashKey) -> Self {
        Self {
            root,
            key,
            open: HashMap::new(),
            clock: 0,
            lost: Vec::new(),
            touched: BTreeSet::new(),
            #[cfg(test)]
            opens: 0,
            #[cfg(test)]
            closes: 0,
            #[cfg(test)]
            live: Live::default(),
            #[cfg(test)]
            unopenable: None,
        }
    }

    /// The open days.
    pub fn days(&self) -> Vec<Date> {
        let mut days: Vec<Date> = self.open.keys().copied().collect();
        days.sort_unstable();
        days
    }

    pub fn get(&self, day: Date) -> Option<&Segment> {
        self.open.get(&day).map(|o| &o.segment)
    }

    /// The open segment of `day`, for the tests to make it fail.
    #[cfg(test)]
    pub fn get_mut(&mut self, day: Date) -> Option<&mut Segment> {
        self.open.get_mut(&day).map(|o| &mut o.segment)
    }

    /// The days opened to write and not ended yet.
    pub fn touched(&self) -> Vec<Date> {
        self.touched.iter().copied().collect()
    }

    pub fn is_open(&self, day: Date) -> bool {
        self.open.contains_key(&day)
    }

    /// Whether `day` needs a day closed before it opens.
    pub fn full_without(&self, day: Date) -> bool {
        !self.open.contains_key(&day) && self.open.len() >= MAX_OPEN_DAYS
    }

    /// The day written least recently.
    pub fn least_used(&self) -> Option<Date> {
        self.open
            .iter()
            .min_by_key(|(_, o)| o.used)
            .map(|(d, _)| *d)
    }

    /// The bytes of every open segment's maps.
    pub fn map_bytes(&self) -> usize {
        self.open.values().map(|o| o.segment.map_bytes).sum()
    }

    /// The hot segment of `day`: the open one, else the last one on disk
    /// that has not ended, else a new one. One that failed is dropped and
    /// opened again from what it committed. The caller makes room first.
    pub fn segment(&mut self, day: Date) -> Result<&mut Segment> {
        if self.open.get(&day).is_some_and(|o| o.segment.failed) {
            self.drop_day(day);
        }
        if !self.open.contains_key(&day) {
            let (number, _) = self.hot(day)?;
            self.open_number(day, number)?;
        }
        self.touched.insert(day);
        self.clock += 1;
        let open = self.open.get_mut(&day).context("the day was just opened")?;
        open.used = self.clock;
        Ok(&mut open.segment)
    }

    /// Drops `day`'s segment uncommitted: what it staged is lost.
    fn drop_day(&mut self, day: Date) {
        if let Some(open) = self.open.remove(&day) {
            self.drop_segment(open.segment);
        }
    }

    /// Drops `segment` uncommitted, keeping what it staged in the lost.
    fn drop_segment(&mut self, segment: Segment) {
        // The rest drops with its writer, giving the index's lock back.
        self.lose(segment.pending);
    }

    /// Keeps `counts` in the lost, for the next [`Days::take_lost`].
    pub fn lose(&mut self, counts: impl IntoIterator<Item = ((i64, i64), u64)>) {
        self.lost.extend(counts);
    }

    /// What the segments dropped before their commit lost, as refused
    /// requests by minute and project, since the last call.
    pub fn take_lost(&mut self) -> Vec<((i64, i64), u64)> {
        std::mem::take(&mut self.lost)
    }

    /// Commits every segment with writes. One that fails, or failed
    /// before, is dropped, as its writer lost its workers, and opens again
    /// from what it committed when it is next written. The days that
    /// failed, and the first failure once every segment was tried.
    pub fn commit(&mut self) -> (Vec<Date>, Result<()>) {
        let mut failed = Vec::new();
        let mut first = None;
        for (day, open) in &mut self.open {
            if let Err(e) = open.segment.commit() {
                failed.push(*day);
                first.get_or_insert(e.context(format!("committing the metrics of {day}")));
            }
        }
        for day in &failed {
            self.drop_day(*day);
        }
        (failed, first_of(first))
    }

    /// Builds every hour closed at `now`, unix seconds, in every open
    /// segment. One segment that fails stops no other: the days that
    /// failed, and the first failure once every segment was tried.
    pub fn build_closed(&mut self, now: i64) -> (Vec<Date>, Result<()>) {
        let (mut failed, mut first) = (Vec::new(), None);
        for (day, open) in &mut self.open {
            // One that failed before is opened again at its next write.
            if open.segment.failed {
                continue;
            }
            if let Err(e) = hours::build_closed(&mut open.segment, Some(now)) {
                failed.push(*day);
                first.get_or_insert(e.context(format!("building the hours of {day}")));
            }
        }
        (failed, first_of(first))
    }

    /// The number of `day`'s hot segment, its last one not ended or a new
    /// one, and whether it is on disk. A new one comes after every
    /// segment of the day, hot or cold, as late points of a cold day make
    /// the next segment.
    fn hot(&self, day: Date) -> Result<(u32, bool)> {
        let found = store::segments(&self.root, day)?;
        if let Some((n, _)) = found.iter().rev().find(|(_, ended)| !ended) {
            return Ok((*n, true));
        }
        let cold = super::cold::read::segments(&self.root, day)?;
        let last = found.last().map(|(n, _)| *n).max(cold.last().copied());
        Ok((last.map_or(1, |n| n + 1), false))
    }

    /// Opens segment `number` of `day` and keeps it open.
    fn open_number(&mut self, day: Date, number: u32) -> Result<()> {
        let segment = self.load(day, number)?;
        self.open.insert(day, Open { segment, used: 0 });
        Ok(())
    }

    /// Opens segment `number` of `day`.
    fn load(&mut self, day: Date, number: u32) -> Result<Segment> {
        #[cfg(test)]
        anyhow::ensure!(
            self.unopenable != Some(day),
            "a day that fails, for the tests"
        );
        #[cfg_attr(not(test), expect(unused_mut, reason = "only the tests count it"))]
        let mut segment = Segment::open(&self.root, day, number, &self.key)?;
        #[cfg(test)]
        {
            self.opens += 1;
            segment.alive = Some(self.live.alive());
        }
        Ok(segment)
    }

    /// Commits and closes `day`, whose minutes the caller wrote. One that
    /// failed is dropped: its failure was returned when it happened.
    pub fn close(&mut self, day: Date) -> Result<()> {
        let Some(mut open) = self.open.remove(&day) else {
            return Ok(());
        };
        #[cfg(test)]
        {
            self.closes += 1;
        }
        let failed = open.segment.failed;
        if let Err(e) = open.segment.commit() {
            self.drop_segment(open.segment);
            return if failed { Ok(()) } else { Err(e) };
        }
        open.segment.close()
    }

    /// Ends `day`'s hot segment, whose minutes the caller wrote: every
    /// hour with minute rows is built, closed or not, as no row goes into
    /// it again, and the next row of the day opens a new segment. One not
    /// open, as a day closed to make room, is opened from disk first, in
    /// the room of the day written least recently, closed as the writer
    /// makes room, so no more than [`MAX_OPEN_DAYS`] are ever open.
    /// A segment that failed is opened again from what it committed and
    /// ended. The file that says so is synced with its directory, so a
    /// segment whose hours were built is never found hot without it.
    pub fn end(&mut self, day: Date) -> Result<()> {
        self.end_hot(day)?;
        self.touched.remove(&day);
        Ok(())
    }

    fn end_hot(&mut self, day: Date) -> Result<()> {
        if !self.open.contains_key(&day) {
            let (number, on_disk) = self.hot(day)?;
            if !on_disk {
                return Ok(());
            }
            if let Some(old) = self.least_used().filter(|_| self.full_without(day)) {
                self.close(old)
                    .with_context(|| format!("closing the metrics of {old}"))?;
            }
            self.open_number(day, number)?;
        }
        let mut segment = self.open.remove(&day).context("the day is open")?.segment;
        if segment.failed {
            // Its writer holds the index's lock until it is dropped.
            let number = segment.number;
            self.drop_segment(segment);
            segment = self.load(day, number)?;
        }
        if let Err(e) = segment.commit() {
            self.drop_segment(segment);
            return Err(e);
        }
        hours::build_closed(&mut segment, None)?;
        let number = segment.number;
        segment.close()?;
        let ended = store::ended_file(&self.root, day, number);
        let synced = std::fs::File::create(&ended).and_then(|f| f.sync_all());
        synced.with_context(|| format!("writing {}", ended.display()))?;
        let dir = ended.parent().context("a segment file without its day")?;
        crate::logs::store::cold::layout::sync_dir(dir)
    }
}

/// Keeps the first failure of `r` in `first`.
pub fn note(first: &mut Option<anyhow::Error>, r: Result<()>) {
    if let Err(e) = r {
        first.get_or_insert(e);
    }
}

/// The first failure kept, else `Ok`.
pub fn first_of(first: Option<anyhow::Error>) -> Result<()> {
    first.map_or(Ok(()), Err)
}

/// The segments a [`Days`] has alive, and the most it had at once, for
/// the tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct Live(std::sync::Arc<(AtomicUsize, AtomicUsize)>);

/// One segment alive, counted in its [`Live`] until it is dropped.
#[cfg(test)]
pub struct Alive(Live);

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[cfg(test)]
impl Live {
    fn alive(&self) -> Alive {
        let now = self.0.0.fetch_add(1, SeqCst) + 1;
        self.0.1.fetch_max(now, SeqCst);
        Alive(self.clone())
    }

    /// The most segments alive at once.
    pub fn most(&self) -> usize {
        self.0.1.load(SeqCst)
    }
}

#[cfg(test)]
impl Drop for Alive {
    fn drop(&mut self) {
        self.0.0.0.fetch_sub(1, SeqCst);
    }
}

/// The days with a directory under the metric directory `root`, in order.
/// Only a directory counts, as for logs: a symlink or a file named like a
/// day is a stray, which the doctor names and nothing reads or deletes.
pub fn on_disk(root: &Path) -> Result<Vec<Date>> {
    use crate::logs::store::day_dirs::{Entry, entry};
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", root.display())),
    };
    let mut days = Vec::new();
    for e in entries {
        if let Entry::Day(day) = entry(&e?) {
            days.push(day);
        }
    }
    days.sort_unstable();
    Ok(days)
}
