//! Cold metric files: closed metric days past `--hot-days` kept as
//! `DAVYMTRC` files, in each segment one `<project>.dmh` with hour rows,
//! series and bounds and one `<project>.dmm` with minute rows and marks,
//! so minute detail goes by deleting a file. Hour files live under
//! `data/metrics/cold`, minute files under `data/metrics/minutes/cold`,
//! each root with its own uploads, stubs and tombstones. See "Retention,
//! cold tier, backup and removal" under "Metrics" in docs/design.md.

#[path = "cold_convert.rs"]
pub(crate) mod convert;
#[path = "cold_file.rs"]
pub(crate) mod file;
#[path = "cold_format.rs"]
pub(crate) mod format;
#[path = "cold_read.rs"]
pub mod read;
pub(crate) use file::MetricFile;

use std::path::{Path, PathBuf};

use crate::logs::store::cold::{Kind, Verified, source::Seg, verify_with};

/// The directory under the metric directory `root` whose `cold` holds the
/// minute files.
pub const MINUTES_DIR: &str = "minutes";

/// The root of the minute files' cold tree under the metric directory
/// `root`.
pub fn minutes_root(root: &Path) -> PathBuf {
    root.join(MINUTES_DIR)
}

/// Checks every cold metric file under the metric directory `root`, hour
/// files and minute files, as [`crate::logs::store::cold::verify`] checks
/// cold log files.
pub fn verify(root: &Path) -> anyhow::Result<(Verified, Verified)> {
    Ok((
        verify_with::<MetricFile<Seg>>(root, Kind::MetricHours)?,
        verify_with::<MetricFile<Seg>>(&minutes_root(root), Kind::MetricMinutes)?,
    ))
}
