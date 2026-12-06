//! The reads of the trace page, under `--unstable-traces` only: a trace by
//! id and one span of it, built by `traces::view` as `get_trace` builds
//! them, so the page shows the spans the tools answer. Without the flag
//! the routes are not there and `/ui/api/traces/...` answers as any
//! unknown route does.

use super::{
    Refusal,
    issues::{LogLine, Query, Reads},
    json,
    logs::ColdCut,
};
use crate::{
    http::internal,
    logs::store::cold::ColdNote,
    retention::{Days, Defaults},
    time,
    traces::view::{self, Error, Missing, Reader, Shown, TraceView, Truncated},
};
use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, Uri},
    response::Response,
    routing::get,
};
use serde::Serialize;
use std::sync::Arc;

/// Logs of a trace are read from an hour before its first span to an
/// hour after its last, as `get_trace` reads them.
const HOUR_NS: i64 = 3_600 * 1_000_000_000;

/// The budget of each read: the reads' own defaults, and in tests an hour,
/// so a loaded machine cuts no read of the fixture short.
#[cfg(not(test))]
const BUDGET: Option<std::time::Duration> = None;
#[cfg(test)]
const BUDGET: Option<std::time::Duration> = Some(std::time::Duration::from_secs(3_600));

/// The routes of the trace page, none without `--unstable-traces`.
pub fn routes(reads: Arc<Reads>, defaults: Defaults) -> Router {
    let Some(days) = defaults.traces else {
        return Router::new();
    };
    Router::new()
        .route("/ui/api/traces/{id}", get(trace))
        .route("/ui/api/traces/{id}/spans/{span}", get(span))
        .with_state(Arc::new(Traces { reads, days }))
}

struct Traces {
    reads: Arc<Reads>,
    /// What a project without a trace retention of its own keeps.
    days: Days,
}

/// A trace for the page: the spans of `get_trace`, its logs as the log
/// page shows them, and what the read left out.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TracePage {
    pub trace_id: String,
    /// When its first span started, RFC 3339; none when no span was found.
    pub start: Option<String>,
    /// The tree, depth first, at most 500 spans: those that started first.
    pub spans: Vec<Shown>,
    /// Spans of the trace read.
    pub total: u64,
    /// When `total` is past the spans answered: the slowest of the rest.
    pub truncated: Option<Truncated>,
    /// Up to 20 error events of the trace, oldest first.
    pub errors: Vec<Error>,
    /// Up to 100 logs with the trace id, oldest first.
    pub logs: Vec<LogLine>,
    /// The range the logs were read from, in nanoseconds, for the link to
    /// the log page; none when no span was found.
    pub logs_from: Option<String>,
    pub logs_to: Option<String>,
    /// What the read of the logs left out of cold days.
    pub logs_cut: Option<ColdCut>,
    /// When a budget ran out or the store failed: spans that end up to
    /// here may be missing, RFC 3339.
    pub unscanned_to: Option<String>,
    /// Cold files or blocks that may hold spans of the trace and were left
    /// out: spans may be missing anywhere.
    pub left_out: u64,
}

/// One span with every attribute, for the side panel.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SpanPage {
    pub trace_id: String,
    pub span: Shown,
    pub unscanned_to: Option<String>,
    pub left_out: u64,
}

async fn trace(
    State(t): State<Arc<Traces>>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, Refusal> {
    let (at, project) = asked(&uri, &id, None)?;
    let page = t
        .read(move |r| {
            let view = r.trace(&id, at.as_deref(), project.as_deref())?;
            Ok(page(view, r))
        })
        .await?;
    json(&page)
}

async fn span(
    State(t): State<Arc<Traces>>,
    Path((id, span)): Path<(String, String)>,
    uri: Uri,
) -> Result<Response, Refusal> {
    let (at, project) = asked(&uri, &id, Some(&span))?;
    let page = t
        .read(move |r| {
            let v = r.span(&id, &span, at.as_deref(), project.as_deref())?;
            Ok(SpanPage {
                trace_id: v.trace_id,
                span: v.span,
                unscanned_to: v.read.unscanned_to,
                left_out: v.left_out,
            })
        })
        .await?;
    json(&page)
}

/// The `at` hint and the project of a request, its ids and its hint
/// checked first, so a wrong one is the caller's `400` and not a read.
fn asked(
    uri: &Uri,
    id: &str,
    span: Option<&str>,
) -> Result<(Option<String>, Option<String>), Refusal> {
    let q = Query::parse(uri, &["at", "project"])?;
    view::trace_id(id).map_err(|e| Refusal::bad(e.to_string()))?;
    if let Some(span) = span {
        view::span_id(span).map_err(|e| Refusal::bad(e.to_string()))?;
    }
    if let Some(at) = q.get("at") {
        time::instant(at, time::now_ns())
            .map_err(|e| Refusal::bad(format!("at is a time near the trace: {e}")))?;
    }
    Ok((q.owned("at"), q.owned("project")))
}

impl Traces {
    /// Runs `f` on a reader of the trace directory off the async threads,
    /// holding a search place. What is not there answers `404`.
    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Reader) -> anyhow::Result<T> + Send + 'static,
    ) -> Result<T, Refusal> {
        let permit = self.reads.search_permit()?;
        let (data, days) = (self.reads.data().to_owned(), self.days);
        let task = move || {
            let _permit = permit;
            let reader = Reader::open(&data, days, time::now_ns())?;
            f(&match BUDGET {
                Some(b) => reader.with_budget(b),
                None => reader,
            })
        };
        let done = tokio::task::spawn_blocking(task).await.map_err(internal)?;
        done.map_err(|e| match e.downcast_ref::<Missing>() {
            Some(m) => Refusal::new(StatusCode::NOT_FOUND, m.0.clone()),
            None => e.into(),
        })
    }
}

/// The page of `view`, its logs named by the slugs of `r`.
fn page(view: TraceView, r: &Reader) -> TracePage {
    let first = view.start.as_deref().and_then(ns_of);
    let last = view
        .spans
        .iter()
        .chain(view.truncated.iter().flat_map(|t| &t.slowest))
        .map(|s| s.start_ms.unwrap_or(0.0) + s.duration_ms)
        .fold(0.0, f64::max);
    let range = first.map(|f| (f - HOUR_NS, f.saturating_add(ms_ns(last)) + HOUR_NS));
    TracePage {
        trace_id: view.trace_id,
        start: view.start,
        spans: view.spans,
        total: view.total,
        truncated: view.truncated,
        errors: view.errors,
        logs: view
            .logs
            .into_iter()
            .map(|h| LogLine::new(h, r.slugs()))
            .collect(),
        logs_from: range.map(|(f, _)| f.to_string()),
        logs_to: range.map(|(_, t)| t.to_string()),
        logs_cut: view.logs_cold.as_ref().and_then(cut),
        unscanned_to: view.read.unscanned_to,
        left_out: view.left_out,
    }
}

/// The cut of a cold read of logs, as the log page reads it: none when
/// the read stopped nowhere and left nothing out.
fn cut(note: &ColdNote) -> Option<ColdCut> {
    let unscanned_to = note.unscanned_to.as_deref().and_then(ns_of);
    let left = note.corrupt_files + note.corrupt_blocks > 0;
    (unscanned_to.is_some() || left).then(|| ColdCut {
        unscanned_to: unscanned_to.map(|ns| ns.to_string()),
        corrupt_rows: note.corrupt_rows,
        corrupt_blocks: note.corrupt_blocks,
        corrupt_files: note.corrupt_files,
        store_failed: note.store_failed,
    })
}

/// An RFC 3339 time as nanoseconds.
fn ns_of(rfc3339: &str) -> Option<i64> {
    time::parse(rfc3339).and_then(time::nanos)
}

/// Milliseconds as whole nanoseconds, rounded up so the range holds the
/// end of the last span.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a trace's length in ms is far inside an i64 of ns"
)]
fn ms_ns(ms: f64) -> i64 {
    (ms * 1_000_000.0).ceil() as i64
}
