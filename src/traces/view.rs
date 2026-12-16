//! The answers of the trace tools: a trace by id, a span search and span
//! stats, as JSON an agent reads. The MCP tools, `davy trace` and
//! `davy traces` and the trace page all build them here, so each answers
//! the same spans under the same rules: what retention keeps, a removed
//! project refused, `since` from the first day kept, the limit and the
//! query text capped. See "MCP tools" under "Traces" in docs/design.md.

use super::{
    SpanKind, SpanStatus, hex,
    store::{
        self as spans, StoredSpan,
        query::{self, Kept, MAX_LIMIT},
    },
};
use crate::{
    logs::store::{aggregate::MAX_TOP, check_limits, cold::ColdNote},
    query as sql,
    retention::{self, Days},
    store, time,
};
use anyhow::{Result, anyhow, bail};
use rmcp::schemars::JsonSchema;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

#[path = "view_search.rs"]
mod search;
#[path = "view_summary.rs"]
mod summary;
#[path = "view_trace.rs"]
mod trace;

pub use search::{Group, SampleRate, SearchView, StatsView};
pub use summary::{Brief, TraceSummary};
pub use trace::{Error, SpanView, TraceView, Truncated};

/// Characters a query, a service or a name filter has at most, as the
/// log search takes them.
pub const MAX_QUERY: usize = 1_000;
/// How long `project_status` may read for the newest span, as long as
/// `issue_context` reads a trace.
pub const LAST_SPAN_BUDGET: Duration = Duration::from_secs(1);
/// Spans a search answers when the call names no limit.
pub const DEFAULT_LIMIT: usize = 50;
/// Groups span stats list when the call names no top.
pub const DEFAULT_TOP: usize = 20;

/// The reads of one call: the database, the trace directory, what
/// retention keeps now and the projects' slugs.
pub struct Reader {
    c: Connection,
    data: PathBuf,
    kept: Kept,
    now: i64,
    slugs: HashMap<i64, String>,
    /// How long each read may take, the defaults of each read unless a
    /// test sets one.
    budget: Option<Duration>,
}

impl Reader {
    /// The reads of `data` at `now`, where a project without a trace
    /// retention of its own keeps its spans `days`.
    pub fn open(data: &Path, days: Days, now: i64) -> Result<Self> {
        let c = sql::open(data)?;
        let kept = Kept::new(days.get(), retention::trace_days(&c)?, now);
        let slugs = sql::slugs(&c)?;
        Ok(Self {
            c,
            data: data.to_owned(),
            kept,
            now,
            slugs,
            budget: None,
        })
    }

    /// The same reads, each with `budget`, so that a test on a loaded
    /// machine is never cut short.
    #[must_use]
    pub fn with_budget(self, budget: Duration) -> Self {
        Self {
            budget: Some(budget),
            ..self
        }
    }

    /// The budget of a read whose default is `default`.
    fn budget(&self, default: Duration) -> Duration {
        self.budget.unwrap_or(default)
    }

    /// The id of the project `slug`, none without one. An unknown slug and
    /// a project being removed are refused, so no call reads the spans of
    /// a project whose data is going.
    pub fn project(&self, slug: Option<&str>) -> Result<Option<i64>> {
        slug.map(|s| store::live_project(&self.c, s)?.map_err(|e| anyhow::Error::from(Missing(e))))
            .transpose()
    }

    /// Every project's slug by id.
    pub fn slugs(&self) -> &HashMap<i64, String> {
        &self.slugs
    }

    /// The window from `since` (default 24h) to `until` (default now), the
    /// start no earlier than the first day `project` keeps, or that any
    /// project keeps without one.
    fn window(
        &self,
        project: Option<i64>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<(i64, i64)> {
        let at = |s: Option<&str>, default| {
            time::instant(s.unwrap_or(default), self.now).map_err(anyhow::Error::msg)
        };
        let since = at(since, "24h")?.max(self.kept.since(project));
        Ok((since, at(until, "0s")?))
    }

    fn root(&self) -> PathBuf {
        spans::dir(&self.data)
    }

    /// The slug of project `id`, as text when it has none.
    fn slug(&self, id: i64) -> String {
        self.slugs
            .get(&id)
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    /// The end of the newest span `project` keeps, in nanoseconds, none
    /// before the first. Read for [`LAST_SPAN_BUDGET`] at most, newest
    /// day first; a read cut before it found one is an error, not none.
    pub fn last_span(&self, project: i64) -> Result<Option<i64>> {
        let q = query::SpanQuery {
            project: Some(project),
            since: self.kept.since(Some(project)),
            until: self.now.saturating_add(super::MAX_AHEAD),
            text: Vec::new(),
            order: query::Order::Newest,
            limit: 1,
            kept: self.kept.clone(),
        };
        let found = query::search_for(&self.root(), &q, self.budget(LAST_SPAN_BUDGET))?;
        match (found.spans.first(), found.unscanned_to) {
            (Some(s), _) => Ok(Some(s.end)),
            (None, Some(to)) => bail!(
                "the read was cut at {} before it found a span",
                time::rfc3339(to)
            ),
            (None, None) => Ok(None),
        }
    }
}

/// How a search orders the spans it answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema, clap::ValueEnum)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
pub enum Order {
    /// By end, newest first.
    #[default]
    Newest,
    /// By duration, longest first.
    Slowest,
}

/// How span stats rank their groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema, clap::ValueEnum)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    /// The slowest p95 first.
    #[default]
    P95,
    Count,
    /// The highest share of failed spans first.
    #[value(name = "error_rate")]
    ErrorRate,
    /// The most time spent first.
    Total,
}

/// The filters a search and span stats share, each a term of the query.
#[derive(Clone, Debug, Default)]
pub struct Filter<'a> {
    pub query: Option<&'a str>,
    pub service: Option<&'a str>,
    pub name: Option<&'a str>,
    pub status: Option<&'a str>,
    pub min_duration_ms: Option<f64>,
    pub segment: Option<bool>,
}

impl Filter<'_> {
    /// The span queries of the filters, all of which a span matches, none
    /// when there is none. The query is checked under the log search's
    /// limits and kept on its own, so joining it to the filters neither
    /// nests it deeper nor lets it close a group; each other value is
    /// quoted, so it cannot add a term of its own.
    pub fn text(&self) -> Result<Vec<String>> {
        let mut terms = Vec::new();
        if let Some(q) = self.query {
            check_limits(q).map_err(anyhow::Error::msg)?;
            if !q.trim().is_empty() {
                query::check(q)?;
                terms.push(q.to_owned());
            }
        }
        for (field, v) in [
            ("service", self.service),
            ("name", self.name),
            ("status", self.status),
        ] {
            if let Some(v) = v {
                if v.chars().count() > MAX_QUERY {
                    bail!("{field} has at most {MAX_QUERY} characters");
                }
                let term = format!("{field}:{}", quoted(v));
                query::check(&term)?;
                terms.push(term);
            }
        }
        if let Some(ms) = self.min_duration_ms {
            terms.push(format!("duration:>={}ms", min_duration(ms)?));
        }
        if let Some(s) = self.segment {
            terms.push(format!("segment:{s}"));
        }
        Ok(terms)
    }
}

/// The longest `min_duration_ms` taken: a year.
const MAX_MIN_DURATION_MS: f64 = 365.0 * 86_400_000.0;

/// `ms` as the query writes it, checked to lie in 0 to a year.
fn min_duration(ms: f64) -> Result<f64> {
    if !(0.0..=MAX_MIN_DURATION_MS).contains(&ms) {
        // Far out of range in short, not three hundred digits.
        let shown = if ms.abs() < 1e12 {
            ms.to_string()
        } else {
            format!("{ms:e}")
        };
        bail!(
            "min_duration_ms is a number of milliseconds from 0 to {MAX_MIN_DURATION_MS} (a year), not {shown}"
        );
    }
    // -0 is 0, which the query reads.
    Ok(ms.abs())
}

/// `v` as one quoted value of the query language.
fn quoted(v: &str) -> String {
    format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
}

/// What a call names that is not there: an unknown project, one being
/// removed, a span the trace did not answer. The trace page answers it
/// with `404`; the tools and the CLI give its words.
#[derive(Debug)]
pub struct Missing(pub String);

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Missing {}

/// The ids of a trace and a span from hex, in either case.
pub fn trace_id(text: &str) -> Result<[u8; 16]> {
    super::trace_id(text.trim())
        .ok_or_else(|| anyhow!("a trace id is 32 hex digits, not all zeros, not {text:?}"))
}

pub fn span_id(text: &str) -> Result<[u8; 8]> {
    super::span_id(text.trim())
        .ok_or_else(|| anyhow!("a span id is 16 hex digits, not all zeros, not {text:?}"))
}

/// A span as the tools give it. Durations are in milliseconds with three
/// decimals.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "SpanRow"))]
pub struct Shown {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent: Option<String>,
    /// In a trace: how many ancestors it has among the spans answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub depth: Option<usize>,
    /// In a search: the trace it is part of.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub trace_id: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub op: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub service: Option<String>,
    /// The project's slug: always in a search, in a trace only when it
    /// holds spans of more than one project.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub project: Option<String>,
    /// In a trace: from the start of its first span.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub start_ms: Option<f64>,
    /// In a search: when it ended, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub end: Option<String>,
    pub duration_ms: f64,
    #[cfg_attr(test, ts(type = r#""unset" | "ok" | "error""#))]
    pub status: &'static str,
    #[cfg_attr(
        test,
        ts(type = r#""unspecified" | "internal" | "server" | "client" | "producer" | "consumer""#)
    )]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub segment: bool,
    /// On segments and failed spans, or on every span asked for by id.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub attributes: Option<Map<String, Value>>,
}

impl Shown {
    /// `s` with its ids, name, timing and status; the caller adds where it
    /// stands. Attributes only on a segment or a failed span.
    fn of(s: &StoredSpan) -> Self {
        let wanted = s.segment || s.status == SpanStatus::Error;
        Self {
            id: hex(&s.span_id),
            parent: s.parent_span_id.map(|p| hex(&p)),
            depth: None,
            trace_id: None,
            name: s.name.clone(),
            op: s.op.clone(),
            service: s.service.clone(),
            project: None,
            start_ms: None,
            end: None,
            duration_ms: ms(s.duration),
            status: status(s.status),
            kind: kind(s.kind),
            segment: s.segment,
            attributes: (wanted && !s.attributes.is_empty()).then(|| s.attributes.clone()),
        }
    }
}

/// Nanoseconds as milliseconds with three decimals.
#[expect(
    clippy::cast_precision_loss,
    reason = "a span of over 2^53 ns, 104 days, loses only below a microsecond"
)]
pub fn ms(ns: u64) -> f64 {
    (ns as f64 / 1_000.0).round() / 1_000.0
}

pub fn status(s: SpanStatus) -> &'static str {
    match s {
        SpanStatus::Unset => "unset",
        SpanStatus::Ok => "ok",
        SpanStatus::Error => "error",
    }
}

pub fn kind(k: SpanKind) -> &'static str {
    match k {
        SpanKind::Unspecified => "unspecified",
        SpanKind::Internal => "internal",
        SpanKind::Server => "server",
        SpanKind::Client => "client",
        SpanKind::Producer => "producer",
        SpanKind::Consumer => "consumer",
    }
}

/// The cold note and the cut of a read, as the log tools give them.
#[derive(Debug, Default, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Read {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cold: Option<ColdNote>,
    /// When a budget ran out or the store failed: spans that end up to
    /// here may be missing, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub unscanned_to: Option<String>,
}

impl Read {
    pub(crate) fn of(cold: Option<&query::ColdScan>, unscanned_to: Option<i64>) -> Self {
        Self {
            cold: cold.map(ColdNote::from),
            unscanned_to: unscanned_to.map(time::rfc3339),
        }
    }
}

/// The limit of a search, 1 to [`MAX_LIMIT`].
pub fn limit(asked: Option<usize>) -> usize {
    asked.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// The groups span stats list, 1 to [`MAX_TOP`].
pub fn top(asked: Option<usize>) -> usize {
    asked.unwrap_or(DEFAULT_TOP).clamp(1, MAX_TOP)
}

#[cfg(test)]
#[path = "view_fixture.rs"]
pub mod fixture;

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
