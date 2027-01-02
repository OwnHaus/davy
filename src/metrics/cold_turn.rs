//! Turns closed metric days cold, on the metric writer thread, with the
//! work on a thread of its own so ingest goes on, in the steps of the log
//! and trace tiers (`src/logs/cold_turn.rs`), with [`MetricLock`] and the
//! metric retention settings.
//!
//! 1. The writer ends the day's hot segment, which builds every hour with
//!    minute rows, marked or not.
//! 2. A converter thread writes each hot segment N into `.N.tmp` of both
//!    cold roots, the minute files first.
//! 3. The writer, under the lock and with the settings read again, checks
//!    that the day's segments are the ones converted and that retention
//!    has nothing to cut from it, then renames each minute `.N.tmp` to
//!    `N` and each hour `.N.tmp` to `N`. The hour directory is the commit:
//!    from here a reader takes segment N from the cold files.
//! 4. The writer renames the hot day into `.trash` and removes it there.
//!
//! No seal is needed: only days before the writer's window turn cold, and
//! no point lands in them again. Retention does not cut a day while it
//! turns cold. Before the first job, under the lock, the writer removes
//! every `.N.tmp`, a minute segment whose hour segment was not renamed,
//! tombstones first when the minutes have a store, and each hot segment
//! whose hour segment is in place: what a crash left. A day this fails
//! for, or whose step 4 failed, is unfinished: it is tried again before
//! any other day turns cold, and never converted again, so a committed
//! segment is never replaced.
//!
//! [`MetricLock`]: crate::retention::MetricLock

use super::{DayCut, Retention, window_first};
use crate::{
    logs::store::{
        RETENTION_EVERY, RETENTION_RETRY,
        cold::{
            Kind, layout,
            remote::Remote,
            settle::{recover_uploads, settle_link, tombstones},
            turn::{Pause, Step, remove_dir, write_segment},
            upload::Link,
        },
        day_dirs,
    },
    metrics::{
        cold::{convert, minutes_root},
        days,
        minutes::State,
        store,
    },
    self_report,
    time::day_of,
};
use anyhow::{Context as _, Result, ensure};
use jiff::civil::Date;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// What the metric writer knows of its cold days.
#[derive(Default)]
pub struct Cold {
    job: Option<Job>,
    /// Days that failed to turn cold, left hot until the server restarts.
    failed: HashSet<Date>,
    /// Days whose hour segments are in place but whose hot segments, or a
    /// minute segment a crash left, are not cleared up yet. No other day
    /// turns cold before they are.
    pub(in crate::metrics) unfinished: HashSet<Date>,
    /// Whether what a crash left is cleared up. No job starts before.
    recovered: bool,
    next_scan: Option<Instant>,
    /// What cold retention last cut from each cold day.
    pub(in crate::metrics) swept: HashMap<Date, DayCut>,
    /// Where to stop, for a test.
    pub(in crate::metrics) crash: Option<Step>,
    /// Where to hold the next conversion, for a test.
    pub(in crate::metrics) pause: Option<Pause>,
    /// The object stores of the hour and the minute files, when there are.
    pub(in crate::metrics) remotes: [Option<Arc<Remote>>; 2],
    /// The uploaders, once the first tick started them.
    pub(in crate::metrics) uploads: Vec<(Kind, Link)>,
}

struct Job {
    day: Date,
    numbers: Vec<u32>,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Result<()>>,
}

/// How a job ended.
enum Ended {
    Cold,
    Hot,
    Locked(anyhow::Error),
    /// The hour segments are in place, the hot day is left.
    Unfinished(anyhow::Error),
}

impl Cold {
    /// Whether `day` is turning cold now.
    pub(in crate::metrics) fn busy(&self, day: Date) -> bool {
        self.job.as_ref().is_some_and(|j| j.day == day)
    }

    /// Whether the hour or the minute files have a store.
    pub(in crate::metrics) fn stores(&self, kind: Kind) -> bool {
        self.remotes[usize::from(kind == Kind::MetricMinutes)].is_some()
    }

    /// Starts an upload pass now rather than at the next minute.
    pub(in crate::metrics) fn nudge(&self) {
        for (_, link) in &self.uploads {
            link.nudge();
        }
    }

    /// Holds the next conversion once its files are written.
    #[cfg(test)]
    pub(in crate::metrics) fn pause_next(
        &mut self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (pause, there, go) = Pause::new();
        self.pause = Some(pause);
        (there, go)
    }
}

/// The two cold roots of the metric directory `root`, with their kinds.
pub(in crate::metrics) fn roots(root: &Path) -> [(PathBuf, Kind); 2] {
    [
        (root.to_path_buf(), Kind::MetricHours),
        (minutes_root(root), Kind::MetricMinutes),
    ]
}

impl Retention {
    /// The object stores of the hour and the minute files of the metric
    /// directory `root`, when its cold roots have them.
    pub fn with_remotes(mut self, root: &Path) -> Result<Self> {
        for (i, (dir, kind)) in roots(root).into_iter().enumerate() {
            self.cold.remotes[i] = crate::logs::store::cold::remote::of(&dir, kind)?;
        }
        Ok(self)
    }

    /// Settles what the uploaders sent, then ends a job that finished and
    /// starts the next. Called on each commit tick of the writer of the
    /// metric directory `root`, whose state is `state`, at `now`.
    pub fn cold_tick(&mut self, state: &mut State, root: &Path, now: i64) -> Result<()> {
        self.settle_uploads()?;
        if (self.cold.job.as_ref()).is_some_and(|j| j.thread.is_finished()) {
            self.end_job(root, now)?;
        }
        if self.cold.job.is_some() || self.cold.next_scan.is_some_and(|t| Instant::now() < t) {
            return Ok(());
        }
        if !self.cold.recovered
            && let Err(e) = self.recover_cold(root)
        {
            self.cold.next_scan = Some(Instant::now() + RETENTION_RETRY);
            return Err(e.context("recovering, before any day turns cold"));
        }
        if let Err(e) = self.finish_unfinished(root) {
            self.cold.next_scan = Some(Instant::now() + RETENTION_EVERY);
            return Err(e);
        }
        if let Some(day) = self.next_cold(root, now)? {
            return self.start_job(state, root, day, now);
        }
        self.cold.next_scan = Some(Instant::now() + RETENTION_EVERY);
        Ok(())
    }

    /// Steps 6 and 7 for each file the uploaders checked, under the lock.
    /// A lock that cannot be had leaves them for the next tick.
    pub(in crate::metrics) fn settle_uploads(&mut self) -> Result<()> {
        let crash = self.cold.crash;
        for (kind, link) in &mut self.cold.uploads {
            settle_link(link, *kind, &self.lock, crash)?;
        }
        Ok(())
    }

    /// Clears up what a crash left, under the lock, and starts each
    /// uploader not running. Fails, to be tried again, only when the lock,
    /// the lists of days or an uploader cannot be had. A day that fails
    /// is unfinished.
    pub(in crate::metrics) fn recover_cold(&mut self, root: &Path) -> Result<()> {
        self.recover_files(root)?;
        for (i, (dir, kind)) in roots(root).into_iter().enumerate() {
            let running = self.cold.uploads.iter().any(|(k, _)| *k == kind);
            if let Some(remote) = self.cold.remotes[i].clone()
                && !running
            {
                let link = Link::start(&dir, remote, self.lock.clone())?;
                self.cold.uploads.push((kind, link));
            }
        }
        self.cold.recovered = true;
        Ok(())
    }

    /// The files of [`Retention::recover_cold`], without the uploaders,
    /// as retention alone clears them up at its start: each `.N.tmp`, and
    /// what a day left between its renames. A day that fails is
    /// unfinished.
    pub(in crate::metrics) fn recover_files(&mut self, root: &Path) -> Result<()> {
        let lock = self.lock.clone();
        let _held = lock
            .hold_all()
            .context("taking the metric retention lock")?;
        let mut all = BTreeSet::new();
        for (dir, kind) in roots(root) {
            recover_uploads(&dir, kind)?;
            for day in layout::days(&dir)? {
                all.insert(day);
                for seq in layout::temps(&dir, day)? {
                    if let Err(e) = remove_dir(&layout::temp_dir(&dir, day, seq)) {
                        report(day, &e);
                    }
                }
            }
        }
        let store = self.cold.stores(Kind::MetricMinutes);
        for day in all {
            if let Err(e) = recover_day(root, day, store) {
                self.cold.unfinished.insert(day);
                report(day, &e.context("recovering, tried again each scan"));
            }
        }
        Ok(())
    }

    /// Clears up each unfinished day, under the lock, as a recovery would.
    fn finish_unfinished(&mut self, root: &Path) -> Result<()> {
        if self.cold.unfinished.is_empty() {
            return Ok(());
        }
        let lock = self.lock.clone();
        let _held = lock
            .hold_all()
            .context("taking the metric retention lock")?;
        let store = self.cold.stores(Kind::MetricMinutes);
        let mut days: Vec<Date> = self.cold.unfinished.iter().copied().collect();
        days.sort_unstable();
        let mut first = None;
        for day in days {
            match recover_day(root, day, store) {
                Ok(()) => {
                    self.cold.unfinished.remove(&day);
                }
                Err(e) => {
                    first.get_or_insert((day, e));
                }
            }
        }
        match first {
            None => Ok(()),
            Some((day, e)) => Err(e.context(format!(
                "finishing {day}, which turned cold; {} day(s) wait for this, and no other day turns cold before",
                self.cold.unfinished.len()
            ))),
        }
    }

    /// The oldest hot day to turn cold at `now`: past the hot days and the
    /// writer's window, not failed before, and with nothing retention
    /// would cut.
    fn next_cold(&self, root: &Path, now: i64) -> Result<Option<Date>> {
        let Some(hot) = self.hot_days else {
            return Ok(None);
        };
        let Ok(first_hot) = day_of(now).checked_sub(jiff::Span::new().days(hot)) else {
            return Ok(None);
        };
        let first = first_hot.min(window_first(now));
        for day in days::on_disk(root)? {
            if day >= first
                || self.cold.failed.contains(&day)
                || self.cold.unfinished.contains(&day)
            {
                continue;
            }
            // A day without segments has nothing to turn, and would be
            // picked again each scan before the days after it.
            match store::segments(root, day) {
                Ok(segments) if segments.is_empty() => continue,
                Ok(_) => {}
                Err(e) => {
                    report(day, &e);
                    continue;
                }
            }
            match self.cut_on(root, day, now) {
                Ok(cut) if !self.needs(day, &cut) => return Ok(Some(day)),
                Ok(_) => {}
                Err(e) => report(day, &e),
            }
        }
        Ok(None)
    }

    /// Steps 1 and 2: ends `day` and starts its conversion, unless ending
    /// it gave retention minutes to cut first.
    fn start_job(&mut self, state: &mut State, root: &Path, day: Date, now: i64) -> Result<()> {
        let numbers = state.end(day, now).and_then(|()| {
            let cut = self.cut_on(root, day, now)?;
            let segments = store::segments(root, day)?;
            ensure!(
                segments.iter().all(|(_, ended)| *ended),
                "a segment of {day} did not end"
            );
            let turns = !self.needs(day, &cut) && !segments.is_empty();
            Ok(turns.then(|| segments.iter().map(|(n, _)| *n).collect()))
        });
        match numbers {
            Ok(Some(numbers)) => {
                self.spawn(root, day, numbers);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) => {
                self.cold.failed.insert(day);
                Err(e.context(format!("turning {day} cold, left hot")))
            }
        }
    }

    /// Step 2, on a thread of its own.
    fn spawn(&mut self, root: &Path, day: Date, numbers: Vec<u32>) {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let mut pause = self.cold.pause.take();
        let root = root.to_path_buf();
        let list = numbers.clone();
        let thread = std::thread::spawn(move || {
            let minutes = minutes_root(&root);
            let stopped = || flag.load(Ordering::Relaxed);
            for n in list {
                let hours = layout::temp_dir(&root, day, n);
                let mins = layout::temp_dir(&minutes, day, n);
                write_segment(day, &hours, &flag, pause.take(), |h| {
                    write_segment(day, &mins, &flag, None, |m| {
                        convert::segment(&root, day, n, (h, m), &stopped).map(drop)
                    })
                })?;
            }
            Ok(())
        });
        self.cold.job = Some(Job {
            day,
            numbers,
            stop,
            thread,
        });
    }

    /// Waits for the job, then steps 3 and 4. A job that failed leaves the
    /// day hot until the server restarts; one that could not take the
    /// lock is tried again a minute later.
    pub(in crate::metrics) fn end_job(&mut self, root: &Path, now: i64) -> Result<()> {
        let Some(job) = self.cold.job.take() else {
            return Ok(());
        };
        let (day, numbers) = (job.day, job.numbers);
        let written = (job.thread.join())
            .map_err(|_panic| anyhow::anyhow!("the conversion panicked"))
            .and_then(|r| r);
        if self.cold.crash == Some(Step::Written) {
            return written;
        }
        let ended = if job.stop.load(Ordering::Relaxed) {
            Ok(Ended::Hot)
        } else {
            written.and_then(|()| self.switch(root, day, &numbers, now))
        };
        let wait = if matches!(ended, Ok(Ended::Cold)) {
            self.cold.nudge();
            Duration::ZERO
        } else {
            RETENTION_EVERY
        };
        self.cold.next_scan = Some(Instant::now() + wait);
        match ended {
            Ok(Ended::Cold) => Ok(()),
            Ok(Ended::Hot) => roll_back(root, day, &numbers),
            Ok(Ended::Unfinished(e)) => {
                self.cold.unfinished.insert(day);
                Err(e.context(format!(
                    "turning {day} cold: its hour segments are in place, the hot day is left for the next try"
                )))
            }
            Ok(Ended::Locked(e)) => {
                let left = roll_back(root, day, &numbers);
                Err(e.context(format!(
                    "turning {day} cold, left hot for the next try: {left:?}"
                )))
            }
            Err(e) => {
                self.cold.failed.insert(day);
                let left = roll_back(root, day, &numbers);
                Err(e.context(format!("turning {day} cold, left hot: {left:?}")))
            }
        }
    }

    /// Steps 3 and 4, under the lock.
    fn switch(&mut self, root: &Path, day: Date, numbers: &[u32], now: i64) -> Result<Ended> {
        let lock = self.lock.clone();
        let _held = match lock.hold_all() {
            Ok(held) => held,
            Err(e) => return Ok(Ended::Locked(e.context("taking the metric retention lock"))),
        };
        self.refresh()?;
        let cut = self.cut_on(root, day, now)?;
        let segments = store::segments(root, day)?;
        let same = segments.iter().map(|(n, _)| *n).eq(numbers.iter().copied());
        if self.needs(day, &cut) || !same || segments.iter().any(|(_, ended)| !ended) {
            return Ok(Ended::Hot);
        }
        let mut renamed = false;
        if let Err(e) = rename_all(root, day, numbers, &mut renamed) {
            // What was renamed is left to the recovery the next scan runs.
            if renamed {
                self.cold.recovered = false;
            }
            return Err(e);
        }
        self.cold.swept.remove(&day);
        if self.cold.crash == Some(Step::Renamed) {
            return Ok(Ended::Cold);
        }
        // From here the cold files hold the day; a hot day left behind
        // holds the same rows, and the day is finished before any other
        // turns cold.
        Ok(match self.trash_hot(root, day) {
            Ok(()) => Ended::Cold,
            Err(e) => Ended::Unfinished(e.context("removing the hot day")),
        })
    }

    /// Step 4: the hot day, whose rows the cold files hold, goes.
    fn trash_hot(&self, root: &Path, day: Date) -> Result<()> {
        let target = day_dirs::to_trash(root, day)?;
        if self.cold.crash == Some(Step::Trashed) {
            return Ok(());
        }
        remove_dir(&target)
    }

    /// Stops the job and the uploaders, for a server shutting down.
    pub fn stop_cold(&mut self, root: &Path) {
        if let Some(job) = &self.cold.job {
            job.stop.store(true, Ordering::Relaxed);
            let now = crate::time::now_ns();
            if let Err(e) = self.end_job(root, now) {
                self_report::warn("metric writer", format_args!("cold tier: {e:#}"));
            }
        }
        for (_, mut link) in self.cold.uploads.drain(..) {
            link.stop();
        }
    }

    /// Turns `day` cold now, waiting for the conversion. For tests.
    #[cfg(test)]
    pub(in crate::metrics) fn turn_cold(
        &mut self,
        state: &mut State,
        root: &Path,
        day: Date,
        now: i64,
    ) -> Result<()> {
        if !self.cold.recovered {
            self.recover_cold(root)?;
        }
        self.start_job(state, root, day, now)?;
        self.end_job(root, now)
    }
}

/// Step 3 for `numbers` of `day`, the minute segments first: each `.N.tmp`
/// renamed to `N`, which must not be there. `renamed` tells whether any
/// was, when it fails.
fn rename_all(root: &Path, day: Date, numbers: &[u32], renamed: &mut bool) -> Result<()> {
    for (dir, _) in roots(root).iter().rev() {
        for n in numbers {
            let to = layout::segment_dir(dir, day, *n);
            ensure!(
                std::fs::symlink_metadata(&to).is_err_and(|e| e.kind() == ErrorKind::NotFound),
                "{} is there already",
                to.display()
            );
            std::fs::rename(layout::temp_dir(dir, day, *n), &to)?;
            *renamed = true;
        }
        layout::sync_dir(&layout::day_dir(dir, day))?;
        layout::sync_dir(&layout::cold_root(dir))?;
        layout::sync_dir(dir)?;
    }
    Ok(())
}

/// What a crash left of `day`: a minute segment without its hour segment
/// while the hot one is there goes, tombstones first when the minutes
/// have a `store`, as the uploader may have sent it, and its day with it
/// when that leaves the day empty. So does each hot segment whose hour
/// segment is in place, the whole hot day when none is left.
fn recover_day(root: &Path, day: Date, store: bool) -> Result<()> {
    let hours: BTreeSet<u32> = layout::segments(root, day)?.into_iter().collect();
    let hot = store::segments(root, day)?;
    let minutes = minutes_root(root);
    for n in layout::segments(&minutes, day)? {
        if !hours.contains(&n) && hot.iter().any(|(h, _)| *h == n) {
            let seg = layout::segment_dir(&minutes, day, n);
            if store {
                let projects: Vec<u64> = layout::files(Kind::MetricMinutes, &seg)?
                    .into_iter()
                    .map(|(p, _)| p)
                    .collect();
                tombstones(&minutes, day, n, &projects)?;
            }
            remove_dir(&seg)?;
        }
    }
    remove_if_empty(&layout::day_dir(&minutes, day))?;
    let cold: Vec<u32> = (hot.iter().map(|(n, _)| *n))
        .filter(|n| hours.contains(n))
        .collect();
    if cold.is_empty() {
        return Ok(());
    }
    if cold.len() == hot.len() {
        return remove_dir(&day_dirs::to_trash(root, day)?);
    }
    for n in cold {
        remove_dir(&store::segment_dir(root, day, n))?;
        layout::remove_file(&store::ended_file(root, day, n))?;
    }
    Ok(())
}

/// Removes the directory `dir` when it is a real one and holds nothing.
fn remove_if_empty(dir: &Path) -> Result<()> {
    if !day_dirs::real_dir(dir)? || std::fs::read_dir(dir)?.next().is_some() {
        return Ok(());
    }
    std::fs::remove_dir(dir).with_context(|| format!("removing {}", dir.display()))?;
    dir.parent().map_or(Ok(()), layout::sync_dir)
}

/// Drops what a job wrote for `numbers` of `day`.
fn roll_back(root: &Path, day: Date, numbers: &[u32]) -> Result<()> {
    for (dir, _) in roots(root) {
        for n in numbers {
            remove_dir(&layout::temp_dir(&dir, day, *n))?;
        }
    }
    Ok(())
}

pub(in crate::metrics) fn report(day: Date, e: &anyhow::Error) {
    self_report::warn("metric writer", format_args!("cold tier, {day}: {e:#}"));
}

#[cfg(test)]
#[path = "cold_turn_tests.rs"]
pub(in crate::metrics) mod tests;

#[cfg(test)]
#[path = "cold_turn_fail_tests.rs"]
mod fail_tests;

#[cfg(test)]
#[path = "cold_read_tests.rs"]
mod read_tests;
