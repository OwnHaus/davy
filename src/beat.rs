//! Whether a worker thread is alive, not stuck in one turn of its loop
//! and still able to write, for `/healthz`. The thread writes atomics as
//! it starts and ends a turn and as a write lands or fails; the endpoint
//! reads them without waiting for the thread.

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Waiting for work: healthy however long it waits.
const IDLE: u64 = 0;
/// The thread ended.
const GONE: u64 = u64::MAX;

/// A turn longer than this is stuck. A backup holds the log writer for up
/// to 30 s (`backup::pause::WRITER_WAIT`) and a commit of a large day
/// takes seconds, so this is well past busy.
pub const STUCK: Duration = Duration::from_secs(120);

/// Writes that failed on the disk in a row before the thread counts as
/// failing: one can be a passing fault, three in a row a disk that is
/// full, gone or read-only.
pub const FAILED_WRITES: u32 = 3;

/// What a thread is doing, shared with whoever asks.
#[derive(Clone, Debug, Default)]
pub struct Beat(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    /// [`IDLE`], [`GONE`] or when the current turn started, see [`now`].
    turn: AtomicU64,
    /// Writes that failed on the disk since the last one that landed.
    failed: AtomicU32,
}

/// What [`Beat::state`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    /// In a turn, for this long.
    Busy(Duration),
    /// Alive, but its last [`FAILED_WRITES`] writes failed on the disk.
    Failing,
    Gone,
}

impl State {
    /// Whether the thread is alive, writes and has been in its turn for
    /// less than [`STUCK`].
    #[must_use]
    pub fn healthy(self) -> bool {
        match self {
            Self::Idle => true,
            Self::Busy(d) => d < STUCK,
            Self::Failing | Self::Gone => false,
        }
    }
}

/// Milliseconds since the first call, plus a day, so a turn never reads
/// as [`IDLE`] and a test can start one in the past. Monotonic: a clock set
/// back cannot make a turn look stuck.
fn now() -> u64 {
    const DAY_MS: u64 = 86_400_000;
    static START: OnceLock<Instant> = OnceLock::new();
    let since = START.get_or_init(Instant::now).elapsed().as_millis();
    u64::try_from(since).unwrap_or(GONE - DAY_MS - 1) + DAY_MS
}

impl Beat {
    /// A turn starts now.
    pub fn busy(&self) {
        self.0.turn.store(now(), Ordering::Relaxed);
    }

    /// The thread waits for work.
    pub fn idle(&self) {
        self.0.turn.store(IDLE, Ordering::Relaxed);
    }

    /// A write landed on the disk.
    pub fn wrote(&self) {
        self.0.failed.store(0, Ordering::Relaxed);
    }

    /// A write failed on the disk: full, gone, read-only or corrupt. A
    /// write refused for what it holds is no sign of the disk and is not
    /// counted.
    pub fn failed_write(&self) {
        self.0.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// Marks the thread gone when the guard drops, which it does when the
    /// thread's closure returns or unwinds.
    #[must_use]
    pub fn guard(&self) -> Guard {
        Guard(self.clone())
    }

    #[must_use]
    pub fn state(&self) -> State {
        let turn = self.0.turn.load(Ordering::Relaxed);
        if turn == GONE {
            return State::Gone;
        }
        if self.0.failed.load(Ordering::Relaxed) >= FAILED_WRITES {
            return State::Failing;
        }
        match turn {
            IDLE => State::Idle,
            since => State::Busy(Duration::from_millis(now().saturating_sub(since))),
        }
    }

    /// A beat whose turn started `ago`, for tests.
    #[cfg(test)]
    pub fn busy_for(&self, ago: Duration) {
        let ago = u64::try_from(ago.as_millis()).unwrap_or(u64::MAX);
        self.0
            .turn
            .store(now().saturating_sub(ago).max(1), Ordering::Relaxed);
    }
}

/// Marks its beat gone on drop, see [`Beat::guard`].
pub struct Guard(Beat);

impl Drop for Guard {
    fn drop(&mut self) {
        (self.0).0.turn.store(GONE, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_beat_is_idle_busy_and_gone() {
        let beat = Beat::default();
        assert_eq!(beat.state(), State::Idle);
        beat.busy();
        assert!(matches!(beat.state(), State::Busy(d) if d < STUCK));
        assert!(beat.state().healthy());
        beat.idle();
        assert!(beat.state().healthy());
        beat.busy_for(STUCK);
        assert!(!beat.state().healthy());
        drop(beat.guard());
        assert_eq!(beat.state(), State::Gone);
        assert!(!beat.state().healthy());
    }

    #[test]
    fn three_writes_failed_in_a_row_are_failing_until_one_lands() {
        let beat = Beat::default();
        for _ in 1..FAILED_WRITES {
            beat.failed_write();
        }
        assert!(beat.state().healthy(), "a passing fault");
        beat.failed_write();
        assert_eq!(beat.state(), State::Failing);
        assert!(!beat.state().healthy());
        beat.wrote();
        assert_eq!(beat.state(), State::Idle);
    }

    #[test]
    fn a_thread_that_panics_leaves_its_beat_gone() {
        let beat = Beat::default();
        let shared = beat.clone();
        let thread = std::thread::spawn(move || {
            let _guard = shared.guard();
            shared.busy();
            std::panic::resume_unwind(Box::new("a writer that panics"));
        });
        assert!(thread.join().is_err());
        assert_eq!(beat.state(), State::Gone);
    }
}
