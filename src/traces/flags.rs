//! What `davy serve` runs with for spans, given again to `davy doctor`,
//! `davy usage` and the commands that read spans in place of what the last
//! `davy serve` on the data recorded.

use crate::retention::{Days, Defaults, HotDays, recorded};
use std::path::Path;

#[derive(clap::Args, Clone, Copy, Debug, Default)]
pub struct Flags {
    /// The server's `--trace-retention-days`, for projects without a trace
    /// retention of their own. Defaults to the one the last `davy serve` on
    /// this data started with.
    #[arg(long, value_name = "N")]
    pub trace_retention_days: Option<u32>,
}

impl Flags {
    /// The server's default trace retention, as
    /// [`crate::retention::Defaults::traces`]: the flag, or `recorded`
    /// without it.
    pub fn days(self, recorded: Days) -> anyhow::Result<Days> {
        self.trace_retention_days.map_or(Ok(recorded), |n| {
            Days::new(n).map_err(|e| anyhow::anyhow!("--trace-retention-days: {e}"))
        })
    }

    /// [`Self::days`] over what the last `davy serve` on `data` recorded.
    pub fn days_of(self, data: &Path) -> anyhow::Result<Days> {
        self.days(recorded::of(data)?.traces)
    }
}

/// The retention flags `davy doctor` and `davy usage` take for the
/// server's, which they cannot ask a running server for.
pub struct Server {
    pub logs: u32,
    pub max_errors: Option<Days>,
    pub hot_days: HotDays,
    pub traces: Flags,
}

impl Server {
    /// The server's retention: `r`, what the last `davy serve` on the data
    /// recorded, with each flag given in its place. Logs and hot days are
    /// not recorded, so their flags give them.
    pub fn defaults(self, r: Defaults) -> anyhow::Result<Defaults> {
        Ok(Defaults {
            logs: Days::new(self.logs).map_err(|e| anyhow::anyhow!("--log-retention-days: {e}"))?,
            errors: r.errors,
            max_errors: self.max_errors.or(r.max_errors),
            hot_days: self.hot_days,
            traces: self.traces.days(r.traces)?,
            metrics: r.metrics,
        })
    }
}

#[cfg(test)]
#[path = "flags_tests.rs"]
mod tests;
