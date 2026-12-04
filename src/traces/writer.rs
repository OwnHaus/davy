//! The trace writer thread: it takes batches of spans from the trace
//! queue, writes each span to the day of its end, commits every second and
//! reads the free space of the data volume every second.

use super::{
    COMMIT_EVERY, QUEUE_BYTES, QUEUE_SPANS, State,
    floor::{self, CHECK_EVERY, Floor, MIN_FLOOR, Volume},
};
use crate::{
    logs::LogLevel,
    queue::{Inbox, Queue, QueueError},
    self_report,
    traces::Batch,
};
use anyhow::Result;
use std::{path::PathBuf, sync::mpsc, thread, time::Instant};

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
    pub queue: TraceQueue,
    pub thread: thread::JoinHandle<()>,
    /// Whether the thread is alive and not stuck, for `/healthz`.
    pub beat: crate::beat::Beat,
}

impl TraceWriter {
    /// Starts the writer of the day indexes in `root`, the trace directory
    /// of a data directory ([`super::dir`]).
    pub fn start(root: PathBuf) -> Result<Self> {
        Self::start_on(root, floor::statvfs)
    }

    /// [`TraceWriter::start`], reading the free space with `volume`.
    pub fn start_on(root: PathBuf, volume: Volume) -> Result<Self> {
        std::fs::create_dir_all(&root)?;
        let floor = Floor::default();
        // Read before the queue is handed out, so a volume already below
        // the floor refuses the first spans too.
        check_floor(&floor, volume, &root);
        let (queue, inbox) = TraceQueue::bounded(QUEUE_SPANS, QUEUE_BYTES, floor.clone());
        let state = State::new(root);
        let beat = crate::beat::Beat::default();
        let shared = beat.clone();
        let thread = thread::spawn(move || {
            let _gone = shared.guard();
            run(state, &inbox, (&floor, volume), &shared);
        });
        Ok(Self {
            queue,
            thread,
            beat,
        })
    }
}

/// The writer's loop, on its own thread: until the queue closes it reads
/// the free space, takes batches and commits.
fn run(
    mut state: State,
    inbox: &SpanInbox,
    (floor, volume): (&Floor, Volume),
    beat: &crate::beat::Beat,
) {
    let mut next_commit = Instant::now() + COMMIT_EVERY;
    let mut next_floor = Instant::now() + CHECK_EVERY;
    loop {
        beat.busy();
        if Instant::now() >= next_floor {
            check_floor(floor, volume, state.root());
            next_floor = Instant::now() + CHECK_EVERY;
        }
        let wait = next_commit
            .min(next_floor)
            .saturating_duration_since(Instant::now());
        beat.idle();
        let got = inbox.recv_timeout(wait);
        beat.busy();
        match got {
            Ok((batch, _held)) => report(LogLevel::Error, "write", state.add(batch.spans)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        if now >= next_commit {
            report(LogLevel::Error, "commit", state.commit());
            report(LogLevel::Warn, "close idle", state.close_idle());
            next_commit = now + COMMIT_EVERY;
        }
    }
    report(LogLevel::Error, "shutdown", state.close_all());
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
