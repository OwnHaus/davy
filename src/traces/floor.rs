//! The free-disk floor of spans: below it the trace writer's queue refuses
//! spans as `davy_low_disk`, so spans never fill the disk errors and logs
//! are written to. See "Disk" under "Traces" in docs/design.md.

use anyhow::{Result, bail};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// How often the trace writer reads the free space of the data volume. A
/// reading costs microseconds, and what the writer can write between two
/// readings is the margin the floor must leave.
pub const CHECK_EVERY: Duration = Duration::from_secs(1);
/// The floor on a volume small enough that 5% of it is less.
pub const MIN_FLOOR: u64 = 1024 * 1024 * 1024;

/// The free space below which spans are refused on a volume of `total`
/// bytes: 5% of it, at least [`MIN_FLOOR`].
pub fn floor(total: u64) -> u64 {
    (total / 20).max(MIN_FLOOR)
}

/// The free space spans are taken again at once they were refused: the
/// floor plus 1% of the volume, so a volume that hovers at the floor does
/// not flip on every reading.
pub fn back(total: u64) -> u64 {
    floor(total).saturating_add(total / 100)
}

/// Whether the data volume is below the floor, shared by the trace writer,
/// which reads the volume, and the queue, which refuses spans while it is.
#[derive(Clone, Debug, Default)]
pub struct Floor(Arc<AtomicBool>);

impl Floor {
    /// Whether spans are refused for want of disk now.
    pub fn low(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Takes a reading of `free` bytes on a volume of `total`. The new
    /// state when it changed.
    pub fn read(&self, free: u64, total: u64) -> Option<bool> {
        let was = self.low();
        let low = if was {
            free < back(total)
        } else {
            free < floor(total)
        };
        self.0.store(low, Ordering::Relaxed);
        (low != was).then_some(low)
    }

    /// Reads the volume that holds `dir` with `volume`, as [`Floor::read`].
    /// A volume that reports no size is a failed reading, not one that is
    /// always below the floor.
    pub fn check(&self, dir: &Path, volume: Volume) -> Result<Option<bool>> {
        let (free, total) = volume(dir)?;
        if total == 0 {
            bail!("the volume of {} reports a size of 0", dir.display());
        }
        Ok(self.read(free, total))
    }
}

/// How the trace writer reads the free and the total bytes of the volume
/// that holds a directory: [`statvfs`] in Davy, a volume of fixed size in
/// tests and benchmarks, so they run the same on a disk that is nearly full.
pub type Volume = fn(&Path) -> Result<(u64, u64)>;

/// The free and the total bytes of the volume that holds `dir`, as the
/// operating system says: free is what an unprivileged process may use.
pub fn statvfs(dir: &Path) -> Result<(u64, u64)> {
    let stats = fs4::statvfs(dir)?;
    Ok((stats.available_space(), stats.total_space()))
}

/// A volume of 1 TiB with half of it free, never below the floor.
pub fn roomy(_: &Path) -> Result<(u64, u64)> {
    Ok((1 << 39, 1 << 40))
}

#[cfg(test)]
#[path = "floor_tests.rs"]
mod tests;
