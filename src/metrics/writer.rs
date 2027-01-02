//! The metric writer thread: it takes batches of points from the metric
//! queue into the accumulators of [`minutes::State`], writes and commits
//! the minutes that closed every [`TICK_EVERY`], and reads the free space
//! of the data volume every second, refusing points below a floor above
//! the span floor. See "Writer and memory" under "Metrics" in
//! docs/design.md.

use super::{
    HashKey,
    cumulative::Batch,
    minutes::{Limits, Refusals, State},
    retention::Retention,
};
use crate::{
    backup::pause::{Gate, METRIC_WRITER},
    beat::Beat,
    logs::LogLevel,
    logs::store::{RETENTION_BUDGET, RETENTION_EVERY, RETENTION_RETRY},
    queue::{Inbox, Queue, QueueError, Weighed},
    self_report,
    text::size,
    traces::store::floor::{self, CHECK_EVERY, Volume},
};
use anyhow::Result;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// The points the queue holds at most.
pub const QUEUE_POINTS: usize = 50_000;
/// The bytes the queue holds at most.
pub const QUEUE_BYTES: usize = 32 << 20;
/// How often the writer writes the minutes that closed and commits.
pub const TICK_EVERY: Duration = Duration::from_secs(10);

/// Davy's clock as metrics read it, unix nanoseconds.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The metric directory's name in the data directory.
pub const DIR: &str = "metrics";

/// The metric directory of the data directory `data`.
pub fn dir(data: &Path) -> PathBuf {
    data.join(DIR)
}

impl Weighed for Batch {
    fn rows(&self) -> usize {
        self.points.len()
    }

    fn heap(&self) -> usize {
        let points: usize = self
            .points
            .iter()
            .map(|p| size_of_val(p) + super::point::heap(p))
            .sum();
        points + self.noisy.len() * size_of::<usize>()
    }
}

/// Why the metric queue refused a batch.
#[derive(Debug, PartialEq, Eq)]
pub enum MetricQueueError {
    /// The data volume is below the metric floor: `davy_low_disk`.
    LowDisk,
    /// The queue has no room for the batch now: `davy_busy`.
    Full,
    /// The batch is larger than the whole queue and never fits.
    TooLarge,
    Stopped,
}

impl From<QueueError> for MetricQueueError {
    fn from(e: QueueError) -> Self {
        match e {
            QueueError::Full => Self::Full,
            QueueError::TooLarge => Self::TooLarge,
            QueueError::Stopped => Self::Stopped,
        }
    }
}

/// The free space below which metrics are refused on a volume of `total`
/// bytes: the span floor's level of return, so metrics go first.
pub fn stop_below(total: u64) -> u64 {
    floor::back(total)
}

/// The free space metrics are taken again at: 1% of the volume above
/// [`stop_below`].
pub fn resume_at(total: u64) -> u64 {
    stop_below(total).saturating_add(total / 100)
}

/// Whether the data volume is below the metric floor, shared by the
/// writer, which reads the volume, and the queue, which refuses points
/// while it is.
#[derive(Clone, Debug, Default)]
pub struct Floor(Arc<FloorState>);

#[derive(Debug, Default)]
struct FloorState {
    low: AtomicBool,
    total: AtomicU64,
}

impl Floor {
    pub fn low(&self) -> bool {
        self.0.low.load(Ordering::Relaxed)
    }

    /// Why metrics are refused for want of disk, for the answer a client
    /// reads.
    pub fn refusal(&self) -> String {
        match self.0.total.load(Ordering::Relaxed) {
            0 => "free disk space on the data volume is below the metric floor".to_owned(),
            total => format!(
                "free disk space on the data volume fell below the metric floor of {}; metrics are refused until {} is free",
                size(stop_below(total)),
                size(resume_at(total)),
            ),
        }
    }

    /// Takes a reading of `free` bytes on a volume of `total`. The new
    /// state when it changed.
    pub fn read(&self, free: u64, total: u64) -> Option<bool> {
        let was = self.low();
        let low = if was {
            free < resume_at(total)
        } else {
            free < stop_below(total)
        };
        self.0.total.store(total, Ordering::Relaxed);
        self.0.low.store(low, Ordering::Relaxed);
        (low != was).then_some(low)
    }
}

/// The ingest side of the metric queue, which also refuses points while
/// the data volume is below the metric floor.
#[derive(Clone)]
pub struct MetricQueue {
    queue: Queue<Batch>,
    floor: Floor,
}

impl MetricQueue {
    pub fn bounded(points: usize, bytes: usize, floor: Floor) -> (Self, Inbox<Batch>) {
        let (queue, inbox) = Queue::bounded(points, bytes);
        (Self { queue, floor }, inbox)
    }

    pub fn floor(&self) -> &Floor {
        &self.floor
    }

    pub fn push(&self, batch: Batch) -> Result<(), MetricQueueError> {
        if self.floor.low() {
            return Err(MetricQueueError::LowDisk);
        }
        Ok(self.queue.push(batch)?)
    }
}

/// When the server began serving, unix nanoseconds, told to the writer:
/// no minute before it gets the server's mark, as no request could come.
#[derive(Clone, Debug)]
pub struct Serving(Arc<AtomicI64>);

impl Default for Serving {
    fn default() -> Self {
        Self(Arc::new(AtomicI64::new(NOT_SERVING)))
    }
}

const NOT_SERVING: i64 = i64::MIN;

impl Serving {
    /// The server serves from `now`, unix nanoseconds.
    pub fn since(&self, now: i64) {
        self.0.store(now, Ordering::Relaxed);
    }

    fn get(&self) -> Option<i64> {
        Some(self.0.load(Ordering::Relaxed)).filter(|at| *at != NOT_SERVING)
    }
}

pub struct MetricWriter {
    /// Where ingest queues points. Dropping every clone stops the thread.
    pub queue: MetricQueue,
    /// Where the server says it began serving.
    pub serving: Serving,
    /// Whether the last commit of a clean stop landed, so the stream state
    /// may be saved.
    pub thread: thread::JoinHandle<bool>,
    pub beat: Beat,
}

impl MetricWriter {
    /// Starts the writer of the metric directory `root`, whose series and
    /// bounds hashes use `key`. What was left unbuilt by a kill is built
    /// and committed before this returns.
    pub fn start(root: PathBuf, key: HashKey, refusals: Refusals) -> Result<Self> {
        Self::start_on(
            root,
            key,
            refusals,
            floor::statvfs,
            Arc::new(crate::time::now_ns),
        )
    }

    /// A writer that reads the free space with `volume` and the time with
    /// `clock`, with no retention.
    pub fn start_on(
        root: PathBuf,
        key: HashKey,
        refusals: Refusals,
        volume: Volume,
        clock: Clock,
    ) -> Result<Self> {
        Self::spawn(root, key, refusals, (volume, clock), None)
    }

    /// [`MetricWriter::start_on`], running a pass of `retention`, when
    /// there is one, every [`RETENTION_EVERY`].
    pub fn spawn(
        root: PathBuf,
        key: HashKey,
        refusals: Refusals,
        (volume, clock): (Volume, Clock),
        retention: Option<Retention>,
    ) -> Result<Self> {
        std::fs::create_dir_all(&root)?;
        let floor = Floor::default();
        check_floor(&floor, volume, &root);
        // Entered and checked before the state reads a file, as the trace
        // writer's gate, so a backup that follows the start finds this
        // writer, and one already pausing it is waited for.
        let gate = gate(&root);
        let mut state = State::start(&root, key, Limits::default(), clock())?;
        state.not_serving();
        state.taking(!floor.low(), clock());
        let serving = Serving::default();
        let told = serving.clone();
        let (queue, inbox) = MetricQueue::bounded(QUEUE_POINTS, QUEUE_BYTES, floor.clone());
        let beat = Beat::default();
        let shared = beat.clone();
        let thread = thread::spawn(move || {
            let _gone = shared.guard();
            let _told = Told;
            let turn = Turn {
                inbox: &inbox,
                refusals: &refusals,
                floor: (&floor, volume, &root),
                clock: &clock,
                beat: &shared,
                serving: &told,
            };
            turn.run(state, retention, gate)
        });
        Ok(Self {
            queue,
            serving,
            thread,
            beat,
        })
    }
}

/// What the writer's loop reads.
struct Turn<'a> {
    inbox: &'a Inbox<Batch>,
    refusals: &'a Refusals,
    floor: (&'a Floor, Volume, &'a Path),
    clock: &'a Clock,
    beat: &'a Beat,
    serving: &'a Serving,
}

impl Turn<'_> {
    /// Until the queue closes: reads the free space, takes batches, and
    /// writes what closed, pausing for a backup between turns at `gate`,
    /// which the start checked first. Then stops cleanly, and says
    /// whether its last commit landed.
    fn run(&self, mut state: State, mut retention: Option<Retention>, gate: Option<Gate>) -> bool {
        let mut gate = gate;
        let mut check = || {
            if let Some(gate) = &mut gate {
                report(LogLevel::Warn, "backup pause", gate.check());
            }
        };
        let (floor, volume, root) = self.floor;
        let mut schedule = Schedule::new();
        let mut next_tick = Instant::now() + TICK_EVERY;
        let mut next_floor = Instant::now() + CHECK_EVERY;
        let mut serving = None;
        loop {
            self.beat.busy();
            if serving.is_none() {
                serving = self.serving.get();
                if let Some(at) = serving {
                    state.serving(at);
                }
            }
            if Instant::now() >= next_floor {
                check_floor(floor, volume, root);
                state.taking(!floor.low(), (self.clock)());
                next_floor = Instant::now() + CHECK_EVERY;
            }
            self.beat.idle();
            let wait = next_tick.min(next_floor);
            let got = self
                .inbox
                .recv_timeout(wait.saturating_duration_since(Instant::now()));
            self.beat.busy();
            match got {
                Ok((batch, _held)) => {
                    let added = state.add_on(&batch, &**self.clock);
                    self.wrote(added, "write");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if Instant::now() >= next_tick {
                let ticked = state.tick_on(self.refusals, &**self.clock);
                self.wrote(ticked, "commit");
                next_tick = Instant::now() + TICK_EVERY;
                if let Some(retention) = &mut retention {
                    schedule.tick(retention, root, (self.clock)());
                    let cold = retention.cold_tick(&mut state, root, (self.clock)());
                    report(LogLevel::Warn, "cold tier", cold);
                }
            }
            check();
        }
        if let Some(retention) = &mut retention {
            retention.stop_cold(root);
        }
        let stopped = state.stop(self.refusals, (self.clock)());
        let clean = stopped.is_ok();
        self.wrote(stopped, "shutdown");
        clean
    }

    fn wrote(&self, r: Result<()>, what: &str) {
        match &r {
            Ok(()) => self.beat.wrote(),
            Err(_) => self.beat.failed_write(),
        }
        report(LogLevel::Error, what, r);
    }
}

/// The backup gate of the metric directory `root`. A gate that cannot be
/// opened is reported, and the writer runs without one: a backup then
/// links the metrics while they may change. Checked once at once, so a
/// backup already pausing the directory is waited for.
pub(super) fn gate(root: &Path) -> Option<Gate> {
    match Gate::open(root, METRIC_WRITER) {
        Ok(mut gate) => {
            report(LogLevel::Warn, "backup pause", gate.check());
            Some(gate)
        }
        Err(e) => {
            report(LogLevel::Warn, "backup pause", Err(e));
            None
        }
    }
}

/// When retention runs next, and how long it waits after a failure.
pub(super) struct Schedule {
    next: Instant,
    retry: Duration,
}

impl Schedule {
    /// A schedule whose first pass is due now.
    pub(super) fn new() -> Self {
        Self {
            next: Instant::now(),
            retry: RETENTION_RETRY,
        }
    }

    /// Runs a pass of `retention` over `root` at `now` when one is due,
    /// at a tick, so no minute is being written. A clean pass vouches for
    /// the projects removed before it.
    pub(super) fn tick(&mut self, retention: &mut Retention, root: &Path, now: i64) {
        if Instant::now() < self.next {
            return;
        }
        let pass = retention.pass(root, now, RETENTION_BUDGET);
        // A pass cut short by its budget, or by a day that failed, goes
        // on soon; one that could not read the settings backs off.
        let wait = if let Ok(clean) = &pass {
            self.retry = RETENTION_RETRY;
            if *clean {
                RETENTION_EVERY
            } else {
                RETENTION_RETRY
            }
        } else {
            let wait = self.retry;
            self.retry = (self.retry * 2).min(RETENTION_EVERY);
            wait
        };
        self.next = Instant::now() + wait;
        match pass {
            Ok(true) => retention.vouch(now),
            Ok(false) => {}
            Err(e) => report(LogLevel::Warn, "retention", Err(e)),
        }
    }
}

/// Says so when the metric writer's thread ends in a panic, besides
/// `/healthz`.
struct Told;

impl Drop for Told {
    fn drop(&mut self) {
        if thread::panicking() {
            self_report::error(
                "metric writer",
                "stopped by a panic: metrics are refused until davy serve restarts",
            );
        }
    }
}

/// Reads the free space of the metric directory's volume and says when
/// metrics start or stop being refused for it. A reading that fails
/// leaves the floor as it was.
fn check_floor(floor: &Floor, volume: Volume, root: &Path) {
    let reading = volume(root).and_then(|(free, total)| {
        anyhow::ensure!(
            total > 0,
            "the volume of {} reports a size of 0",
            root.display()
        );
        Ok(floor.read(free, total))
    });
    match reading {
        Ok(Some(true)) => self_report::warn("metric writer", floor.refusal()),
        Ok(Some(false)) => self_report::info(
            "metric writer",
            "free disk space is back: metrics are taken again",
        ),
        Ok(None) => {}
        Err(e) => report(LogLevel::Warn, "free disk", Err(e)),
    }
}

/// Reports a failure of the metric writer to Davy's own project.
pub fn report(level: LogLevel, what: &str, r: Result<()>) {
    if let Err(e) = r {
        self_report::log(level, "metric writer", format_args!("{what}: {e:#}"));
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
