//! A trace by id, as `get_trace` answers it: the tree of its spans, its
//! error events and its logs.

use super::{Missing, Read, Reader, Shown, span_id, trace_id};
use crate::{
    logs::{
        self,
        store::{LogHit, LogQuery, cold::ColdNote, search_for},
    },
    time,
    traces::{
        MAX_AHEAD, hex,
        store::{StoredSpan, query},
    },
};
use anyhow::Result;
use rusqlite::{params, types::Value};
use serde::Serialize;
use std::{collections::HashMap, time::Duration};

/// How long the search for a log of the trace may read cold days when
/// nothing else names its day.
const HINT_BUDGET: Duration = Duration::from_secs(1);
/// Logs a trace answers with at most.
pub const LOGS: usize = 100;
/// Error events a trace answers with at most.
pub const ERRORS: i64 = 20;
const HOUR_NS: i64 = 3_600 * 1_000_000_000;

/// What `get_trace` answers.
#[derive(Debug, PartialEq, Serialize)]
pub struct TraceView {
    pub trace_id: String,
    /// When its first span answered started, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// The tree, depth first: each root by start, then its children.
    pub spans: Vec<Shown>,
    /// Spans of the trace read.
    pub total: u64,
    /// When `total` is past the spans answered: the slowest of the rest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<Truncated>,
    pub errors: Vec<Error>,
    /// Logs with the trace id, oldest first.
    pub logs: Vec<LogHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logs_cold: Option<ColdNote>,
    #[serde(flatten)]
    pub read: Read,
    /// Cold files or blocks that may hold spans of the trace and were left
    /// out: spans may be missing anywhere.
    #[serde(skip_serializing_if = "is_zero")]
    pub left_out: u64,
    /// The window the logs were read from, in nanoseconds, both included;
    /// none when nothing gave the trace a time. The trace page links its
    /// log search to it; the tools leave it out.
    #[serde(skip)]
    pub logs_range: Option<(i64, i64)>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Truncated {
    pub spans: u64,
    pub slowest: Vec<Shown>,
}

/// An error event of the trace.
#[derive(Debug, PartialEq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "TraceError"))]
pub struct Error {
    /// The event id.
    pub id: String,
    pub issue: i64,
    pub title: String,
    /// The span it happened in, when the event names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub span: Option<String>,
    pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub project: Option<String>,
}

/// One span of a trace with every attribute.
#[derive(Debug, PartialEq, Serialize)]
pub struct SpanView {
    pub trace_id: String,
    pub span: Shown,
    #[serde(flatten)]
    pub read: Read,
    #[serde(skip_serializing_if = "is_zero")]
    pub left_out: u64,
}

impl Reader {
    /// The trace `id` of `project`, every project without one, read from
    /// the day of `at`, else of its newest error event, else of a log
    /// with its id.
    pub fn trace(&self, id: &str, at: Option<&str>, project: Option<&str>) -> Result<TraceView> {
        let trace = trace_id(id)?;
        let project = self.project(project)?;
        let at = self.hint(trace, at, project)?;
        let found = self.lookup(trace, at, project)?;
        let errors = self.errors(trace, project)?;
        let multi = found
            .spans
            .iter()
            .chain(&found.slowest)
            .any(|s| Some(s.project_id) != found.spans.first().map(|f| f.project_id));
        let first = found.spans.iter().map(start).min();
        let last = found
            .spans
            .iter()
            .chain(&found.slowest)
            .map(|s| s.end)
            .max();
        let around = match (first, last) {
            (Some(f), Some(l)) => Some((f, l)),
            _ => errors_around(&errors).or_else(|| at.map(|a| (a, a))),
        };
        // From an hour before the trace to an hour after it.
        let logs_range =
            around.map(|(from, to)| (from.saturating_sub(HOUR_NS), to.saturating_add(HOUR_NS)));
        let (logs, logs_cold) = match logs_range {
            Some(range) => self.logs(trace, project, range)?,
            None => (Vec::new(), None),
        };
        let t0 = first.unwrap_or(0);
        let place = |s: &StoredSpan| Shown {
            project: multi.then(|| self.slug(s.project_id)),
            start_ms: Some(ms_between(t0, start(s))),
            ..Shown::of(s)
        };
        let truncated = (found.total > found.spans.len() as u64).then(|| Truncated {
            spans: found.total,
            slowest: found.slowest.iter().map(place).collect(),
        });
        Ok(TraceView {
            trace_id: hex(&trace),
            start: first.map(time::rfc3339),
            spans: tree(&found.spans, &place),
            total: found.total,
            truncated,
            errors,
            logs,
            logs_cold,
            read: Read::of(found.cold.as_ref(), found.unscanned_to),
            left_out: found.left_out,
            logs_range,
        })
    }

    /// Span `span` of trace `id`, with every attribute.
    pub fn span(
        &self,
        id: &str,
        span: &str,
        at: Option<&str>,
        project: Option<&str>,
    ) -> Result<SpanView> {
        let trace = trace_id(id)?;
        let wanted = span_id(span)?;
        let project = self.project(project)?;
        let at = self.hint(trace, at, project)?;
        let found = self.lookup(trace, at, project)?;
        let s = found
            .spans
            .iter()
            .find(|s| s.span_id == wanted)
            .ok_or_else(|| Missing(not_found(wanted, trace, &found)))?;
        let attributes = (!s.attributes.is_empty()).then(|| s.attributes.clone());
        Ok(SpanView {
            trace_id: hex(&trace),
            span: Shown {
                project: Some(self.slug(s.project_id)),
                end: Some(time::rfc3339(s.end)),
                attributes,
                ..Shown::of(s)
            },
            read: Read::of(found.cold.as_ref(), found.unscanned_to),
            left_out: found.left_out,
        })
    }

    pub(super) fn lookup(
        &self,
        trace: [u8; 16],
        at: Option<i64>,
        project: Option<i64>,
    ) -> Result<query::Trace> {
        let q = query::TraceQuery {
            trace,
            project,
            at,
            kept: self.kept.clone(),
        };
        query::trace_for(
            &self.root(),
            &q,
            self.budget(query::HOT_BUDGET),
            self.budget(query::BUDGET),
        )
    }

    /// A time near the trace: `at`, else its newest error event, else its
    /// newest log, none when nothing names one.
    fn hint(&self, trace: [u8; 16], at: Option<&str>, project: Option<i64>) -> Result<Option<i64>> {
        if let Some(at) = at {
            return time::instant(at, self.now)
                .map(Some)
                .map_err(anyhow::Error::msg);
        }
        let newest: Option<i64> = self.c.query_row(
            "SELECT max(timestamp) FROM events WHERE trace_id=?1
             AND project_id NOT IN (SELECT id FROM removed_projects)
             AND (?2 IS NULL OR project_id=?2)",
            params![hex(&trace), project],
            |r| r.get(0),
        )?;
        if let Some(ms) = newest {
            return Ok(Some(ms.saturating_mul(1_000_000)));
        }
        let q = LogQuery {
            project,
            since: self.kept.since(project),
            until: self.now.saturating_add(MAX_AHEAD),
            min_level: None,
            text: Some(format!("trace_id:{}", hex(&trace))),
            pattern: None,
            limit: 1,
            skip: 0,
        };
        let found = search_for(&logs::dir(&self.data), &q, self.budget(HINT_BUDGET))?;
        Ok(found.hits.first().map(|h| h.timestamp_ns))
    }

    /// The error events of the trace, oldest first, none of a project
    /// being removed. The inner query picks them, so only those few
    /// payloads are read; the span each names is kept only when it is a
    /// span id, as the sender may put anything there.
    fn errors(&self, trace: [u8; 16], project: Option<i64>) -> Result<Vec<Error>> {
        let mut q = self.c.prepare(
            "SELECT e.event_id, e.issue_id, i.title, e.timestamp, e.project_id,
                    json_extract(payload_json(e.payload), '$.contexts.trace.span_id')
             FROM (SELECT id FROM events
                   WHERE trace_id=?1
                   AND project_id NOT IN (SELECT id FROM removed_projects)
                   AND (?2 IS NULL OR project_id=?2)
                   ORDER BY timestamp, id LIMIT ?3) picked
             JOIN events e ON e.id = picked.id
             JOIN issues i ON i.id = e.issue_id
             ORDER BY e.timestamp, e.id",
        )?;
        let rows = q.query_map(params![hex(&trace), project, ERRORS], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Value>(5)?,
            ))
        })?;
        let rows: Vec<_> = rows.collect::<Result<_, _>>()?;
        let multi = rows.iter().any(|r| r.4 != rows[0].4);
        Ok(rows
            .into_iter()
            .map(|(id, issue, title, at, p, span)| Error {
                id,
                issue,
                title,
                span: match span {
                    Value::Text(t) => crate::traces::span_id(&t).map(|s| hex(&s)),
                    _ => None,
                },
                at: time::rfc3339_ms(at),
                project: multi.then(|| self.slug(p)),
            })
            .collect())
    }

    /// The logs with the trace id from `from` to `to`, oldest first.
    fn logs(
        &self,
        trace: [u8; 16],
        project: Option<i64>,
        (from, to): (i64, i64),
    ) -> Result<(Vec<LogHit>, Option<ColdNote>)> {
        let q = LogQuery {
            project,
            since: from,
            until: to,
            min_level: None,
            text: Some(format!("trace_id:{}", hex(&trace))),
            pattern: None,
            limit: LOGS,
            skip: 0,
        };
        let found = search_for(&logs::dir(&self.data), &q, self.budget(query::BUDGET))?;
        Ok((found.hits, found.cold.as_ref().map(ColdNote::from)))
    }
}

pub(super) fn start(s: &StoredSpan) -> i64 {
    s.end.saturating_sub_unsigned(s.duration)
}

fn ms_between(from: i64, to: i64) -> f64 {
    super::ms(to.saturating_sub(from).max(0).cast_unsigned())
}

/// Why span `wanted` of `trace` is not among those `found` answered with
/// attributes: past the cap, or in a part of the trace not read.
fn not_found(wanted: [u8; 8], trace: [u8; 16], found: &query::Trace) -> String {
    let past = if found.total > found.spans.len() as u64 {
        ": a span past them is named in truncated.slowest without its attributes"
    } else {
        ""
    };
    let cut = found.unscanned_to.map_or_else(String::new, |to| {
        format!(
            "; the read was cut at {}, so it may be in the part not read",
            time::rfc3339(to)
        )
    });
    let left_out = if found.left_out > 0 {
        format!(
            "; {} cold files or blocks that may hold it were left out",
            found.left_out
        )
    } else {
        String::new()
    };
    format!(
        "no span {} among the {} spans of trace {} answered with attributes{past}{cut}{left_out}",
        hex(&wanted),
        found.spans.len(),
        hex(&trace),
    )
}

fn errors_around(errors: &[Error]) -> Option<(i64, i64)> {
    let at = |e: &Error| time::instant(&e.at, 0).ok();
    let times: Vec<i64> = errors.iter().filter_map(at).collect();
    Some((*times.iter().min()?, *times.iter().max()?))
}

/// `spans`, by start, as a tree depth first: each root, a span whose
/// parent is not among them, then its children by start. A span on a
/// loop of parents, which no root reaches, is a root too.
fn tree(spans: &[StoredSpan], place: &dyn Fn(&StoredSpan) -> Shown) -> Vec<Shown> {
    let at: HashMap<[u8; 8], usize> = spans
        .iter()
        .enumerate()
        .map(|(i, s)| (s.span_id, i))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); spans.len()];
    let mut roots = Vec::new();
    for (i, s) in spans.iter().enumerate() {
        match s.parent_span_id.and_then(|p| at.get(&p)) {
            Some(&p) if p != i => children[p].push(i),
            _ => roots.push(i),
        }
    }
    let mut seen = vec![false; spans.len()];
    let mut out = Vec::with_capacity(spans.len());
    let walk = |root: usize, out: &mut Vec<Shown>, seen: &mut Vec<bool>| {
        let mut stack = vec![(root, 0)];
        while let Some((i, depth)) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            out.push(Shown {
                depth: Some(depth),
                ..place(&spans[i])
            });
            stack.extend(children[i].iter().rev().map(|&c| (c, depth + 1)));
        }
    };
    for r in roots {
        walk(r, &mut out, &mut seen);
    }
    for i in 0..spans.len() {
        if !seen[i] {
            walk(i, &mut out, &mut seen);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{not_found, query};

    fn found(total: u64, unscanned_to: Option<i64>, left_out: u64) -> query::Trace {
        query::Trace {
            spans: Vec::new(),
            total,
            slowest: Vec::new(),
            cold: None,
            unscanned_to,
            left_out,
        }
    }

    #[test]
    fn a_span_not_found_says_what_may_hide_it() {
        let (wanted, trace) = ([7; 8], [0x4b; 16]);
        let plain = "no span 0707070707070707 among the 0 spans of trace 4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b answered with attributes";
        assert_eq!(not_found(wanted, trace, &found(0, None, 0)), plain);
        assert_eq!(
            not_found(wanted, trace, &found(3, Some(1_795_164_121_000_000_000), 2)),
            format!(
                "{plain}: a span past them is named in truncated.slowest without its attributes; \
                 the read was cut at 2026-11-20T08:42:01Z, so it may be in the part not read; \
                 2 cold files or blocks that may hold it were left out"
            )
        );
    }
}
