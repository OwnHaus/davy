//! What `davy serve` runs with for spans, given again to `davy doctor`,
//! `davy usage` and the commands that read spans, which cannot read it from
//! a running server.

use crate::retention::{DEFAULT_TRACE_DAYS, Days};

#[derive(clap::Args, Clone, Copy, Debug)]
pub struct Flags {
    /// The server's `--trace-retention-days`, for projects without a trace
    /// retention of their own.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_TRACE_DAYS)]
    pub trace_retention_days: u32,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            trace_retention_days: DEFAULT_TRACE_DAYS,
        }
    }
}

impl Flags {
    /// The server's default trace retention, as
    /// [`crate::retention::Defaults::traces`].
    pub fn days(self) -> anyhow::Result<Days> {
        Days::new(self.trace_retention_days)
            .map_err(|e| anyhow::anyhow!("--trace-retention-days: {e}"))
    }
}
