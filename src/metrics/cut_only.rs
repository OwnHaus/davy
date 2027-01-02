//! Metric retention without a writer. A server that stored metrics once
//! and runs without `--unstable-metrics` now still cuts them by their
//! retention and cuts removed projects' days, so a removal does not wait
//! for good. Nothing is written or taken in: the passes run every
//! [`TICK_EVERY`] as the writer's would. See "Retention" under "Metrics"
//! in docs/design.md.

use super::{
    retention::Retention,
    writer::{Clock, Schedule, TICK_EVERY},
};
use crate::logs::store::log_days::LogDays;
use anyhow::Result;
use std::{
    path::PathBuf,
    sync::mpsc,
    thread::{self, JoinHandle},
};

/// The thread of the passes, and what stops it.
pub struct CutOnly {
    thread: JoinHandle<()>,
    stop: mpsc::Sender<()>,
    marks: LogDays,
}

impl CutOnly {
    /// Starts passes of `retention` over the metric directory `root`, on
    /// the time `clock` reads.
    pub fn start(root: PathBuf, mut retention: Retention, clock: Clock) -> Result<Self> {
        let marks = retention.marks();
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("metric retention".to_owned())
            .spawn(move || {
                let mut schedule = Schedule::new();
                loop {
                    schedule.tick(&mut retention, &root, clock());
                    if !matches!(
                        stopped.recv_timeout(TICK_EVERY),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            })?;
        Ok(Self {
            thread,
            stop,
            marks,
        })
    }

    /// The marks of what the passes cut, which the usage flush writes.
    pub fn marks(&self) -> LogDays {
        self.marks.clone()
    }

    /// Stops the passes after the one running, and waits for it.
    pub fn finish(self) -> Result<()> {
        drop(self.stop);
        self.thread
            .join()
            .map_err(|_panic| anyhow::anyhow!("metric retention panicked"))
    }
}

#[cfg(test)]
#[path = "cut_only_tests.rs"]
mod tests;
