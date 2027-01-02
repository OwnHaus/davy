//! The `metric_stats` answer as JSON: a group's key by its `by` keys,
//! each value as `[time, value]` with the bound of a percentile that is
//! not exact, and the exemplar's ids in hex.

use super::{Agg, Bound, Kind, Map, NOTE, STEPS, Serialize, Value, at, stats};
use crate::text;

/// A `metric_stats` answer.
#[derive(Debug, Serialize)]
pub struct StatsAnswer {
    pub name: String,
    pub kind: Option<&'static str>,
    pub unit: String,
    pub agg: &'static str,
    pub from: String,
    pub to: String,
    /// The step's word, `none` for one number a group.
    pub step: &'static str,
    pub groups: Vec<GroupOut>,
    pub other: Option<GroupOut>,
    pub series: usize,
    pub rows: u64,
    pub partial: bool,
    pub unscanned_to: Option<String>,
    pub overflow: u64,
    pub shared: bool,
    pub writers: u64,
    pub from_buckets: Option<&'static str>,
    pub no_buckets: u64,
    pub skipped: u64,
    pub at_least: Vec<&'static str>,
    pub at_most: Vec<&'static str>,
    pub unbounded: Vec<&'static str>,
    pub note: &'static str,
}

/// One group, or the groups past the limit.
#[derive(Debug, Serialize)]
pub struct GroupOut {
    /// Each `by` key with the group's value, null for series without it.
    pub key: Map<String, Value>,
    pub total: Option<f64>,
    /// How `total` bounds the value, when it is not exact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bound: Option<&'static str>,
    /// `[time, value]`, or `[time, value, bound]` when not exact.
    pub values: Vec<Value>,
    pub exemplar: Option<ExemplarOut>,
}

/// The trace of a group's exemplar, for `get_trace`.
#[derive(Debug, Serialize)]
pub struct ExemplarOut {
    pub trace_id: String,
    pub span_id: Option<String>,
    pub value: f64,
}

/// The word of a bound that is not exact.
fn bound(b: Bound) -> Option<&'static str> {
    match b {
        Bound::Exact => None,
        Bound::AtLeast => Some("at_least"),
        Bound::AtMost => Some("at_most"),
        Bound::Unbounded => Some("unbounded"),
    }
}

fn aggs(list: &[Agg]) -> Vec<&'static str> {
    list.iter().map(|a| a.as_str()).collect()
}

/// The word of `step`, seconds.
fn step(step: Option<i64>) -> &'static str {
    step.and_then(|s| STEPS.iter().find(|(secs, _)| *secs == s))
        .map_or("none", |(_, name)| name)
}

impl GroupOut {
    fn new(g: stats::Group, by: &[String]) -> Self {
        let key = by
            .iter()
            .zip(g.key)
            .map(|(k, v)| (k.clone(), v.map_or(Value::Null, Value::String)))
            .collect();
        let values = g
            .values
            .iter()
            .map(|r| match bound(r.bound) {
                None => serde_json::json!([at(r.at), r.value]),
                Some(b) => serde_json::json!([at(r.at), r.value, b]),
            })
            .collect();
        Self {
            key,
            total: g.total.map(|t| t.value),
            total_bound: g.total.and_then(|t| bound(t.bound)),
            values,
            exemplar: g.exemplar.map(|e| ExemplarOut {
                trace_id: text::hex(&e.trace_id()),
                span_id: e.span_id().map(|s| text::hex(&s)),
                value: e.value(),
            }),
        }
    }
}

impl StatsAnswer {
    pub(super) fn new(s: stats::Stats, by: &[String]) -> Self {
        Self {
            name: s.name,
            kind: s.kind.map(Kind::as_str),
            unit: s.unit,
            agg: s.agg.as_str(),
            from: at(s.from),
            to: at(s.to),
            step: step(s.step),
            groups: s.groups.into_iter().map(|g| GroupOut::new(g, by)).collect(),
            other: s.other.map(|g| GroupOut::new(g, by)),
            series: s.series,
            rows: s.rows,
            partial: s.partial,
            unscanned_to: s.unscanned_to.map(at),
            overflow: s.overflow,
            shared: s.shared,
            writers: s.writers,
            from_buckets: s.from_buckets,
            no_buckets: s.no_buckets,
            skipped: s.skipped,
            at_least: aggs(&s.at_least),
            at_most: aggs(&s.at_most),
            unbounded: aggs(&s.unbounded),
            note: NOTE,
        }
    }
}
