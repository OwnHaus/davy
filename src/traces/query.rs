//! Queries over the spans of the trace directory: a trace by id, a span
//! search and span stats, each across hot days, cold files and files
//! behind stubs. See "Queries" under "Traces" in docs/design.md.

use super::schema;
use crate::{
    logs::store::{
        cold::cold_days,
        day_dirs::{self, Entry},
        retention::{Cut, Policy},
    },
    time::{DAY_NS, day_of, midnight},
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};
use tantivy::{
    Index, IndexReader, ReloadPolicy, Searcher, Term,
    query::{Occur, Query, TermQuery, TermSetQuery},
    schema::IndexRecordOption,
};

#[path = "query_cohort.rs"]
mod cohort;
#[path = "query_cold.rs"]
mod cold;
#[path = "query_deadline.rs"]
mod deadline;
#[path = "query_hints.rs"]
mod hints;
#[path = "query_hist.rs"]
mod hist;
#[path = "query_keep.rs"]
mod keep;
#[path = "query_place.rs"]
mod place;
#[path = "query_rewrite.rs"]
mod rewrite;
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
pub use hist::{BUCKETS, Histogram, bottom};
pub use search::{MAX_LIMIT, Order, SpanQuery, Spans, search, search_for};
pub use stats::{By, Group, MAX_GROUPS, Sort, Stats, StatsQuery, stats, stats_for};
pub use text::check;
pub(super) use trace::kept;
pub use trace::{HOT_BUDGET, SLOWEST, SPANS, Trace, TraceQuery, trace, trace_for};

pub use crate::logs::store::cold::{BUDGET, ColdScan};

/// What retention keeps at one time: a query leaves out the spans of a
/// project that are past its days, which the writer deletes only on its
/// next pass, and every span of a removed project, which goes within
/// minutes. The default keeps every span, for reads with no settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Kept(Option<Rule>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    policy: Policy,
    removed: BTreeSet<u64>,
    now: i64,
}

impl Kept {
    /// Spans kept `days` at `now`, or the days of `own` by project id as
    /// [`crate::retention::trace_days`] reads them, 0 for a removed one.
    #[must_use]
    pub fn new(days: u32, own: HashMap<u64, u32>, now: i64) -> Self {
        let removed = own.iter().filter(|(_, d)| **d == 0).map(|(p, _)| *p);
        let removed = removed.collect();
        let policy = Policy::new(days, own);
        Self(Some(Rule {
            policy,
            removed,
            now,
        }))
    }

    /// The first nanosecond of the first day `project` keeps, or that any
    /// project keeps without one: the earliest `since` worth reading.
    #[must_use]
    pub fn since(&self, project: Option<i64>) -> i64 {
        let Some(r) = &self.0 else {
            return i64::MIN;
        };
        let days = project.map_or_else(|| r.policy.longest(), |p| r.policy.days(p.cast_unsigned()));
        midnight(day_of(r.now.saturating_sub(DAY_NS * i64::from(days))))
    }

    /// What a query leaves out of `day`, none when it answers all of it. A
    /// removed project keeps 0 days, which cuts the days before today,
    /// so its spans of today on are added.
    fn cut(&self, day: Date) -> Option<Cut> {
        let r = self.0.as_ref()?;
        let cut = match r.policy.cut(day, r.now) {
            Cut::Only(gone) => Cut::Only(gone.union(&r.removed).copied().collect()),
            all @ Cut::AllBut(_) => all,
        };
        (cut != Cut::Only(BTreeSet::new())).then_some(cut)
    }
}

/// The spans of one day a read answers: those of `project` when given,
/// of one of `among` when it holds any, and none that `cut` takes.
#[derive(Clone, Debug, Default)]
struct Only {
    project: Option<u64>,
    among: Vec<u64>,
    cut: Option<Cut>,
}

impl Only {
    fn of(project: Option<i64>, kept: &Kept, day: Date) -> Self {
        Self {
            project: project.map(i64::cast_unsigned),
            among: Vec::new(),
            cut: kept.cut(day),
        }
    }

    /// The same, of the projects of `among` only, when it holds any.
    fn among(mut self, among: &[u64]) -> Self {
        self.among = among.to_vec();
        self
    }

    /// Whether the read answers the spans of project `p`.
    fn answers(&self, p: u64) -> bool {
        self.project.is_none_or(|want| want == p)
            && (self.among.is_empty() || self.among.contains(&p))
            && !self.cut.as_ref().is_some_and(|c| c.takes(p))
    }

    /// What a query of the day's index adds for it, beside a clause that
    /// must match.
    fn clauses(&self) -> Vec<(Occur, Box<dyn Query>)> {
        let f = schema().1;
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        if let Some(p) = self.project {
            let term = Term::from_field_u64(f.project, p);
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
            ));
        }
        if !self.among.is_empty() {
            let terms = self
                .among
                .iter()
                .map(|p| Term::from_field_u64(f.project, *p));
            clauses.push((Occur::Must, Box::new(TermSetQuery::new(terms))));
        }
        if let Some(cut) = &self.cut {
            clauses.push((Occur::MustNot, cut.query(f.project)));
        }
        clauses
    }
}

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

/// The searcher of the hot index of `day` and whether a read takes the
/// release and environment from their fields: when the day has them and
/// is not capped (`cap`). None when the day has no commit yet.
fn searcher(root: &Path, day: Date) -> Result<Option<(Searcher, bool)>> {
    let dir = root.join(day.to_string());
    if !dir.join("meta.json").exists() {
        return Ok(None);
    }
    let index = Index::open_in_dir(&dir).with_context(|| format!("open {}", dir.display()))?;
    let reader: IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    let searcher = reader.searcher();
    // Read after the searcher: a day caps once and stays capped, so a
    // newer commit can only send the read to the attributes, which every
    // span of the searcher has.
    let capped = super::cap::capped(&index.load_metas()?);
    let tagged = super::has_tags(searcher.schema()) && !capped;
    Ok(Some((searcher, tagged)))
}

/// The first and last nanosecond of `day`.
fn bounds(day: Date) -> (i64, i64) {
    let end = day.tomorrow().map_or(i64::MAX, |d| midnight(d) - 1);
    (midnight(day), end)
}

/// When a span of `end` and `duration` started, as far as an `i64` goes.
fn start(end: i64, duration: u64) -> i64 {
    end.saturating_sub(i64::try_from(duration).unwrap_or(i64::MAX))
}

#[cfg(test)]
#[path = "query_kept_tests.rs"]
mod kept_tests;
#[cfg(test)]
#[path = "query_search_tests.rs"]
mod search_tests;
#[cfg(test)]
#[path = "query_tags_cold_tests.rs"]
mod tags_cold_tests;
#[cfg(test)]
#[path = "query_tags_tests.rs"]
mod tags_tests;
#[cfg(test)]
#[path = "query_trace_tests.rs"]
mod trace_tests;
