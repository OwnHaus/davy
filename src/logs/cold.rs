//! The cold tier: days past `--hot-days` kept as compressed files, one
//! per day and project, searched by the same queries as the day indexes.
//! See "Cold tier" in docs/design.md.

#[path = "cold_block.rs"]
mod block;
#[path = "cold_convert.rs"]
mod convert;
#[path = "cold_file.rs"]
pub(crate) mod file;
#[path = "cold_format.rs"]
pub(crate) mod format;
#[path = "cold_layout.rs"]
pub(crate) mod layout;
#[path = "cold_marker.rs"]
mod marker;
#[path = "cold_probe.rs"]
pub mod probe;
#[path = "cold_query.rs"]
pub(crate) mod query;
#[path = "cold_remote.rs"]
pub mod remote;
#[path = "cold_retention.rs"]
mod retention;
#[path = "cold_settle.rs"]
pub(crate) mod settle;
#[path = "cold_source.rs"]
pub(crate) mod source;
#[path = "cold_stub.rs"]
pub(crate) mod stub;
#[path = "cold_turn.rs"]
pub(crate) mod turn;
#[path = "cold_upload.rs"]
pub(crate) mod upload;
pub(super) use turn::Cold;
#[path = "cold_parts.rs"]
pub(crate) mod parts;
pub(super) use parts::{CHANGED, Parts};
#[path = "cold_search.rs"]
mod search;
pub use search::{BUDGET, ColdScan};
#[path = "cold_group.rs"]
mod group;
#[path = "cold_note.rs"]
mod note;
pub(super) use group::group;
pub use layout::{DIR, Kind};

/// Whether `name`, in a cold day directory, is a finished segment: not
/// one being written, `.N.tmp`, nor anything else.
pub fn segment_name(name: &str) -> bool {
    layout::seq_of(name).is_some()
}
pub(super) use layout::segments as cold_segments;
pub use note::ColdNote;
#[cfg(test)]
pub(super) use search::BLOCKS_LEFT;
pub(super) use search::{Scan, days};
#[path = "cold_verify.rs"]
mod verify;
#[cfg(test)]
pub(crate) use verify::cold_day;
pub(crate) use verify::{Checked, verify_with};
pub use verify::{MAX_BAD, Verified, verify};
#[doc(hidden)]
#[path = "cold_bench.rs"]
pub mod bench;

/// The days with a segment, oldest first. A directory a cut emptied, or
/// one with only a segment being written, holds no log of its own.
pub(crate) fn cold_days(root: &std::path::Path) -> anyhow::Result<Vec<jiff::civil::Date>> {
    let mut kept = Vec::new();
    for day in layout::days(root)? {
        if !layout::segments(root, day)?.is_empty() {
            kept.push(day);
        }
    }
    Ok(kept)
}
