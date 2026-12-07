//! The trace writer thread: it takes batches of spans from the trace
//! queue, writes each span to the day of its end, commits every second,
//! reads the free space of the data volume every second and runs retention
//! every minute.

use super::{
    COMMIT_EVERY, QUEUE_BYTES, QUEUE_SPANS, Retention, State,
    floor::{self, CHECK_EVERY, Floor, MIN_FLOOR, Volume},
};
use crate::{
    backup::pause::{Gate, TRACE_WRITER},
    logs::{
        LogLevel,
        store::{
            LogDays, RETENTION_BUDGET, RETENTION_EVERY, RETENTION_RETRY, cold::remote::Remote,
        },
    },
    queue::{Inbox, Queue, QueueError},
    self_report,
    time::now_ns,
    traces::Batch,
};
use anyhow::{Context as _, Result};
use std::{
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

/// Why the trace queue refused a batch.
#[derive(Debug, PartialEq, Eq)]
pub enum TraceQueueError {
    /// The data volume is below the free-disk floor: `davy_low_disk`.
    LowDisk,
    /// The queue has no room for the batch now.
    Full,
    /// The batch is larger than the whole queue and never fits.
    TooLarge,
    Stopped,
}

impl From<QueueError> for TraceQueueError {
    fn from(e: QueueError) -> Self {
        match e {
            QueueError::Full => Self::Full,
            QueueError::TooLarge => Self::TooLarge,
            QueueError::Stopped => Self::Stopped,
        }
    }
}

/// The ingest side of the trace queue: the queue of [`crate::queue`],
/// weighed by [`Batch::heap`], which also refuses spans while the data
/// volume is below its floor.
#[derive(Clone)]
pub struct TraceQueue {
    queue: Queue<Batch>,
    floor: Floor,
}

pub type SpanInbox = Inbox<Batch>;

impl TraceQueue {
    pub fn bounded(spans: usize, bytes: usize, floor: Floor) -> (Self, SpanInbox) {
        let (queue, inbox) = Queue::bounded(spans, bytes);
        (Self { queue, floor }, inbox)
    }

    /// Whether spans are refused for want of disk now, so ingest can refuse
    /// them before it parses them.
    pub fn low_disk(&self) -> bool {
        self.floor.low()
    }

    /// Whether `batch` fits now, as [`Queue::has_room`].
    pub fn has_room(&self, batch: &Batch) -> bool {
        self.queue.has_room(batch)
    }

    pub fn push(&self, batch: Batch) -> Result<(), TraceQueueError> {
        if self.floor.low() {
            return Err(TraceQueueError::LowDisk);
        }
        Ok(self.queue.push(batch)?)
    }
}

pub struct TraceWriter {
    /// Where ingest queues spans. Dropping it stops the thread.
    pub queue: TraceQueue,
    pub thread: thread::JoinHandle<()>,
    /// What the writer stored and retention cut, for `trace_days`.
    pub days: LogDays,
    /// Whether the thread is alive, not stuck and its writes reach the
    /// disk, for `/healthz`.
    pub beat: crate::beat::Beat,
}

impl TraceWriter {
    /// Starts the writer of the day indexes in `root`, the trace directory
    /// of a data directory ([`super::dir`]), which cuts spans by
    /// `retention`. Cold files go to `remote` when there is one, and their
    /// objects are deleted there when retention cuts them.
    pub fn start(root: PathBuf, retention: Retention, remote: Option<Arc<Remote>>) -> Result<Self> {
        Self::spawn(root, floor::statvfs, Some(retention), remote)
    }

    /// A writer that takes spans and reads the free space with `volume`,
    /// with no retention.
    pub fn start_on(root: PathBuf, volume: Volume) -> Result<Self> {
        Self::spawn(root, volume, None, None)
    }

    /// A writer that reads the free space with `volume`, and runs
    /// `retention` when there is one.
    fn spawn(
        root: PathBuf,
        volume: Volume,
        retention: Option<Retention>,
        remote: Option<Arc<Remote>>,
    ) -> Result<Self> {
        let floor = Floor::default();
        std::fs::create_dir_all(&root)?;
        // Read before the queue is handed out, so a volume already below
        // the floor refuses the first spans too.
        check_floor(&floor, volume, &root);
        let (queue, inbox) = TraceQueue::bounded(QUEUE_SPANS, QUEUE_BYTES, floor.clone());
        lock_dir(&root)?;
        // Entered before the thread starts, as the log writer's, so a
        // backup that follows the start finds this writer.
        let gate = gate(&root);
        let mut state = State::new(root);
        state.cold.remote = remote;
        let days = state.days.clone();
        let beat = crate::beat::Beat::default();
        let shared = beat.clone();
        let thread = thread::spawn(move || {
            let _gone = shared.guard();
            let _told = Told;
            run(state, &inbox, (&floor, volume), retention, gate, &shared);
        });
        Ok(Self {
            queue,
            thread,
            days,
            beat,
        })
    }
}

/// When retention runs next, and how long it waits after a failure.
struct Schedule {
    next: Instant,
    retry: Duration,
}

impl Schedule {
    /// Runs a pass of `retention` when one is due. Retention goes first,
    /// so spans are written with each project's own retention read.
    fn tick(&mut self, retention: &mut Retention, state: &mut State) {
        if Instant::now() < self.next {
            return;
        }
        let pass = retention.pass(state, now_ns(), RETENTION_BUDGET);
        let wait = if pass.is_ok() {
            self.retry = RETENTION_RETRY;
            RETENTION_EVERY
        } else {
            let wait = self.retry;
            self.retry = (self.retry * 2).min(RETENTION_EVERY);
            wait
        };
        self.next = Instant::now() + wait;
        report(LogLevel::Warn, "retention", pass);
    }
}

/// Makes the directory of the trace retention lock in the trace directory
/// `root`.
fn lock_dir(root: &std::path::Path) -> Result<()> {
    let dir = super::lock_dir(root);
    std::fs::create_dir_all(&dir).with_context(|| {
        format!(
            "making {}: spans are not cut and removed projects are not forgotten until the trace writer can make it, at the next start",
            dir.display()
        )
    })
}

/// The backup gate of the trace directory `root`. A gate that cannot be
/// opened is reported and the writer writes on without it, as the log
/// writer does: a backup then refuses the server, as its spans could change
/// while they are linked.
fn gate(root: &std::path::Path) -> Option<Gate> {
    match Gate::open(root, TRACE_WRITER) {
        Ok(gate) => Some(gate),
        Err(e) => {
            report(LogLevel::Warn, "backup pause", Err(e));
            None
        }
    }
}

/// Says so when the trace writer's thread ends in a panic, besides
/// `/healthz`: only its passes let a removed project be forgotten.
struct Told;

impl Drop for Told {
    fn drop(&mut self) {
        if thread::panicking() {
            self_report::error(
                "trace writer",
                "stopped by a panic: spans are not cut and removed projects are not forgotten until davy serve restarts",
            );
        }
    }
}

/// The writer's loop, on its own thread: until the queue closes it reads
/// the free space, runs retention when it has one, takes batches and
/// commits, and waits for backups between turns.
fn run(
    mut state: State,
    inbox: &SpanInbox,
    (floor, volume): (&Floor, Volume),
    mut retention: Option<Retention>,
    mut gate: Option<Gate>,
    beat: &crate::beat::Beat,
) {
    if let Some(gate) = &mut gate {
        report(LogLevel::Warn, "backup pause", gate.check());
    }
    if let Some(retention) = &retention {
        state.start_cold(retention, |what, r| report(LogLevel::Warn, what, r));
    }
    let mut next_commit = Instant::now() + COMMIT_EVERY;
    let mut next_floor = Instant::now() + CHECK_EVERY;
    let mut schedule = Schedule {
        next: Instant::now(),
        retry: RETENTION_RETRY,
    };
    loop {
        beat.busy();
        if Instant::now() >= next_floor {
            check_floor(floor, volume, state.root());
            next_floor = Instant::now() + CHECK_EVERY;
        }
        if let Some(retention) = &mut retention {
            schedule.tick(retention, &mut state);
        }
        let mut until = next_commit.min(next_floor);
        if retention.is_some() {
            until = until.min(schedule.next);
        }
        beat.idle();
        let got = inbox.recv_timeout(until.saturating_duration_since(Instant::now()));
        beat.busy();
        match got {
            Ok((batch, _held)) => {
                let added = state.add(batch.spans);
                if added.is_err() {
                    beat.failed_write();
                }
                report(LogLevel::Error, "write", added);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        if now >= next_commit {
            commit(&mut state, beat);
            report(LogLevel::Warn, "close idle", state.close_idle());
            if let Some(retention) = &mut retention {
                report(
                    LogLevel::Warn,
                    "cold tier",
                    state.cold_tick(retention, now_ns()),
                );
            }
            next_commit = now + COMMIT_EVERY;
        }
        if let Some(gate) = &mut gate {
            report(LogLevel::Warn, "backup pause", gate.check());
        }
    }
    if let Some(retention) = &mut retention {
        report(LogLevel::Warn, "cold tier", state.stop_cold(retention));
    }
    state.stop_uploads();
    report(LogLevel::Error, "shutdown", state.close_all());
}

/// Commits what waits, and tells `beat` whether it reached the disk.
fn commit(state: &mut State, beat: &crate::beat::Beat) {
    let dirty = state.dirty();
    let committed = state.commit();
    match &committed {
        Ok(()) if dirty => beat.wrote(),
        Ok(()) => {}
        Err(_) => beat.failed_write(),
    }
    report(LogLevel::Error, "commit", committed);
}

/// Reads the free space of the trace directory's volume and says when
/// spans start or stop being refused for it. A reading that fails leaves
/// the floor as it was and warns: spans are not refused for good because
/// the volume could not be read once.
fn check_floor(floor: &Floor, volume: Volume, root: &std::path::Path) {
    match floor.check(root, volume) {
        Ok(Some(true)) => self_report::warn(
            "trace writer",
            format_args!(
                "free disk space is below the larger of 5% of the volume and {} GiB: spans are refused until it is back to the floor plus 1% of the volume",
                MIN_FLOOR >> 30
            ),
        ),
        Ok(Some(false)) => self_report::info(
            "trace writer",
            "free disk space is back: spans are taken again",
        ),
        Ok(None) => {}
        Err(e) => report(LogLevel::Warn, "free disk", Err(e)),
    }
}

/// Reports a failure of the trace writer to Davy's own project, which the
/// log writer stores.
fn report(level: LogLevel, what: &str, r: Result<()>) {
    if let Err(e) = r {
        self_report::log(level, "trace writer", format_args!("{what}: {e:#}"));
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
