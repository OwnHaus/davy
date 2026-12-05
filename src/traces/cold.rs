//! Cold span files: closed span days past `--hot-days` kept as compressed
//! files, one per day and project, as the log cold tier keeps logs. See
//! "Cold span files" in docs/design.md.

#[path = "cold_block.rs"]
mod block;
#[path = "cold_bloom.rs"]
mod bloom;
#[path = "cold_convert.rs"]
mod convert;
#[path = "cold_file.rs"]
mod file;
#[path = "cold_format.rs"]
pub(crate) mod format;
#[path = "cold_read.rs"]
pub(super) mod read;
#[path = "cold_retention.rs"]
mod retention;
#[path = "cold_settle.rs"]
mod settle;
#[path = "cold_turn.rs"]
mod turn;
pub(crate) use file::SpanFile;
pub(super) use turn::Cold;

#[doc(hidden)]
#[path = "cold_bench.rs"]
pub mod bench;
