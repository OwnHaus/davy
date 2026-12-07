//! The free-disk floor of spans: below it the trace writer's queue refuses
//! spans as `davy_low_disk`, so spans never fill the disk errors and logs
//! are written to. See "Disk" under "Traces" in docs/design.md.

use crate::text::size;
use anyhow::{Result, bail};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

/// How often the trace writer reads the free space of the data volume. A
/// reading costs microseconds, and what the writer can write between two
/// readings is the margin the floor must leave.
pub const CHECK_EVERY: Duration = Duration::from_secs(1);
const GIB: u64 = 1024 * 1024 * 1024;
/// The floor on a volume small enough that 5% of it is less.
pub const MIN_FLOOR: u64 = GIB;
/// The floor on a volume large enough that 5% of it is more. It only has
/// to cover what still lands once spans are refused ("Disk" under
/// "Traces" in docs/design.md), which does not grow with the volume.
pub const MAX_FLOOR: u64 = 10 * GIB;
/// The most free space above the floor spans wait for once refused.
pub const MAX_MARGIN: u64 = 2 * GIB;

/// The free space below which spans are refused on a volume of `total`
/// bytes: 5% of it, at least [`MIN_FLOOR`] and at most [`MAX_FLOOR`].
pub fn floor(total: u64) -> u64 {
    (total / 20).clamp(MIN_FLOOR, MAX_FLOOR)
}

/// The free space spans are taken again at once they were refused: the
/// floor plus 1% of the volume, at most [`MAX_MARGIN`], so a volume that
/// hovers at the floor does not flip on every reading.
pub fn back(total: u64) -> u64 {
    floor(total).saturating_add((total / 100).min(MAX_MARGIN))
}

/// Whether the data volume is below the floor, shared by the trace writer,
/// which reads the volume, and the queue, which refuses spans while it is.
#[derive(Clone, Debug, Default)]
pub struct Floor(Arc<State>);

#[derive(Debug, Default)]
struct State {
    low: AtomicBool,
    /// The size of the volume at the last reading, 0 before the first.
    total: AtomicU64,
}

impl Floor {
    /// Whether spans are refused for want of disk now.
    pub fn low(&self) -> bool {
        self.0.low.load(Ordering::Relaxed)
    }

    /// Why spans are refused for want of disk, with the floor and the free
    /// space they are taken again at, for the answer a client reads.
    pub fn refusal(&self) -> String {
        match self.0.total.load(Ordering::Relaxed) {
            0 => "free disk space on the data volume is below the span floor".to_owned(),
            total => format!(
                "free disk space on the data volume fell below the span floor of {}; spans are refused until {} is free",
                size(floor(total)),
                size(back(total)),
            ),
        }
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
        self.0.total.store(total, Ordering::Relaxed);
        self.0.low.store(low, Ordering::Relaxed);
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
