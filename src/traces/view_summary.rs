//! The trace of an issue's newest event in a few lines, as
//! `issue_context` answers it: its root, the span the error happened in
//! and the path to it, and the slowest spans. See "issue_context" under
//! "Traces" in docs/design.md.

use super::{Read, Reader, ms, span_id, status, trace::start, trace_id};
use crate::traces::{hex, store::StoredSpan};
use anyhow::Result;
use serde::Serialize;
use std::collections::HashMap;

/// Slowest spans a summary names.
pub const SLOWEST: usize = 5;

/// The trace of an event: `spans` 0 means none of it is kept, so there is
/// nothing to ask `get_trace` for.
#[derive(Debug, PartialEq, Serialize)]
pub struct TraceSummary {
    pub trace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<Brief>,
    /// Spans of the trace read.
    pub spans: u64,
    /// The span the event names, when it is among those read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_span: Option<Brief>,
    /// The names from the root down to `error_span`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub slowest: Vec<Brief>,
    /// The tool that answers the whole trace, when there is one to read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more: Option<&'static str>,
    #[serde(flatten)]
    pub read: Read,
    #[serde(skip_serializing_if = "is_zero")]
    pub left_out: u64,
    /// Why no span was read, when the read failed: the rest of the
    /// context stands.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl TraceSummary {
    /// The summary of trace `id` whose spans were not read, for `why`.
    pub fn unread(id: &str, why: &anyhow::Error) -> Self {
        Self {
            trace_id: id.to_owned(),
            root: None,
            spans: 0,
            error_span: None,
            path: Vec::new(),
            slowest: Vec::new(),
            more: None,
            read: Read::default(),
            left_out: 0,
            note: Some(format!("the spans were not read: {why}")),
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A span in a word: its name and duration, with what the place it is
/// named in needs.
#[derive(Debug, PartialEq, Serialize)]
pub struct Brief {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub duration_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<&'static str>,
}

impl Brief {
    fn of(s: &StoredSpan) -> Self {
        Self {
            id: None,
            name: s.name.clone(),
            service: None,
            duration_ms: ms(s.duration),
            status: None,
        }
    }
}

impl Reader {
    /// The trace `id` read from the day of `at` (ns), with the span
    /// `span` the event names; every project's spans, as a trace crosses
    /// them, none of a project being removed.
    pub fn summary(&self, id: &str, at: i64, span: Option<&str>) -> Result<TraceSummary> {
        let trace = trace_id(id)?;
        let found = self.lookup(trace, Some(at), None)?;
        let mut summary = TraceSummary {
            trace_id: hex(&trace),
            root: None,
            spans: found.total,
            error_span: None,
            path: Vec::new(),
            slowest: Vec::new(),
            more: None,
            read: Read::of(found.cold.as_ref(), found.unscanned_to),
            left_out: found.left_out,
            note: None,
        };
        let by_id: HashMap<[u8; 8], &StoredSpan> =
            found.spans.iter().map(|s| (s.span_id, s)).collect();
        let parent = |s: &StoredSpan| s.parent_span_id.and_then(|p| by_id.get(&p).copied());
        let root = found
            .spans
            .iter()
            .filter(|s| parent(s).is_none())
            .min_by_key(|s| (start(s), s.span_id));
        let Some(root) = root else {
            return Ok(summary);
        };
        summary.root = Some(Brief {
            service: root.service.clone(),
            status: Some(status(root.status)),
            ..Brief::of(root)
        });
        let named = span.and_then(|s| span_id(s).ok());
        if let Some(s) = named.and_then(|w| by_id.get(&w).copied()) {
            summary.error_span = Some(Brief {
                id: Some(hex(&s.span_id)),
                ..Brief::of(s)
            });
            // Up from the span, as far as there are spans, a loop of
            // parents cut where it closes.
            let mut path = vec![s];
            while let Some(p) = parent(path[path.len() - 1]) {
                if path.len() > by_id.len() || path.iter().any(|q| q.span_id == p.span_id) {
                    break;
                }
                path.push(p);
            }
            summary.path = path.iter().rev().map(|s| s.name.clone()).collect();
        }
        let mut slowest: Vec<&StoredSpan> = found.spans.iter().chain(&found.slowest).collect();
        slowest.sort_by_key(|s| (std::cmp::Reverse(s.duration), start(s), s.span_id));
        summary.slowest = slowest.into_iter().take(SLOWEST).map(Brief::of).collect();
        summary.more = Some("get_trace");
        Ok(summary)
    }
}
