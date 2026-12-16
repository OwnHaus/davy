//! The spans of a comparison: one span stats read over the window that
//! keeps a group for each cohort's value only, under its own budget. See
//! "Spans" and "Cost bounds" under "Comparing cohorts" in docs/design.md.

use super::{Dimension, MAX_COHORTS, MIN_COHORTS, Window, view::Spans};
use crate::{
    logs::store::{aggregate::Key, cold::ColdNote},
    time,
    traces::{
        store::query::{self, By, Group, Histogram, Kept, Sort, StatsQuery},
        view::SampleRate,
    },
};
use anyhow::{Result, ensure};
use std::{path::Path, time::Duration};

/// The budget of the span read of a comparison, that of `span_stats`.
pub const BUDGET: Duration = query::BUDGET;

/// What the span read of a comparison asks.
#[derive(Clone, Debug)]
pub struct Ask<'a> {
    pub dimension: &'a Dimension,
    /// The project read, none for the dimension `project`.
    pub project: Option<i64>,
    /// One per cohort, in the order of the answer: the value, or for the
    /// dimension `project` the project's id. 2 to 6, as [`super::Cohorts`].
    pub cohorts: Vec<Key>,
    pub window: &'a Window,
    /// Entry spans only, the default; false reads every span.
    pub segment: bool,
    pub kept: Kept,
}

/// What one cohort's spans hold.
#[derive(Debug, PartialEq)]
pub struct Counted {
    pub spans: Spans,
    /// Its durations, for the shared bins of [`super::bins`].
    pub hist: Histogram,
}

/// The span half of a comparison.
#[derive(Debug, PartialEq)]
pub struct Read {
    /// In the order of the cohorts asked.
    pub cohorts: Vec<Counted>,
    /// Where the spans start, RFC 3339, when later than the window's
    /// `since`, as retention keeps no older day: the window's `until`
    /// when it keeps none of the window, and then no span is read.
    pub from: Option<String>,
    /// Spans that end up to here may be missing, RFC 3339, where the
    /// budget or the store cut the read.
    pub unscanned_to: Option<String>,
    pub cold: Option<ColdNote>,
    pub sample_rate: Option<SampleRate>,
}

/// What `ask` reads under the trace directory `root`, for `budget` at
/// most, [`BUDGET`] but in tests.
pub fn read(root: &Path, ask: &Ask<'_>, budget: Duration) -> Result<Read> {
    let n = ask.cohorts.len();
    ensure!(
        (MIN_COHORTS..=MAX_COHORTS).contains(&n),
        "a comparison reads {MIN_COHORTS} to {MAX_COHORTS} cohorts, not {n}"
    );
    let until = ask.window.until();
    let since = ask.window.since().max(start(ask)).min(until);
    let from = (since > ask.window.since()).then(|| time::rfc3339(since));
    if since == until {
        return Ok(Read {
            cohorts: ask.cohorts.iter().map(|_| counted(None)).collect(),
            from,
            unscanned_to: None,
            cold: None,
            sample_rate: None,
        });
    }
    let q = StatsQuery {
        project: ask.project,
        since,
        // The window's end is not included, a span stats window's is.
        until: until - 1,
        text: if ask.segment {
            vec!["segment:true".to_owned()]
        } else {
            Vec::new()
        },
        by: by(ask.dimension),
        sort: Sort::Count,
        top: n,
        values: ask.cohorts.clone(),
        kept: ask.kept.clone(),
    };
    let stats = query::stats_for(root, &q, budget)?;
    let cohorts = ask
        .cohorts
        .iter()
        .map(|v| counted(stats.groups.iter().find(|g| g.key == *v)))
        .collect();
    Ok(Read {
        cohorts,
        from,
        unscanned_to: stats.unscanned_to.map(time::rfc3339),
        cold: stats.cold.as_ref().map(ColdNote::from),
        sample_rate: stats.sample_rate.map(SampleRate::of),
    })
}

/// What span stats group a dimension's spans by.
fn by(dimension: &Dimension) -> By {
    match dimension {
        Dimension::Release => By::Attribute("sentry.release".to_owned()),
        Dimension::Environment => By::Attribute("sentry.environment".to_owned()),
        Dimension::Project => By::Project,
        Dimension::Service => By::Service,
        Dimension::Attribute(path) => By::Attribute(path.clone()),
    }
}

/// The first nanosecond retention keeps of what `ask` reads: of its
/// project, or the latest of the projects compared, so every cohort
/// covers the same days and none is cut short of the others.
fn start(ask: &Ask<'_>) -> i64 {
    if *ask.dimension != Dimension::Project {
        return ask.kept.since(ask.project);
    }
    let ids = ask.cohorts.iter().filter_map(|v| match v {
        Key::Num(p) => Some(p.cast_signed()),
        Key::Text(_) => None,
    });
    ids.map(|p| ask.kept.since(Some(p)))
        .max()
        .unwrap_or(i64::MIN)
}

/// A cohort's numbers from its group, zeros when it had no span.
fn counted(group: Option<&Group>) -> Counted {
    match group {
        Some(g) => Counted {
            spans: Spans::of(g.count, g.errors, [g.p50, g.p95, g.p99, g.max]),
            hist: g.hist.clone(),
        },
        None => Counted {
            spans: Spans::of(0, 0, [0; 4]),
            hist: Histogram::new(),
        },
    }
}

#[cfg(test)]
#[path = "spans_tests.rs"]
mod tests;
