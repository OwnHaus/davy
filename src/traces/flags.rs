//! What `davy serve` runs with for spans, given again to `davy doctor` and
//! `davy usage`, which cannot read it from a running server. Hidden, as
//! `--unstable-traces` is.

use crate::retention::{DEFAULT_TRACE_DAYS, Days};

#[derive(clap::Args, Clone, Copy, Debug, Default)]
pub struct Flags {
    /// The server runs with `--unstable-traces`: show its trace days and
    /// what spans add to the disk.
    #[arg(long, hide = true)]
    pub unstable_traces: bool,
    /// The server's `--trace-retention-days`, for projects without a trace
    /// retention of their own.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_TRACE_DAYS, hide = true)]
    pub trace_retention_days: u32,
}

impl Flags {
    /// The server's default trace retention, `None` without
    /// `--unstable-traces`, as [`crate::retention::Defaults::traces`].
    pub fn days(self) -> anyhow::Result<Option<Days>> {
        self.unstable_traces
            .then(|| {
                Days::new(self.trace_retention_days)
                    .map_err(|e| anyhow::anyhow!("--trace-retention-days: {e}"))
            })
            .transpose()
    }
}
