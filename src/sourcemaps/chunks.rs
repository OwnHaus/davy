//! Chunks of uploads that never assembled, and the sweep that removes them.

use super::{ChunkId, Store};
use std::{
    fs, io,
    os::unix::fs::OpenOptionsExt as _,
    sync::TryLockError,
    time::{Duration, Instant, SystemTime},
};

/// How long a chunk waits for the assemble that joins it. `sentry-cli`
/// uploads the missing chunks of a bundle and assembles within seconds.
pub const CHUNK_AGE: Duration = Duration::from_hours(1);

/// How often chunk uploads sweep. One `sentry-cli` upload sends a request
/// per four chunks, and a sweep reads the whole directory.
pub const SWEEP_EVERY: Duration = Duration::from_mins(1);

/// When chunk uploads last swept, and how that sweep failed, so a failure
/// that stays is warned of once.
#[derive(Default)]
pub(super) struct Sweeping {
    last: Option<Instant>,
    /// Whether listing the directory failed, and the error's kind.
    failing: Option<(bool, io::ErrorKind)>,
}

/// What one sweep did.
#[derive(Debug, Default)]
pub struct Swept {
    /// The sweep did not run, as a chunk was written or joined.
    pub skipped: bool,
    pub removed: usize,
    /// Old chunks it could not read or remove, which wait for the next
    /// sweep.
    pub failed: usize,
    /// The first of those failures, so the caller reports a sweep once.
    pub error: Option<io::Error>,
}

impl Swept {
    fn fail(&mut self, e: io::Error) {
        self.failed += 1;
        self.error.get_or_insert(e);
    }
}

impl Store {
    /// Removes the regular files in the chunk directory last written or
    /// named by an assemble more than [`CHUNK_AGE`] before `now`. Does
    /// nothing while a chunk is written or an assemble reads chunks. A
    /// symlink, a directory or any other entry that is not a regular file
    /// stays, so nothing outside the directory goes. An entry it cannot
    /// read or remove leaves the others to go: the error is only a
    /// directory it could not list.
    pub fn sweep_chunks(&self, now: SystemTime) -> io::Result<Swept> {
        let _alone = match self.chunks_in_use.try_write() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Ok(Swept {
                    skipped: true,
                    ..Swept::default()
                });
            }
        };
        let entries = match fs::read_dir(&self.chunks) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Swept::default()),
            Err(e) => return Err(e),
        };
        let mut swept = Swept::default();
        for entry in entries {
            // `DirEntry::metadata` reads the entry itself, not where a
            // symlink points.
            let found = entry.and_then(|entry| {
                let meta = entry.metadata()?;
                let old = now
                    .duration_since(meta.modified()?)
                    .is_ok_and(|age| age > CHUNK_AGE);
                Ok((old && meta.file_type().is_file()).then(|| entry.path()))
            });
            let removed = match found {
                Ok(Some(path)) => fs::remove_file(path),
                Ok(None) => continue,
                Err(e) => Err(e),
            };
            match removed {
                Ok(()) => swept.removed += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => swept.fail(e),
            }
        }
        Ok(swept)
    }

    /// Sweeps as a chunk upload at `at` does: unless another upload sweeps,
    /// or one did less than [`SWEEP_EVERY`] before. Returns what to warn
    /// of: a failure, once until it changes or a sweep goes through.
    pub fn sweep_due(&self, now: SystemTime, at: Instant) -> Option<String> {
        let mut sweeping = match self.sweeping.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        if sweeping
            .last
            .is_some_and(|last| at.saturating_duration_since(last) < SWEEP_EVERY)
        {
            return None;
        }
        let (failing, warning) = match self.sweep_chunks(now) {
            Ok(swept) if swept.skipped => return None,
            Ok(Swept {
                failed,
                error: Some(e),
                ..
            }) => (
                (false, e.kind()),
                format!("{failed} old chunks not removed, the first: {e}"),
            ),
            Ok(_) => {
                *sweeping = Sweeping {
                    last: Some(at),
                    failing: None,
                };
                return None;
            }
            Err(e) => ((true, e.kind()), format!("old chunks not removed: {e}")),
        };
        sweeping.last = Some(at);
        (sweeping.failing.replace(failing) != Some(failing)).then_some(warning)
    }

    /// Starts the hour of the chunk `id` anew. False when it is not there
    /// or is not a regular file: a symlink is not followed, so what it
    /// points to keeps its time, and a FIFO opens without waiting for a
    /// reader. The upload of the missing chunk replaces either. The type is
    /// read from the file opened, so nothing can swap the entry in between.
    pub(super) fn touch(&self, id: &ChunkId) -> io::Result<bool> {
        let opened = fs::File::options()
            .write(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(self.chunks.join(&id.0));
        let file = match opened {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            // A symlink (ELOOP), a FIFO without a reader (ENXIO) or a
            // directory (EISDIR).
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(nix::libc::ELOOP | nix::libc::ENXIO | nix::libc::EISDIR)
                ) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        if !file.metadata()?.is_file() {
            return Ok(false);
        }
        file.set_modified(SystemTime::now()).map(|()| true)
    }
}
