//! A span search and span stats, as the tools answer them.

use super::{Filter, Order, Read, Reader, Shown, Sort, ms};
use crate::{logs::store::aggregate::Key, time, traces::store::query};
use anyhow::{Result, anyhow};
use serde::Serialize;

/// What a span search answers: the spans, newest or slowest first.
#[derive(Debug, PartialEq, Serialize)]
pub struct SearchView {
    pub spans: Vec<Shown>,
    #[serde(flatten)]
    pub read: Read,
}

/// What span stats answer. Durations are in milliseconds.
#[derive(Debug, PartialEq, Serialize)]
pub struct StatsView {
    /// Spans that matched and were read.
    pub total: u64,
    pub groups: Vec<Group>,
    /// Spans with a value not listed.
    pub other: u64,
    /// Spans without the field.
    pub missing: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distinct: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capped: Option<usize>,
    /// The lowest and highest rate the spans counted were kept at, left
    /// out when none were counted or some were stored before Davy kept it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<SampleRate>,
    #[serde(flatten)]
    pub read: Read,
    pub note: &'static str,
}

/// The rates the spans counted were kept at: the SDK's sample rate times
/// Davy's keep rate, each 1 when there was none. Seven significant digits.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SampleRate {
    pub low: f64,
    pub high: f64,
}

impl SampleRate {
    #[must_use]
    pub fn of((low, high): (f64, f64)) -> Self {
        Self {
            low: digits(low),
            high: digits(high),
        }
    }
}

/// `rate` to seven significant digits, so 0.1 times 0.3 reads 0.03.
fn digits(rate: f64) -> f64 {
    format!("{rate:.6e}").parse().unwrap_or(rate)
}

/// One group of span stats.
#[derive(Debug, PartialEq, Serialize)]
pub struct Group {
    /// The name, service, op, project slug or attribute value.
    pub value: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub up_to: Option<u64>,
    pub errors: u64,
    /// Failed spans over spans, 0 to 1, four decimals.
    pub error_rate: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub total_ms: f64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
}

/// What a stats answer without `sample_rate` says of its numbers.
pub const NOTE: &str = "Percentiles come from a histogram and may be off by 1%. Counts are of the spans stored, never scaled by a sample rate.";
/// The same when some spans counted were stored before Davy kept the
/// rate they were kept at.
pub const NOTE_UNRATED: &str = "Percentiles come from a histogram and may be off by 1%. Counts are of the spans stored, never scaled by a sample rate. sample_rate is left out: some of the spans were stored before Davy kept the rate they were kept at.";
/// The same with `sample_rate`.
pub const NOTE_RATED: &str = "Percentiles come from a histogram and may be off by 1%. Counts are of the spans stored, never scaled: sample_rate gives the lowest and highest rate they were kept at, the SDK's sample rate times Davy's keep rate, so count / high to count / low estimates the spans sent. A span whose SDK sent no rate counts as 1, so the estimate is then a lower bound.";

impl Reader {
    /// The spans of `project` that end in the window and match `filter`.
    pub fn search(
        &self,
        project: Option<&str>,
        (since, until): (Option<&str>, Option<&str>),
        filter: &Filter<'_>,
        (order, limit): (Order, usize),
    ) -> Result<SearchView> {
        let project = self.project(project)?;
        let (since, until) = self.window(project, since, until)?;
        let q = query::SpanQuery {
            project,
            since,
            until,
            text: filter.text()?,
            order: match order {
                Order::Newest => query::Order::Newest,
                Order::Slowest => query::Order::Slowest,
            },
            limit,
            kept: self.kept.clone(),
        };
        let found = query::search_for(&self.root(), &q, self.budget(query::BUDGET))?;
        let spans = found
            .spans
            .iter()
            .map(|s| Shown {
                trace_id: Some(super::hex(&s.trace_id)),
                project: Some(self.slug(s.project_id)),
                end: Some(time::rfc3339(s.end)),
                ..Shown::of(s)
            })
            .collect();
        Ok(SearchView {
            spans,
            read: Read::of(found.cold.as_ref(), found.unscanned_to),
        })
    }

    /// Span stats of `project` over the window, grouped `by`.
    pub fn stats(
        &self,
        project: Option<&str>,
        (since, until): (Option<&str>, Option<&str>),
        filter: &Filter<'_>,
        (by, sort, top): (&str, Sort, usize),
    ) -> Result<StatsView> {
        let project = self.project(project)?;
        let (since, until) = self.window(project, since, until)?;
        let by = query::By::parse(by).map_err(|e| anyhow!(e))?;
        let slugs = by == query::By::Project;
        let q = query::StatsQuery {
            project,
            since,
            until,
            text: filter.text()?,
            by,
            sort: match sort {
                Sort::P95 => query::Sort::P95,
                Sort::Count => query::Sort::Count,
                Sort::ErrorRate => query::Sort::ErrorRate,
                Sort::Total => query::Sort::Total,
            },
            top,
            values: Vec::new(),
            kept: self.kept.clone(),
        };
        let stats = query::stats_for(&self.root(), &q, self.budget(query::BUDGET))?;
        let groups = stats.groups.iter().map(|g| self.group(g, slugs)).collect();
        Ok(StatsView {
            total: stats.total,
            groups,
            other: stats.other,
            missing: stats.missing,
            distinct: stats.distinct,
            capped: stats.capped,
            sample_rate: stats.sample_rate.map(SampleRate::of),
            read: Read::of(stats.cold.as_ref(), stats.unscanned_to),
            note: match (stats.sample_rate, stats.total) {
                (Some(_), _) => NOTE_RATED,
                (None, 0) => NOTE,
                (None, _) => NOTE_UNRATED,
            },
        })
    }

    fn group(&self, g: &query::Group, slugs: bool) -> Group {
        let value = match &g.key {
            Key::Num(n) if slugs => self.slug(n.cast_signed()),
            Key::Num(n) => n.to_string(),
            Key::Text(t) => t.to_string(),
        };
        #[expect(
            clippy::cast_precision_loss,
            reason = "a rate rounded to four decimals"
        )]
        let rate = if g.count == 0 {
            0.0
        } else {
            (g.errors as f64 / g.count as f64 * 10_000.0).round() / 10_000.0
        };
        Group {
            value,
            count: g.count,
            up_to: g.up_to,
            errors: g.errors,
            error_rate: rate,
            p50_ms: ms(g.p50),
            p95_ms: ms(g.p95),
            p99_ms: ms(g.p99),
            max_ms: ms(g.max),
            total_ms: ms(u64::try_from(g.total).unwrap_or(u64::MAX)),
            partial: g.partial,
        }
    }
}
