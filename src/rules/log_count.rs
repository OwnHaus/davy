//! The read of a `log.count` rule: how many logs of its project match its
//! query in the window that ends at `now`, counted as `count_logs` counts
//! them. See "The evaluator" in docs/design.md.

use crate::{
    event::Timestamp,
    logs::{
        LogLevel,
        store::{LogQuery, histogram_for},
    },
};
use std::{path::Path, time::Duration};

/// The condition of a log count rule.
#[derive(Clone, Debug)]
pub struct LogCount {
    pub window_ms: i64,
    pub query: Option<String>,
    pub level: Option<LogLevel>,
    pub pattern: Option<u64>,
}

/// What a log count read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Read {
    /// Every log of the window was read.
    Counted(i64),
    /// The budget ran out, or the cold tier could not be read, before the
    /// window was: the logs up to `unscanned_to_ns` were not wholly read,
    /// and `partial` is what was counted.
    Cut {
        partial: i64,
        unscanned_to_ns: Option<i64>,
    },
}

impl LogCount {
    /// The search of project `project` over the window that ends at `now`.
    #[must_use]
    pub fn query(&self, project: i64, now: Timestamp) -> LogQuery {
        LogQuery {
            project: Some(project),
            since: (now - self.window_ms).saturating_mul(1_000_000),
            until: now.saturating_mul(1_000_000),
            min_level: self.level,
            text: self.query.clone(),
            pattern: self.pattern,
            limit: 0,
            skip: 0,
        }
    }
}

/// Counts the logs of `rule` for project `project` under `root` at `now`,
/// reading cold files for `budget` at most. A zero budget reads nothing.
/// An error of the log index is returned, and the caller counts it as a
/// cut read.
pub fn read(
    root: &Path,
    project: i64,
    rule: &LogCount,
    now: Timestamp,
    budget: Duration,
) -> anyhow::Result<Read> {
    if budget.is_zero() {
        return Ok(Read::Cut {
            partial: 0,
            unscanned_to_ns: None,
        });
    }
    let h = histogram_for(root, &rule.query(project, now), budget)?;
    let total = h.counts.iter().fold(0_i64, |n, c| {
        n.saturating_add(i64::try_from(*c).unwrap_or(i64::MAX))
    });
    Ok(match h.cold {
        Some(cold) if cold.unscanned_to_ns.is_some() || cold.store_failed => Read::Cut {
            partial: total,
            unscanned_to_ns: cold.unscanned_to_ns,
        },
        _ => Read::Counted(total),
    })
}

#[cfg(test)]
#[path = "log_count_tests.rs"]
mod tests;
