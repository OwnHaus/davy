//! Queries over the spans of the trace directory: a trace by id, a span
//! search and span stats, each across hot days, cold files and files
//! behind stubs. See "Queries" under "Traces" in docs/design.md.

use crate::logs::store::{
    cold::cold_days,
    day_dirs::{self, Entry},
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use std::path::Path;
use tantivy::{Index, IndexReader, ReloadPolicy, Searcher};

#[path = "query_cold.rs"]
mod cold;
#[path = "query_deadline.rs"]
mod deadline;
#[path = "query_hist.rs"]
mod hist;
#[path = "query_keep.rs"]
mod keep;
#[path = "query_search.rs"]
mod search;
#[path = "query_stats.rs"]
mod stats;
#[path = "query_stats_read.rs"]
mod stats_read;
#[path = "query_stats_tally.rs"]
mod stats_tally;
#[path = "query_text.rs"]
mod text;

#[path = "query_trace.rs"]
mod trace;
pub use search::{MAX_LIMIT, Order, SpanQuery, Spans, search, search_for};
pub use stats::{By, Group, MAX_GROUPS, Sort, Stats, StatsQuery, stats, stats_for};
pub use text::check;
pub(super) use trace::kept;
pub use trace::{HOT_BUDGET, SLOWEST, SPANS, Trace, TraceQuery, trace, trace_for};

pub use crate::logs::store::cold::{BUDGET, ColdScan};

/// The hot days of the trace directory `root`, oldest first.
fn hot_days(root: &Path) -> Result<Vec<Date>> {
    let mut all: Vec<Date> = match std::fs::read_dir(root) {
        Ok(entries) => entries
            .filter_map(|e| match day_dirs::entry(&e.ok()?) {
                Entry::Day(day) => Some(day),
                Entry::Stray(_) | Entry::Other => None,
            })
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("listing {}", root.display())),
    };
    all.sort_unstable();
    Ok(all)
}

/// The days with spans, hot or cold, oldest first, and of those the ones
/// with a hot index.
fn days(root: &Path) -> Result<(Vec<Date>, Vec<Date>)> {
    let hot = hot_days(root)?;
    let mut all = cold_days(root)?;
    all.extend(&hot);
    all.sort_unstable();
    all.dedup();
    Ok((all, hot))
}

/// The searcher of the hot index of `day`, none when the day has no
/// commit yet.
fn searcher(root: &Path, day: Date) -> Result<Option<Searcher>> {
    let dir = root.join(day.to_string());
    if !dir.join("meta.json").exists() {
        return Ok(None);
    }
    let index = Index::open_in_dir(&dir).with_context(|| format!("open {}", dir.display()))?;
    let reader: IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    Ok(Some(reader.searcher()))
}

/// The first and last nanosecond of `day`.
fn bounds(day: Date) -> (i64, i64) {
    let end = day
        .tomorrow()
        .map_or(i64::MAX, |d| crate::time::midnight(d) - 1);
    (crate::time::midnight(day), end)
}

/// When a span of `end` and `duration` started, as far as an `i64` goes.
fn start(end: i64, duration: u64) -> i64 {
    end.saturating_sub(i64::try_from(duration).unwrap_or(i64::MAX))
}

#[cfg(test)]
#[path = "query_search_tests.rs"]
mod search_tests;
#[cfg(test)]
#[path = "query_trace_tests.rs"]
mod trace_tests;
