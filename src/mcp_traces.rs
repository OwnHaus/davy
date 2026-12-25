//! The trace tools on `/mcp`: `get_trace`, `search_spans` and
//! `span_stats`. Each answers what
//! [`crate::traces::view`] builds, as `davy trace` and `davy traces` do.
//! See "MCP tools" under "Traces" in docs/design.md.

use super::{Reply, Tools, json};
use crate::{
    time,
    traces::view::{self, Filter, Order, Reader, Sort},
};
use rmcp::{handler::server::wrapper::Parameters, schemars::JsonSchema, tool, tool_router};
use serde::Deserialize;

/// What `schema` says of spans.
pub(super) const SPAN_NOTES: &str = "
Spans are not in SQL. Use get_trace for one trace, search_spans to find spans and span_stats for latency and failures per group. Their query is the log syntax over these fields:
- name, op, service (the whole value, exact case, no *, e.g. name:\"POST /checkout\" or service:api)
- release, environment (a span's sentry.release and sentry.environment, the whole value, exact case, no *, at most 200 characters, e.g. release:\"shop@1.5.0\" or environment: IN [production staging]; attributes.sentry.release searches the release's words instead)
- attributes.<key> (full text in one attribute, e.g. attributes.http.route:\"/orders\"; a dot in the key needs no escape; no attributes.<key>:*, span_stats counts the spans without the key as missing)
- status:error, status:ok or status:unset; kind:server, client, internal, producer, consumer or unspecified; segment:true (the root span of each service's part of a trace)
- duration with a unit of ns, us, ms, s, m or h and a comparison, e.g. duration:>200ms or duration:[1s TO 5s]
Combine with AND, OR, NOT and parentheses: a query has at most 1000 characters and at most 64 opening parentheses and NOTs together. The project, the time and the trace id are arguments, not fields: project, since, until, and get_trace.
span_stats groups by name, service, op, project, release, environment or attributes.<path>; by attributes.sentry.release or attributes.sentry.environment is the same as by release or environment. A day of spans written before this Davy kept release and environment as fields answers the same, slower, until it turns cold, and so does a day that held more than 10,000 distinct releases or environments.
project_status gives last_span, the end of the project's newest span in nanoseconds, null before the first, left out when the read failed or was cut before it found one.
issue_context gives trace, the newest event's trace in brief: root, spans (how many were read; 0 means none is kept, so get_trace has nothing to add), error_span (the span the event names) with path (the span names from the root down to it), and the 5 slowest spans. It reads for at most 1 s: unscanned_to or left_out there mean spans may be missing, as in get_trace. When the spans could not be read, trace has spans 0 and note says why; the rest of the context stands.";

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub(super) struct GetTrace {
    /// The trace id: 32 hex digits, as an event's contexts.trace.trace_id or a log's trace_id gives it.
    trace_id: String,
    /// A time near the trace, RFC 3339 or a duration back from now such as 2h: an event's or a log's time. Davy reads that day first.
    at: Option<String>,
    /// A span id, 16 hex digits: answer that one span with every attribute instead of the tree.
    span_id: Option<String>,
    /// Project slug: that project's spans only. Leave out for every project, as a distributed trace crosses projects.
    project: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub(super) struct SearchSpans {
    /// Span query, see schema, such as status:error AND attributes.http.route:"/orders". Leave out to match every span. At most 1000 characters and 64 opening parentheses and NOTs together.
    query: Option<String>,
    /// Project slug. Leave out to search every project.
    project: Option<String>,
    /// Only spans of this service.
    service: Option<String>,
    /// Only spans with exactly this name, case and all, such as POST /checkout.
    name: Option<String>,
    /// Only spans of this status: error, ok or unset.
    status: Option<String>,
    /// Only spans that took this long or longer, in milliseconds.
    min_duration_ms: Option<f64>,
    /// true for segments only, the root span of each service's part of a trace; false for the other spans.
    segment: Option<bool>,
    /// RFC 3339 timestamp or a duration back from now: 30m, 1h, 2d. Default 24h.
    since: Option<String>,
    /// RFC 3339 timestamp or a duration back from now. Default now.
    until: Option<String>,
    /// newest (by end, the default) or slowest (by duration).
    order: Option<Order>,
    /// 1 to 500. Default 50.
    limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub(super) struct SpanStats {
    /// Group by name (the default), service, op, project, release, environment or attributes.<path>, such as attributes.http.route, the dots escaped or not. release and environment are a span's sentry.release and sentry.environment, as attributes.sentry.release and attributes.sentry.environment are.
    by: Option<String>,
    /// Span query, see schema. Leave out to count every span. At most 1000 characters and 64 opening parentheses and NOTs together.
    query: Option<String>,
    /// Project slug. Leave out for every project.
    project: Option<String>,
    /// Only spans of this service.
    service: Option<String>,
    /// true (the default) counts segments only, the root span of each service's part of a trace, which is fast over days; false counts every span.
    segment: Option<bool>,
    /// RFC 3339 timestamp or a duration back from now: 30m, 1h, 2d. Default 24h.
    since: Option<String>,
    /// RFC 3339 timestamp or a duration back from now. Default now.
    until: Option<String>,
    /// p95 (the default), count, error_rate or total: what ranks the groups, highest first.
    sort: Option<Sort>,
    /// How many groups to list, 1 to 100. Default 20.
    top: Option<usize>,
}

#[tool_router(router = trace_router, vis = "pub(super)")]
impl Tools {
    #[tool(
        description = "One trace by id: its spans as a tree, its error events and its logs. Returns trace_id; start (RFC 3339, when its first span started); spans, depth first, each root by start and then its children by start, each with id, parent, depth, name, op, service, start_ms (from the start of the trace's first span), duration_ms (three decimals), status (error, ok or unset), kind, segment (true on the root span of each service's part), project (its slug, only when the trace holds spans of more than one project) and attributes (only on segments and failed spans), at most 500 spans, those that started first; total, the spans of the trace read; truncated when total is past them: spans (the total again) and slowest (the 20 slowest of the rest, without attributes); errors, up to 20 error events with the trace id, oldest first, with id, issue, title, span (the span id it happened in, when the event still has its payload and names a valid one) and at; logs, up to 100 logs with the trace id from an hour before its first span to an hour after its last (without spans, an hour either side of its error events, else of at), oldest first, as search_logs gives them, with logs_cold when that read cold days. Without at, Davy takes the day of the trace's newest error event, else of a log with its id, else reads the days newest first until one holds it. From that day it reads outward a day at a time while the last day read still holds a span of it, so a trace with a day that holds none of it between its days is read on one side only: pass at near the other part to read that. unscanned_to (RFC 3339), when present, means a budget (2 s for hot days, 5 s for cold files) or the store cut the read: spans that end up to then may be missing, every span that ends after it is there. left_out, when present, counts cold files or blocks that may hold the trace but failed a check or are gone: spans may be missing anywhere, so never take the trace as whole. cold, when present, says what was read of cold days, as search_logs gives it. spans [] with total 0 means no span of the trace is kept: not sampled, past retention, or cut where unscanned_to says. With span_id it returns trace_id and span instead: that span with project, end (RFC 3339) and every attribute, its span events and links included; it must be among the 500 spans the tree answers, and the error says when the read was cut or left files out. project reads one project's spans only; a project being removed is refused. Read-only."
    )]
    async fn get_trace(&self, Parameters(req): Parameters<GetTrace>) -> Reply {
        let days = self.retention.traces;
        self.blocking(move |data| {
            let r = reader(data, days)?;
            let (at, project) = (req.at.as_deref(), req.project.as_deref());
            match &req.span_id {
                Some(span) => json(&r.span(&req.trace_id, span, at, project)?),
                None => json(&r.trace(&req.trace_id, at, project)?),
            }
        })
        .await
    }

    #[tool(
        description = "Find spans that end in a time window, newest first or slowest first: the slow requests, the failed calls, the spans of one route. Returns spans, each as get_trace gives it with trace_id, project (its slug) and end (RFC 3339) in place of depth and start_ms; pass a span's trace_id to get_trace for its whole trace, with its end as at, so get_trace reads that day first and need not look for it. query is the span query of schema: name, op, service, release, environment, status, kind, segment, duration (duration:>200ms) and attributes.<key>, with AND, OR and NOT; service, name, status, min_duration_ms and segment each add one such term. since defaults to 24h and never starts before the first day the project keeps spans, or the longest any project keeps without one. limit is 1 to 500, default 50, and a larger one is cut to 500; query, service, name and status have at most 1000 characters, and query at most 64 opening parentheses and NOTs together. cold, when present, says what the search read of cold days (cold_from, cold_to, scan_ms, rows_read), as search_logs gives it; corrupt_files, corrupt_blocks, corrupt_rows or store_failed there mean files, blocks or rows were left out, so spans may be missing. unscanned_to (RFC 3339), when present, means the 5 s budget or the store cut the search: spans that end up to then may be missing, so a short or empty answer does not mean there are none; search again with until at it to read further back. A project being removed is refused. Read-only."
    )]
    async fn search_spans(&self, Parameters(req): Parameters<SearchSpans>) -> Reply {
        let days = self.retention.traces;
        self.blocking(move |data| {
            let filter = Filter {
                query: req.query.as_deref(),
                service: req.service.as_deref(),
                name: req.name.as_deref(),
                status: req.status.as_deref(),
                min_duration_ms: req.min_duration_ms,
                segment: req.segment,
            };
            let r = reader(data, days)?;
            let window = (req.since.as_deref(), req.until.as_deref());
            let order = (req.order.unwrap_or_default(), view::limit(req.limit));
            json(&r.search(req.project.as_deref(), window, &filter, order)?)
        })
        .await
    }

    #[tool(
        description = "Latency and failures of spans per group, to find what is slow or failing and since when. Returns total (spans counted); groups, the top values by sort, each with value (a name, service, op, project slug, release, environment or attribute value as text), count, errors, error_rate (failed over count, 0 to 1), p50_ms, p95_ms, p99_ms, max_ms and total_ms; other (spans with a value not listed); missing (spans without the field); distinct (how many values there were); sample_rate {low, high}, the lowest and highest rate the spans counted were kept at, the SDK's sample rate times Davy's keep rate, left out when no span was counted or some were stored before Davy kept the rate; and note. When the spans had more than 1000 values, capped is 1000, distinct is left out, a count may be a lower bound with up_to its upper bound, other is an upper bound, and partial on a group means it was dropped and came back, so its numbers but up_to are of the spans seen since. segment defaults to true: segments only, the root span of each service's part of a trace, fast over days; pass false to count every span, which reads far more. Counts are of the spans stored, never scaled by a sample rate: count / high to count / low estimates the spans sent. A span whose SDK sent no rate counts as 1, so the estimate is then a lower bound. Percentiles may be off by 1%. since defaults to 24h and never starts before the first day the project keeps spans. cold, when present, says what was read of cold days, as search_logs gives it; corrupt_files, corrupt_blocks, corrupt_rows or store_failed there mean files, blocks or rows were left out, so spans may be missing from every number. unscanned_to (RFC 3339), when present, means the 5 s budget or the store cut the read: spans that end up to then may be missing from every number, so narrow the window or the query. top is 1 to 100, larger is cut to 100; query and service have at most 1000 characters, and query at most 64 opening parentheses and NOTs together. A project being removed is refused. Read-only."
    )]
    async fn span_stats(&self, Parameters(req): Parameters<SpanStats>) -> Reply {
        let days = self.retention.traces;
        self.blocking(move |data| {
            let filter = Filter {
                query: req.query.as_deref(),
                service: req.service.as_deref(),
                segment: Some(req.segment.unwrap_or(true)).filter(|s| *s),
                ..Filter::default()
            };
            let r = reader(data, days)?;
            let window = (req.since.as_deref(), req.until.as_deref());
            let by = req.by.as_deref().unwrap_or("name");
            let group = (by, req.sort.unwrap_or_default(), view::top(req.top));
            json(&r.stats(req.project.as_deref(), window, &filter, group)?)
        })
        .await
    }
}

/// The span reader of each tool. In tests every read has an hour, so a
/// loaded machine cuts no read of the fixture short.
fn reader(data: &std::path::Path, days: crate::retention::Days) -> anyhow::Result<Reader> {
    let r = Reader::open(data, days, time::now_ns())?;
    #[cfg(test)]
    let r = r.with_budget(std::time::Duration::from_secs(3_600));
    Ok(r)
}

#[cfg(test)]
#[path = "mcp_traces_tests.rs"]
mod tests;
