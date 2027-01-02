//! Metric retention without a writer. A server that stored metrics once
//! and runs without `--unstable-metrics` now still cuts them by their
//! retention and cuts removed projects' days, so a removal does not wait
//! for good. Nothing is written or taken in: the passes run every
//! [`TICK_EVERY`] as the writer's would, after what a crashed cold turn
//! left is cleared up. No day turns cold, and no hot segment a crash left
//! unended is ended: that waits for the writer. See "Retention" under "Metrics"
//! in docs/design.md.

use super::{
    retention::Retention,
    writer::{Clock, Schedule, TICK_EVERY, gate, report},
};
use crate::logs::{LogLevel, store::log_days::LogDays};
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
    /// the time `clock` reads. It pauses for a backup between passes, as
    /// the writer does, its gate entered before it starts.
    pub fn start(root: PathBuf, mut retention: Retention, clock: Clock) -> Result<Self> {
        let marks = retention.marks();
        let mut gate = gate(&root);
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("metric retention".to_owned())
            .spawn(move || {
                // First what a crashed cold turn left: a `.N.tmp` keeps the
                // rows of a project removed since, which no pass cuts.
                let recovered = retention.recover_files(&root);
                report(LogLevel::Warn, "cold recovery", recovered);
                let mut schedule = Schedule::new();
                loop {
                    schedule.tick(&mut retention, &root, clock());
                    if !matches!(
                        stopped.recv_timeout(TICK_EVERY),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                    if let Some(gate) = &mut gate {
                        report(LogLevel::Warn, "backup pause", gate.check());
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
