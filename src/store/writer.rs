//! The single writer: one thread applies every write to SQLite, in
//! batches, from two queues.

use super::{Job, NewIssues, Outcome, Sender, UI_QUEUE, Write, apply, latest::Latest};
use crate::{
    beat::Beat,
    retention::{MetricLock, TraceLock},
    time,
};
use anyhow::Result;
use crossbeam_channel::{Receiver, TrySendError, select_biased};
use rusqlite::{Connection, TransactionBehavior};
use std::{sync::MutexGuard, thread};
use tokio::sync::oneshot;

const QUEUE_FULL_WAIT: std::time::Duration = std::time::Duration::from_millis(50);
const BATCH: usize = 64;
/// How soon the writer tries again a change of `traces_days` or
/// `metrics_days` a retention cut held up: the writer's next tick.
const DEFERRED_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

/// Runs `batch`: every job in one transaction, but each [`Job::Usage`],
/// [`Job::LogDays`], [`Job::TraceDays`], [`Job::MetricDays`],
/// [`Job::MetricDrops`], [`Job::MetricMarks`], [`Job::Search`],
/// [`Job::Quota`], [`Job::Rules`] and [`Job::Forget`] in one of its own, so counting and search history can neither roll back
/// ingest nor be rolled back with it, and the slow checks of deleting a
/// project's row do not keep ingest uncommitted.
/// A database failure fails every job of its transaction, a problem with
/// one job only that job. `issues` counts the issues opened across batches,
/// and `beat` whether writes reach the disk.
fn write(c: &mut Connection, batch: &[Write], issues: &mut NewIssues, beat: &Beat) -> Vec<Outcome> {
    let (alone, shared): (Vec<_>, Vec<_>) = batch.iter().enumerate().partition(|(_, w)| {
        matches!(
            w.job,
            Job::Usage(_)
                | Job::LogDays(_)
                | Job::TraceDays(_)
                | Job::MetricDays(_)
                | Job::MetricDrops(_)
                | Job::MetricMarks(_)
                | Job::Search { .. }
                | Job::Quota(_)
                | Job::Rules(_)
                | Job::Forget { .. }
        )
    });
    let mut outcomes = vec![Ok(()); batch.len()];
    let jobs: Vec<&Job> = shared.iter().map(|(_, w)| &w.job).collect();
    for ((i, _), outcome) in shared.iter().zip(transaction(c, &jobs, issues, beat)) {
        outcomes[*i] = outcome;
    }
    for (i, w) in alone {
        if let Some(outcome) = transaction(c, &[&w.job], issues, beat).pop() {
            outcomes[i] = outcome;
        }
    }
    outcomes
}
/// [`write`] with the default cap on new issues, counted from none.
#[cfg(test)]
pub(crate) fn write_batch(c: &mut Connection, batch: &[Write]) -> Vec<Outcome> {
    write(c, batch, &mut NewIssues::default(), &Beat::default())
}
/// [`write`] with `issues` kept by the caller across batches.
#[cfg(test)]
pub(crate) fn write_batch_with(
    c: &mut Connection,
    batch: &[Write],
    issues: &mut NewIssues,
) -> Vec<Outcome> {
    write(c, batch, issues, &Beat::default())
}

/// Runs `jobs` in one transaction. `issues` warns of the caps it reached
/// once it is stored, and forgets them when it rolls back. `beat` hears
/// of a commit and of a failure on the disk.
fn transaction(
    c: &mut Connection,
    jobs: &[&Job],
    issues: &mut NewIssues,
    beat: &Beat,
) -> Vec<Outcome> {
    if jobs.is_empty() {
        return Vec::new();
    }
    (|| -> Result<Vec<Outcome>> {
        // IMMEDIATE takes the write lock first, waiting for a CLI that
        // writes: a batch that read first could not wait for it.
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut latest = Latest::default();
        let outcomes = jobs
            .iter()
            .map(|job| apply(&tx, job, &mut latest, issues))
            .collect::<Result<_>>()?;
        latest.keep(&tx)?;
        tx.commit()?;
        issues.stored();
        beat.wrote();
        Ok(outcomes)
    })()
    .unwrap_or_else(|e| {
        issues.rolled_back();
        if on_the_disk(&e) {
            beat.failed_write();
        }
        vec![Err(e.to_string()); jobs.len()]
    })
}

/// Whether `e` is SQLite failing to write the file, rather than refusing
/// what a job holds.
fn on_the_disk(e: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{
        CannotOpen, DatabaseCorrupt, DiskFull, NotADatabase, ReadOnly, SystemIoFailure,
    };
    e.chain()
        .filter_map(|c| c.downcast_ref::<rusqlite::Error>())
        .filter_map(rusqlite::Error::sqlite_error_code)
        .any(|code| {
            matches!(
                code,
                CannotOpen | DatabaseCorrupt | DiskFull | NotADatabase | ReadOnly | SystemIoFailure
            )
        })
}
pub struct Writer {
    /// Ingest, checks, deliveries and sweeps.
    pub sender: Sender,
    /// Jobs from people in the web UI, [`UI_QUEUE`] deep and taken first.
    pub ui: Sender,
    /// Held while a batch that changes a retention setting is written.
    pub retention: crate::retention::Lock,
    /// Held while a batch that changes `traces_days` is written, taken
    /// only when it is free.
    pub traces: TraceLock,
    /// Held while a batch that changes `metrics_days` is written, taken
    /// only when it is free.
    pub metrics: MetricLock,
    /// Ends when every sender is dropped and gives the connection back.
    pub thread: thread::JoinHandle<Connection>,
    /// Whether the thread is alive, not stuck in a batch and its writes
    /// reach the disk, for `/healthz`.
    pub beat: Beat,
}
impl Writer {
    /// A writer with the default cap on new issues.
    pub fn start(c: Connection, capacity: usize) -> Result<Self> {
        Self::start_with(c, capacity, NewIssues::default())
    }
    /// A writer on `c`, with `issues` counting the new issues. It keeps the
    /// temporary files of `c` in memory, see [`super::temp_in_memory`].
    pub fn start_with(mut c: Connection, capacity: usize, mut issues: NewIssues) -> Result<Self> {
        super::temp_in_memory(&c)?;
        let (sender, ingest) = crossbeam_channel::bounded::<Write>(capacity);
        let (ui, people) = crossbeam_channel::bounded::<Write>(UI_QUEUE);
        let retention = crate::retention::Lock::default();
        let traces = TraceLock::default();
        let metrics = MetricLock::default();
        let (settings, cuts) = (retention.clone(), Cuts(traces.clone(), metrics.clone()));
        let beat = Beat::default();
        let shared = beat.clone();
        let thread = thread::spawn(move || {
            let _gone = shared.guard();
            let mut queues = Queues::new(people, ingest);
            // Changes of `traces_days` or `metrics_days` a cut held up, with the retention
            // changes queued after them, oldest first.
            let mut deferred = Vec::new();
            let runner = Runner {
                settings: &settings,
                beat: &shared,
            };
            while let Some(batch) =
                queues.next_batch((!deferred.is_empty()).then_some(DEFERRED_RETRY))
            {
                let batch = std::mem::take(&mut deferred)
                    .into_iter()
                    .chain(batch)
                    .collect();
                // Held until the change is committed, so the trace and the
                // metric writers read either the old setting before it or
                // the new one.
                let (batch, cut) = cuts.take(batch, &mut deferred);
                runner.run(&mut c, batch, &mut issues);
                drop(cut);
            }
            // The trace and metric writers stop before this one, so this
            // waits for no cut.
            if !deferred.is_empty() {
                let _cut = (cuts.0.hold(), cuts.1.hold());
                runner.run(&mut c, deferred, &mut issues);
            }
            c
        });
        Ok(Self {
            sender,
            ui,
            retention,
            traces,
            metrics,
            thread,
            beat,
        })
    }
}

/// What the writer's thread holds across batches.
struct Runner<'a> {
    settings: &'a crate::retention::Lock,
    beat: &'a Beat,
}

impl Runner<'_> {
    /// Writes `batch` and answers each of its jobs.
    fn run(&self, c: &mut Connection, batch: Vec<Write>, issues: &mut NewIssues) {
        if batch.is_empty() {
            return;
        }
        self.beat.busy();
        // Held until the change is committed, so the log writer reads
        // either the old setting before it or the new one.
        let changes = batch.iter().any(|w| w.job.sets_retention());
        let held = changes.then(|| self.settings.hold());
        let outcomes = write(c, &batch, issues, self.beat);
        drop(held);
        for (write, outcome) in batch.into_iter().zip(outcomes) {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a closed receiver means the client hung up, and the batch is written either way"
            )]
            let _ = write.done.send(outcome);
        }
        self.beat.idle();
    }
}

/// The trace writer's lock and the metric writer's.
struct Cuts(TraceLock, MetricLock);

/// The locks [`Cuts::take`] took.
type Taken<'a> = (Option<MutexGuard<'a, ()>>, Option<MutexGuard<'a, ()>>);

impl Cuts {
    /// Takes the trace writer's lock for a batch that changes
    /// `traces_days`, and the metric writer's for one that changes
    /// `metrics_days`, without waiting. While a cut holds one, each change
    /// that needs it, and every retention change after the first of them,
    /// so the changes of a project keep their order, moves to `deferred`,
    /// and the rest of the batch goes on: error ingest never waits for a
    /// cut.
    fn take(&self, batch: Vec<Write>, deferred: &mut Vec<Write>) -> (Vec<Write>, Taken<'_>) {
        let any = |f: fn(&Job) -> bool| batch.iter().any(|w| f(&w.job));
        let traces = any(Job::sets_trace_retention)
            .then(|| self.0.try_hold())
            .flatten();
        let metrics = any(Job::sets_metric_retention)
            .then(|| self.1.try_hold())
            .flatten();
        let blocked = |job: &Job| {
            (job.sets_trace_retention() && traces.is_none())
                || (job.sets_metric_retention() && metrics.is_none())
        };
        if !batch.iter().any(|w| blocked(&w.job)) {
            return (batch, (traces, metrics));
        }
        let (mut go, mut waiting) = (Vec::new(), false);
        for w in batch {
            waiting |= blocked(&w.job);
            if waiting && w.job.sets_retention() {
                deferred.push(w);
            } else {
                go.push(w);
            }
        }
        (go, (traces, metrics))
    }
}

/// The writer's two queues. A queue whose senders are all gone is replaced by
/// one that never yields, and the writer stops when both are gone.
struct Queues {
    ui: Receiver<Write>,
    ingest: Receiver<Write>,
    open: u8,
}
impl Queues {
    fn new(ui: Receiver<Write>, ingest: Receiver<Write>) -> Self {
        Self {
            ui,
            ingest,
            open: 2,
        }
    }
    /// Up to [`BATCH`] jobs, those of people first but at most half of them
    /// while ingest waits, so people who keep writing cannot stop ingest.
    /// Waits for the first one, at most `wait` when given: none came then.
    fn next_batch(&mut self, wait: Option<std::time::Duration>) -> Option<Vec<Write>> {
        let first = loop {
            if self.open == 0 {
                return None;
            }
            let got = match wait {
                None => select_biased! {
                    recv(self.ui) -> w => w.map_err(|_gone| &mut self.ui),
                    recv(self.ingest) -> w => w.map_err(|_gone| &mut self.ingest),
                },
                Some(wait) => select_biased! {
                    recv(self.ui) -> w => w.map_err(|_gone| &mut self.ui),
                    recv(self.ingest) -> w => w.map_err(|_gone| &mut self.ingest),
                    default(wait) => return Some(Vec::new()),
                },
            };
            match got {
                Ok(w) => break w,
                Err(gone) => {
                    *gone = crossbeam_channel::never();
                    self.open -= 1;
                }
            }
        };
        let mut batch = vec![first];
        batch.extend(self.ui.try_iter().take(BATCH / 2 - 1));
        let room = BATCH - batch.len();
        batch.extend(self.ingest.try_iter().take(room));
        let room = BATCH - batch.len();
        batch.extend(self.ui.try_iter().take(room));
        Some(batch)
    }
}
/// Why the writer did not apply a job given to [`submit`].
#[derive(Debug)]
pub enum Refused {
    Full,
    Stopped,
    Failed(String),
}
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => f.write_str("the writer is busy, try again"),
            Self::Stopped => f.write_str("the writer stopped"),
            Self::Failed(e) => f.write_str(e),
        }
    }
}
/// Queues `job` and waits until the writer has applied it. A full queue is
/// refused at once, so a caller can answer `429`.
pub async fn submit(sender: &Sender, job: Job) -> std::result::Result<(), Refused> {
    queue(sender, job)?.applied().await
}
/// Queues `job` without waiting, so a caller can act on a queued job even
/// when its own future is dropped before the writer applies it. A full
/// queue is refused at once.
pub fn queue(sender: &Sender, job: Job) -> std::result::Result<Queued, Refused> {
    let (done, outcome) = oneshot::channel();
    sender.try_send(Write { job, done }).map_err(|e| match e {
        TrySendError::Full(_) => Refused::Full,
        TrySendError::Disconnected(_) => Refused::Stopped,
    })?;
    Ok(Queued(outcome))
}
/// A job [`queue`] queued.
pub struct Queued(oneshot::Receiver<Outcome>);
impl Queued {
    /// Waits until the writer has applied the job.
    pub async fn applied(self) -> std::result::Result<(), Refused> {
        self.0
            .await
            .map_err(|_closed| Refused::Stopped)?
            .map_err(Refused::Failed)
    }
    /// Like [`Queued::applied`], for a thread outside the async runtime.
    pub fn applied_blocking(self) -> std::result::Result<(), Refused> {
        self.0
            .blocking_recv()
            .map_err(|_closed| Refused::Stopped)?
            .map_err(Refused::Failed)
    }
}
/// Queues `job` and waits until the writer has applied it. A full queue is
/// tried again every 50 ms. Returns without waiting when the writer is gone.
pub async fn queue_and_wait(sender: &Sender, mut job: Job) {
    loop {
        let (done, applied) = oneshot::channel();
        match sender.try_send(Write { job, done }) {
            Ok(()) => {
                drop(applied.await);
                return;
            }
            Err(TrySendError::Full(write)) => {
                job = write.job;
                tokio::time::sleep(QUEUE_FULL_WAIT).await;
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
    }
}

/// Queues a [`Job::Sweep`] and a [`Job::Forget`] every `period`, the first
/// ones at once. A full queue skips a tick. The task ends when the writer
/// stops.
pub async fn sweep_every(
    sender: Sender,
    period: std::time::Duration,
    error_days: crate::retention::ErrorDays,
) {
    let mut ticks = tokio::time::interval(period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        let at = time::now_ms();
        for job in [Job::Sweep { at, error_days }, Job::Forget { at }] {
            let (done, _) = oneshot::channel();
            if let Err(TrySendError::Disconnected(_)) = sender.try_send(Write { job, done }) {
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
