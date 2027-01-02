//! Cold span files: closed span days past `--hot-days` kept as compressed
//! files, one per day and project, as the log cold tier keeps logs. See
//! "Cold span files" in docs/design.md.

#[path = "cold_block.rs"]
mod block;
#[path = "cold_bloom.rs"]
pub(crate) mod bloom;
#[path = "cold_convert.rs"]
mod convert;
#[path = "cold_file.rs"]
pub(crate) mod file;
#[path = "cold_format.rs"]
pub(crate) mod format;
#[path = "cold_read.rs"]
pub(super) mod read;
#[path = "cold_retention.rs"]
mod retention;
#[path = "cold_settle.rs"]
mod settle;
#[path = "cold_turn.rs"]
pub(super) mod turn;
pub(crate) use block::{Columns, Texts};
pub(crate) use file::SpanFile;
pub(super) use turn::Cold;

use crate::logs::store::cold::{Kind, Verified, source::Seg, verify_with};

/// Checks every cold span file under the trace directory `root`, each
/// block's header and checksums and each stub's footer, as
/// [`crate::logs::store::cold::verify`] checks cold log files.
pub fn verify(root: &std::path::Path) -> anyhow::Result<Verified> {
    verify_with::<SpanFile<Seg>>(root, Kind::Spans)
}

#[cfg(test)]
#[path = "cold_tags_tests.rs"]
mod tags_tests;

#[doc(hidden)]
#[path = "cold_bench.rs"]
pub mod bench;

/// Turns `n` test spans of projects 1 and 2 on `day` cold under the trace
/// directory `root`, for tests outside the store.
#[cfg(test)]
pub(crate) fn cold_day(
    root: &std::path::Path,
    day: jiff::civil::Date,
    n: u8,
) -> anyhow::Result<()> {
    let mut state = super::State::new(root.to_owned());
    state.add((0..n).map(|i| turn::tests::nth(day, i)).collect())?;
    state.commit()?;
    state.turn_cold(day, &mut turn::tests::retention(root))?;
    state.close_all()
}
