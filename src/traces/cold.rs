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
pub(crate) use file::SpanFile;

#[doc(hidden)]
#[path = "cold_bench.rs"]
pub mod bench;
