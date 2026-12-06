//! Turns hot span days cold, on the trace writer thread, with the work on
//! a thread of its own so ingest goes on: the steps, the recovery and the
//! late spans of the log tier (`src/logs/cold_turn.rs`), with the trace
//! retention lock and settings.
//!
//! 1. The writer closes the day and seals it for segment N.
//! 2. A converter thread writes segment N into `.N.tmp`.
//! 3. The writer, under the trace retention lock and with the settings
//!    read again, checks that the seal still holds and renames `.N.tmp`
//!    to `N`. From here a reader takes segment N and leaves the hot day.
//! 4. The writer renames the hot day into `.trash` and removes it there.
//!
//! A span written to a sealed day, or retention deleting from it, takes
//! the seal off, so step 3 drops the segment and the day stays hot. When
//! the seal names a segment that exists, step 4 goes first, so the span
//! goes into a new hot day that readers see.

use super::{
    super::{Retention, State},
    convert::{self, SETTINGS},
};
use crate::{
    logs::store::{
        RETENTION_EVERY, RETENTION_RETRY,
        cold::{
            Kind, layout,
            remote::Remote,
            settle::recover_uploads,
            turn::{Pause, Step, remove_dir, write_segment},
            upload::Link,
        },
        day_dirs,
        retention::Cut,
    },
    self_report,
    time::{day_of, now_ns},
};
use anyhow::{Context, Result};
use jiff::civil::Date;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// What the trace writer knows of its cold days.
pub(in crate::traces::store) struct Cold {
    job: Option<Job>,
    /// Days that failed to turn cold, left as they are until the server
    /// restarts.
    failed: HashSet<Date>,
    /// Days whose segment is in place and whose hot day step 4 failed to
    /// remove, tried again each minute.
    unfinished: HashSet<Date>,
    /// Whether what a crash left is cleared up. No job starts before.
    recovered: bool,
    /// What retention last deleted from each day's segments.
    pub(in crate::traces::store) swept: HashMap<Date, Cut>,
    next_scan: Instant,
    /// Where to stop, for a test.
    pub(in crate::traces::store) crash: Option<Step>,
    /// Where to hold the next conversion, for a test.
    pub(in crate::traces::store) pause: Option<Pause>,
    /// The object store of the trace root, when it has one.
    pub(in crate::traces::store) remote: Option<Arc<Remote>>,
    /// The uploader, while the writer takes spans and there is a store.
    pub(in crate::traces::store) upload: Option<Link>,
}

struct Job {
    day: Date,
    seq: u32,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Result<()>>,
}

/// How a job ended, as for logs.
enum Ended {
    Cold,
    Hot,
    Locked(anyhow::Error),
    Unfinished(anyhow::Error),
}

impl Cold {
    pub(in crate::traces::store) fn new() -> Self {
        Self {
            job: None,
            failed: HashSet::new(),
            unfinished: HashSet::new(),
            recovered: false,
            swept: HashMap::new(),
            next_scan: Instant::now(),
            crash: None,
            pause: None,
            remote: None,
            upload: None,
        }
    }

    /// Whether `day` is turning cold now.
    pub(in crate::traces::store) fn busy(&self, day: Date) -> bool {
        self.job.as_ref().is_some_and(|j| j.day == day)
    }

    /// Holds the next conversion once its files are written.
    #[cfg(test)]
    pub(in crate::traces::store) fn pause_next(
        &mut self,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (pause, there, go) = Pause::new();
        self.pause = Some(pause);
        (there, go)
    }
}

impl State {
    /// Finishes or rolls back what a crash left of days turning cold, as
    /// the log writer does. Fails, to be tried again, only when the lock
    /// or the list of days cannot be had.
    pub(in crate::traces::store) fn recover_cold(
        &mut self,
        lock: &crate::retention::Lock,
    ) -> Result<()> {
        let _held = lock.hold_all().context("taking the trace retention lock")?;
        for day in hot_days(&self.root)? {
            let hot = self.root.join(day.to_string());
            let recovered = match self.finish(day) {
                Ok(true) => Ok(()),
                Ok(false) => layout::remove_seal(&hot),
                Err(e) => Err(e),
            };
            match recovered {
                Ok(()) => {}
                Err(e) if self.cold.unfinished.contains(&day) => {
                    report(day, &e.context("recovering, tried again each minute"));
                }
                Err(e) => {
                    self.cold.failed.insert(day);
                    report(day, &e.context("recovering"));
                }
            }
        }
        recover_uploads(&self.root, Kind::Spans)?;
        for day in layout::days(&self.root)? {
            for seq in layout::temps(&self.root, day)? {
                if let Err(e) = remove_dir(&layout::temp_dir(&self.root, day, seq)) {
                    report(day, &e);
                }
            }
        }
        self.cold.recovered = true;
        Ok(())
    }

    /// Step 4 for a day whose seal names a segment that exists. Returns
    /// whether it did.
    fn finish(&mut self, day: Date) -> Result<bool> {
        let in_place = match layout::seal(&self.root.join(day.to_string()))? {
            Some(seq) => layout::segments(&self.root, day)?.contains(&seq),
            None => false,
        };
        if !in_place {
            self.cold.unfinished.remove(&day);
            return Ok(false);
        }
        let trashed = self.trash_hot(day);
        if trashed.is_ok() {
            self.cold.unfinished.remove(&day);
        } else {
            self.cold.unfinished.insert(day);
        }
        trashed.map(|()| true)
    }

    /// Step 4 again for each day a failure left unfinished.
    fn finish_unfinished(&mut self) -> Result<()> {
        let mut days: Vec<Date> = self.cold.unfinished.iter().copied().collect();
        days.sort_unstable();
        let mut first = None;
        for day in days {
            if let Err(e) = self.finish(day) {
                first.get_or_insert((day, e));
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

    /// Settles what the uploader sent, then ends a job that finished and
    /// starts the next, for a writer that takes spans. Called on each
    /// commit tick.
    pub(in crate::traces::store) fn cold_tick(
        &mut self,
        retention: &mut Retention,
        now: i64,
    ) -> Result<()> {
        // A writer that runs retention only settles what its uploader
        // sent, and turns no day cold.
        self.settle_uploads(&retention.lock)?;
        if !retention.ingest {
            return Ok(());
        }
        if self
            .cold
            .job
            .as_ref()
            .is_some_and(|j| j.thread.is_finished())
        {
            self.end_job(retention)?;
        }
        if self.cold.job.is_some() || Instant::now() < self.cold.next_scan {
            return Ok(());
        }
        if !self.cold.recovered
            && let Err(e) = self.recover_cold(&retention.lock)
        {
            self.cold.next_scan = Instant::now() + RETENTION_RETRY;
            return Err(e.context("recovering, before any day turns cold"));
        }
        if let Err(e) = self.finish_unfinished() {
            self.cold.next_scan = Instant::now() + RETENTION_EVERY;
            return Err(e);
        }
        if let Some(day) = self.next_cold(retention, now)? {
            return self.start_job(day);
        }
        self.cold.next_scan = Instant::now() + RETENTION_EVERY;
        Ok(())
    }

    /// The oldest hot day to turn cold at `now`: past the hot days, not
    /// open, not failed before, and with nothing retention would delete.
    fn next_cold(&self, retention: &Retention, now: i64) -> Result<Option<Date>> {
        let Some(hot) = retention.hot_days else {
            return Ok(None);
        };
        let today = day_of(now);
        let Some(first_hot) = today.checked_sub(jiff::Span::new().days(hot)).ok() else {
            return Ok(None);
        };
        Ok(hot_days(&self.root)?
            .into_iter()
            .filter(|d| *d < first_hot && !self.open.contains_key(d))
            .filter(|d| !self.cold.failed.contains(d))
            .find(|d| !retention.needs(*d, &retention.cut(*d, now))))
    }

    /// Steps 1 and 2: seals `day` and starts its conversion.
    pub(in crate::traces::store) fn start_job(&mut self, day: Date) -> Result<()> {
        self.close(day)?;
        let started = self.finish(day).and_then(|finished| {
            if finished {
                Ok(None)
            } else {
                self.seal(day).map(Some)
            }
        });
        match started {
            Ok(Some(seq)) => {
                self.spawn(day, seq);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) if self.cold.unfinished.contains(&day) => {
                Err(e.context(format!("finishing {day}, which turned cold")))
            }
            Err(e) => {
                self.cold.failed.insert(day);
                Err(e.context(format!("turning {day} cold, left as it is")))
            }
        }
    }

    /// Step 1 past the close: the seal for the next segment.
    fn seal(&self, day: Date) -> Result<u32> {
        let seq = layout::segments(&self.root, day)?
            .last()
            .map_or(1, |s| s + 1);
        layout::write_seal(&self.root.join(day.to_string()), seq)?;
        Ok(seq)
    }

    /// Step 2, on a thread of its own.
    fn spawn(&mut self, day: Date, seq: u32) {
        let hot = self.root.join(day.to_string());
        let stop = Arc::new(AtomicBool::new(false));
        let temp = layout::temp_dir(&self.root, day, seq);
        let crashed = self.cold.crash == Some(Step::Sealed);
        let pause = self.cold.pause.take();
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            anyhow::ensure!(!crashed, "stopped after the seal");
            write_segment(day, &temp, &flag, pause, |temp| {
                let name = |project| layout::file(Kind::Spans, temp, project);
                let stopped = || flag.load(Ordering::Relaxed);
                convert::day(&hot, day, seq, SETTINGS, &name, &stopped).map(drop)
            })
        });
        self.cold.job = Some(Job {
            day,
            seq,
            stop,
            thread,
        });
    }

    /// Takes the seal off `day`, before a span is written to it or
    /// retention deletes from it. A seal that names a segment that exists
    /// has step 4 done first. Returns whether the hot day went that way.
    pub(in crate::traces::store) fn unseal(&mut self, day: Date) -> Result<bool> {
        let hot = self.root.join(day.to_string());
        if let Some(job) = self.cold.job.as_ref().filter(|j| j.day == day) {
            job.stop.store(true, Ordering::Relaxed);
            if let Err(e) = layout::remove_seal(&hot) {
                report(day, &e);
            }
            return Ok(false);
        }
        if self
            .finish(day)
            .with_context(|| format!("finishing {day}, which turned cold"))?
        {
            return Ok(true);
        }
        if let Err(e) = layout::remove_seal(&hot) {
            report(day, &e);
        }
        Ok(false)
    }

    /// Waits for the job, then steps 3 and 4. A job that failed is tried
    /// again a minute later.
    pub(in crate::traces::store) fn end_job(&mut self, retention: &mut Retention) -> Result<()> {
        let Some(job) = self.cold.job.take() else {
            return Ok(());
        };
        let ended = self.join(job, retention);
        let pause = if ended.is_ok() {
            self.nudge();
            Duration::ZERO
        } else {
            RETENTION_EVERY
        };
        self.cold.next_scan = Instant::now() + pause;
        ended
    }

    /// Waits for `job`, then steps 3 and 4.
    fn join(&mut self, job: Job, retention: &mut Retention) -> Result<()> {
        let (day, seq) = (job.day, job.seq);
        let written = job
            .thread
            .join()
            .map_err(|_panic| anyhow::anyhow!("the conversion panicked"))
            .and_then(|r| r);
        if [Some(Step::Sealed), Some(Step::Written)].contains(&self.cold.crash) {
            return written;
        }
        let ended = if job.stop.load(Ordering::Relaxed) {
            Ok(Ended::Hot)
        } else {
            written.and_then(|()| self.switch(day, seq, retention))
        };
        match ended {
            Ok(Ended::Cold) => Ok(()),
            Ok(Ended::Hot) => self.roll_back(day, seq),
            Ok(Ended::Unfinished(e)) => {
                self.cold.unfinished.insert(day);
                Err(e.context(format!(
                    "turning {day} cold: segment {seq} is in place, the hot day is left for the next try"
                )))
            }
            Ok(Ended::Locked(e)) => Err(match self.roll_back(day, seq) {
                Ok(()) => e.context(format!("turning {day} cold, left hot for the next tick")),
                Err(left) => e.context(format!("turning {day} cold, then: {left:#}")),
            }),
            Err(e) => {
                self.cold.failed.insert(day);
                Err(match self.roll_back(day, seq) {
                    Ok(()) => e.context(format!("turning {day} cold, left hot")),
                    Err(left) => e.context(format!("turning {day} cold, then: {left:#}")),
                })
            }
        }
    }

    /// Drops what a job for segment `seq` of `day` wrote and takes the
    /// seal off.
    fn roll_back(&self, day: Date, seq: u32) -> Result<()> {
        remove_dir(&layout::temp_dir(&self.root, day, seq))?;
        layout::remove_seal(&self.root.join(day.to_string()))
    }

    /// Steps 3 and 4, under the trace retention lock.
    fn switch(&mut self, day: Date, seq: u32, retention: &mut Retention) -> Result<Ended> {
        let lock = retention.lock.clone();
        let _held = match lock.hold_all() {
            Ok(held) => held,
            Err(e) => return Ok(Ended::Locked(e.context("taking the trace retention lock"))),
        };
        retention.refresh()?;
        let hot = self.root.join(day.to_string());
        let cut = retention.cut(day, now_ns());
        if layout::seal(&hot)? != Some(seq)
            || retention.needs(day, &cut)
            || self.open.contains_key(&day)
        {
            return Ok(Ended::Hot);
        }
        let dir = layout::segment_dir(&self.root, day, seq);
        std::fs::rename(layout::temp_dir(&self.root, day, seq), &dir)?;
        Ok(match self.after_rename(day, seq, retention) {
            Ok(()) => Ended::Cold,
            Err(e) => Ended::Unfinished(e),
        })
    }

    /// The directories synced, what retention swept handed to the cold
    /// day when the segment is its first, then step 4.
    fn after_rename(&mut self, day: Date, seq: u32, retention: &Retention) -> Result<()> {
        layout::sync_dir(&layout::day_dir(&self.root, day))?;
        layout::sync_dir(&layout::cold_root(&self.root))?;
        layout::sync_dir(&self.root)?;
        if self.cold.crash == Some(Step::Renamed) {
            return Ok(());
        }
        // A span written since the sweep may be one the cut would take.
        let swept = (!self.written.contains(&day))
            .then(|| retention.swept(day).cloned())
            .flatten();
        self.cold.swept.remove(&day);
        if layout::segments(&self.root, day)? == [seq]
            && let Some(cut) = swept
        {
            self.cold.swept.insert(day, cut);
        }
        self.trash_hot(day)
    }

    /// Step 4: the hot day, whose spans a segment holds, goes.
    fn trash_hot(&mut self, day: Date) -> Result<()> {
        let target = day_dirs::to_trash(&self.root, day)?;
        if self.cold.crash == Some(Step::Trashed) {
            return Ok(());
        }
        remove_dir(&target)
    }

    /// Stops the job, for a server shutting down, and rolls it back.
    pub(in crate::traces::store) fn stop_cold(&mut self, retention: &mut Retention) -> Result<()> {
        let Some(job) = self.cold.job.as_ref() else {
            return Ok(());
        };
        job.stop.store(true, Ordering::Relaxed);
        let day = job.day;
        self.unseal(day)?;
        self.end_job(retention)
    }

    /// Turns `day` cold now, waiting for the conversion. For tests.
    #[cfg(test)]
    pub(in crate::traces::store) fn turn_cold(
        &mut self,
        day: Date,
        retention: &mut Retention,
    ) -> Result<()> {
        self.start_job(day)?;
        self.end_job(retention)
    }
}

/// The hot days of the trace directory `root`, oldest first.
fn hot_days(root: &std::path::Path) -> Result<Vec<Date>> {
    let mut all: Vec<Date> = match std::fs::read_dir(root) {
        Ok(entries) => entries
            .filter_map(|e| match day_dirs::entry(&e.ok()?) {
                day_dirs::Entry::Day(day) => Some(day),
                day_dirs::Entry::Stray(_) | day_dirs::Entry::Other => None,
            })
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    all.sort_unstable();
    Ok(all)
}

pub(in crate::traces::store) fn report(day: Date, e: &anyhow::Error) {
    self_report::warn("trace writer", format_args!("cold tier, {day}: {e:#}"));
}

#[cfg(test)]
#[path = "cold_turn_tests.rs"]
pub(in crate::traces::store) mod tests;

#[cfg(test)]
#[path = "cold_turn_fail_tests.rs"]
mod fail_tests;
