//! Everything an agent needs to start fixing one issue, in one response.

use crate::{
    event::{self, ErrorEvent},
    items::user_feedback::{self, IssueFeedback},
    logs::store::{
        LogHit, LogQuery,
        cold::{self, ColdNote},
        search_for,
    },
    retention::Days,
    store,
    time::HOUR_NS,
    traces::{
        flags::Flags,
        view::{Reader, TraceSummary},
    },
};
use anyhow::{Result, anyhow};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

const SECOND_NS: i64 = 1_000_000_000;

#[derive(Debug, Serialize)]
pub struct IssueContext {
    pub issue: store::IssueDetail,
    /// `event::compact` of the newest stored event.
    pub latest_event: Option<Value>,
    pub recent_events: Vec<store::EventRow>,
    pub releases: Vec<store::ReleaseCount>,
    /// Which logs `logs` holds, in words.
    pub logs_scope: String,
    /// Oldest first.
    pub logs: Vec<LogHit>,
    /// What the log search read of cold days, as `search_logs` gives it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logs_cold: Option<ColdNote>,
    /// What users wrote about this issue's events, newest first.
    pub feedback: Vec<IssueFeedback>,
    /// The newest event's trace in brief, when the event has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceSummary>,
    /// The tickets GitHub and Linear channels opened for this issue, left
    /// out when there is none, so the answer without alert rules stays
    /// as it was.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<crate::alert::tracker::Opened>,
}

/// How long `trace` may read spans, so a trace cut short costs the rest
/// of the context nothing. In tests an hour, so a loaded machine cuts no
/// read of a fixture short.
#[cfg(not(test))]
pub const TRACE_BUDGET: Duration = Duration::from_secs(1);
#[cfg(test)]
pub const TRACE_BUDGET: Duration = Duration::from_secs(3_600);

/// Feedback rows `issue_context` returns.
const FEEDBACK: usize = 10;

/// `None` when there is no such issue. Logs come from the latest event's trace
/// within an hour either side, or from the whole project in the minute before
/// the event when it has no trace.
pub fn issue_context(c: &Connection, data: &Path, id: i64) -> Result<Option<IssueContext>> {
    with_trace(c, data, id, None)
}

/// What `davy context` takes.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// The ID that `davy issues` prints.
    pub issue_id: i64,
    #[arg(long)]
    pub data: PathBuf,
    #[command(flatten)]
    pub traces: Flags,
}

/// `davy context`: the context of the issue as JSON on `out`, with
/// `trace` read as the MCP tool reads it. Errs when there is no such
/// issue.
pub fn cli(out: &mut impl Write, args: &Args) -> Result<()> {
    let (id, data) = (args.issue_id, args.data.as_path());
    let days = args.traces.days_of(data)?;
    let c = store::open(data)?;
    let spans = spans(data, days);
    let context =
        with_trace(&c, data, id, Some(&spans))?.ok_or_else(|| anyhow!("no issue {id}"))?;
    writeln!(out, "{}", crate::text::json(&context, true)?)?;
    Ok(())
}

/// The span reader of `trace` in a context: of the data directory `data`,
/// for a server whose default trace retention is `days`, within
/// [`TRACE_BUDGET`]. One that does not open is a note in `trace`, not an
/// error of the whole context.
pub fn spans(data: &Path, days: Days) -> Result<Reader> {
    Reader::open(data, days, crate::time::now_ns()).map(|r| r.with_budget(TRACE_BUDGET))
}

/// [`issue_context`] with `trace` read by `spans`, a reader with
/// [`TRACE_BUDGET`] when the server reads spans, or why it did not open.
/// A failed span read gives `trace` with a note, not an error.
pub fn with_trace(
    c: &Connection,
    data: &Path,
    id: i64,
    spans: Option<&Result<Reader>>,
) -> Result<Option<IssueContext>> {
    let Some(issue) = store::issue(c, id)? else {
        return Ok(None);
    };
    let raw = store::payload(c, id)?;
    let span = raw
        .as_ref()
        .and_then(|v| v["contexts"]["trace"]["span_id"].as_str())
        .map(str::to_owned);
    let latest = raw.map(ErrorEvent::parse).transpose()?;
    let at_ns = latest
        .as_ref()
        .map_or(issue.last_seen_ms, |e| e.timestamp)
        .saturating_mul(1_000_000);
    let trace = latest.as_ref().and_then(|e| e.trace_id.as_deref());
    let (logs_scope, query) = logs_around(issue.project_id, at_ns, trace);
    let found = search_for(&crate::logs::dir(data), &query, cold::BUDGET)?;
    let trace = match (spans, trace) {
        (Some(r), Some(t)) => Some(summary(r, t, at_ns, span.as_deref())),
        _ => None,
    };
    Ok(Some(IssueContext {
        latest_event: latest.as_ref().map(event::compact),
        recent_events: store::recent_events(c, id)?,
        releases: store::issue_releases(c, id)?,
        issue,
        logs_scope,
        logs: found.hits,
        logs_cold: found.cold.as_ref().map(ColdNote::from),
        feedback: user_feedback::of_issue(c, id, FEEDBACK)?,
        trace,
        links: crate::alert::tracker::links(c, id)?,
    }))
}

/// The summary of trace `t`, or when the spans are not read, the trace
/// id with a note, logged.
fn summary(r: &Result<Reader>, t: &str, at_ns: i64, span: Option<&str>) -> TraceSummary {
    let read = match r {
        Ok(r) => r.summary(t, at_ns, span),
        Err(e) => Err(anyhow::anyhow!("{e}")),
    };
    read.unwrap_or_else(|e| {
        crate::self_report::warn(
            "traces",
            format_args!("the trace {t} of an issue was not read: {e:#}"),
        );
        TraceSummary::unread(t, &e)
    })
}

/// The logs that tell what led to an event of `project` at `at_ns`, and
/// which logs those are, in words: the event's trace within an hour either
/// side, or the whole project in the minute before when it has no trace.
pub fn logs_around(project: i64, at_ns: i64, trace: Option<&str>) -> (String, LogQuery) {
    match trace {
        Some(trace) => (
            format!("trace {trace}, one hour either side of the event"),
            LogQuery {
                project: Some(project),
                since: at_ns.saturating_sub(HOUR_NS),
                until: at_ns.saturating_add(HOUR_NS),
                min_level: None,
                text: Some(format!("trace_id:{trace}")),
                pattern: None,
                limit: 50,
                skip: 0,
            },
        ),
        None => (
            "project, 60 seconds before to 10 seconds after the event".to_owned(),
            LogQuery {
                project: Some(project),
                since: at_ns.saturating_sub(60 * SECOND_NS),
                until: at_ns.saturating_add(10 * SECOND_NS),
                min_level: None,
                text: None,
                pattern: None,
                limit: 30,
                skip: 0,
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store_with(event: Value) -> (PathBuf, Connection) {
        let data = crate::test_support::scratch("context");
        let c = store::open(&data).unwrap();
        store::create_project(&c, "api").unwrap();
        store::insert(&c, 1, &ErrorEvent::parse(event).unwrap()).unwrap();
        (data, c)
    }

    fn fixture_event() -> Value {
        let body = crate::test_support::fixture("sentry-node-10/4.body");
        let envelope = crate::envelope::Envelope::parse(&body).unwrap();
        serde_json::from_slice(envelope.items[0].payload).unwrap()
    }

    #[test]
    fn context_of_a_node_error_has_source_runtime_and_trace_scope() {
        let (data, c) = store_with(fixture_event());
        let ctx = issue_context(&c, &data, 1).unwrap().unwrap();
        let ctx = serde_json::to_value(ctx).unwrap();
        assert_eq!(ctx["issue"]["project"], "api");
        assert_eq!(ctx["issue"]["status"], "unresolved");
        let event = &ctx["latest_event"];
        assert_eq!(event["timestamp"], "2026-11-20T08:42:01.048Z");
        assert_eq!(event["release"], "e2e@1.0.0");
        assert_eq!(
            event["runtime"],
            json!({"name": "node", "version": "v24.22.2"})
        );
        assert_eq!(event["user"], json!({"id": "user-42"}));
        let frames = &event["exceptions"][0]["frames"];
        assert_eq!(frames[1]["function"], "Server.?");
        assert_eq!(frames[1]["context_line"], "    JSON.parse('{nope')");
        assert_eq!(
            frames[2],
            json!({"filename": "<anonymous>", "module": "<anonymous>", "function": "JSON.parse", "in_app": false})
        );
        assert_eq!(event["exceptions"][0]["handled"], true);
        assert_eq!(
            ctx["releases"],
            json!([{"release": "e2e@1.0.0", "events": 1, "last_seen": "2026-11-20T08:42:01.048Z"}])
        );
        assert_eq!(
            ctx["recent_events"][0]["trace_id"],
            "f9e1079522134d8194d62046d471f90c"
        );
        assert_eq!(
            ctx["logs_scope"],
            "trace f9e1079522134d8194d62046d471f90c, one hour either side of the event"
        );
        assert_eq!(ctx["logs"], json!([]));
    }

    #[test]
    fn context_names_the_open_tickets_of_the_issue_and_no_key_when_there_is_none() {
        let (data, c) = store_with(fixture_event());
        let ctx = serde_json::to_value(issue_context(&c, &data, 1).unwrap().unwrap()).unwrap();
        assert_eq!(ctx.get("links"), None);
        c.execute_batch(
            "INSERT INTO issue_links(issue_id,channel_id,kind,state,url,external_id,created_at,created_by) VALUES
               (1,1,'github','open','https://github.com/acme/shop/issues/482','#482',1795164121000,'rule 7'),
               (1,2,'linear','opening',NULL,NULL,1795164121000,'rule 7');",
        )
        .unwrap();
        let ctx = serde_json::to_value(issue_context(&c, &data, 1).unwrap().unwrap()).unwrap();
        assert_eq!(
            ctx["links"],
            json!([{
                "tracker": "github",
                "url": "https://github.com/acme/shop/issues/482",
                "id": "#482",
                "opened_at": "2026-11-20T08:42:01Z",
            }])
        );
    }

    #[test]
    fn context_keeps_the_innermost_frames_and_the_last_breadcrumbs() {
        let frames: Vec<Value> = (0..40)
            .map(
                |i| json!({"function": format!("f{i}"), "in_app": false, "context_line": "hidden"}),
            )
            .collect();
        let breadcrumbs: Vec<Value> = (0..25)
            .map(|i| json!({"message": format!("b{i}"), "timestamp": 1_795_164_121}))
            .collect();
        let (data, c) = store_with(json!({
            "exception": {"values": [{"type": "Error", "stacktrace": {"frames": frames}}]},
            "breadcrumbs": {"values": breadcrumbs},
        }));
        let ctx = serde_json::to_value(issue_context(&c, &data, 1).unwrap().unwrap()).unwrap();
        let event = &ctx["latest_event"];
        let frames = event["exceptions"][0]["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 30);
        assert_eq!(frames[0], json!({"function": "f10", "in_app": false}));
        let crumbs = event["breadcrumbs"].as_array().unwrap();
        assert_eq!(crumbs.len(), 20);
        assert_eq!(
            crumbs[0],
            json!({"message": "b5", "timestamp": "2026-11-20T08:42:01Z"})
        );
        assert_eq!(
            ctx["logs_scope"],
            "project, 60 seconds before to 10 seconds after the event"
        );
    }

    #[test]
    fn a_span_read_that_failed_leaves_a_note_and_the_rest_of_the_context() {
        use crate::traces::{hex, view::fixture};
        let end = crate::time::now_ns() - 3_600_000_000_000;
        let data = fixture::data("context-spans-failed", end);
        let c = store::open(&data).unwrap();
        let failed: Result<Reader> = Err(anyhow::anyhow!("the span index is locked"));
        let ctx = with_trace(&c, &data, 1, Some(&failed)).unwrap().unwrap();
        let ctx = serde_json::to_value(ctx).unwrap();
        assert_eq!(
            ctx["trace"],
            json!({
                "trace_id": hex(&fixture::CHECKOUT),
                "spans": 0,
                "note": "the spans were not read: the span index is locked",
            })
        );
        assert_eq!(ctx["issue"]["project"], "api");
        assert_eq!(ctx["logs"][0]["message"], "lock wait on orders");
    }

    #[test]
    fn davy_context_gives_the_trace() {
        use crate::traces::{flags::Flags, hex, view::fixture};
        let end = crate::time::now_ns() - 3_600_000_000_000;
        let data = fixture::data("context-cli-trace", end);
        let run = |traces| {
            let args = Args {
                issue_id: 1,
                data: data.clone(),
                traces,
            };
            let mut out = Vec::new();
            cli(&mut out, &args).unwrap();
            serde_json::from_slice::<Value>(&out).unwrap()
        };
        let on = run(Flags::default());
        assert_eq!(
            on["trace"],
            json!({
                "trace_id": hex(&fixture::CHECKOUT),
                "root": {"name": "POST /checkout", "service": "api", "duration_ms": 1_840.0, "status": "error"},
                "spans": 4,
                "error_span": {"id": hex(&fixture::SELECT), "name": "SELECT orders", "duration_ms": 1_500.0},
                "path": ["POST /checkout", "OrderService.place", "SELECT orders"],
                "slowest": [
                    {"name": "POST /checkout", "duration_ms": 1_840.0},
                    {"name": "OrderService.place", "duration_ms": 1_600.0},
                    {"name": "SELECT orders", "duration_ms": 1_500.0},
                    {"name": "GET /stock", "duration_ms": 30.0},
                ],
                "more": "get_trace",
            })
        );
        assert_eq!(on["issue"]["project"], "api");
        assert_eq!(on["logs"][0]["message"], "lock wait on orders");
        let mut out = Vec::new();
        let unknown = Args {
            issue_id: 99,
            data,
            traces: Flags::default(),
        };
        let e = cli(&mut out, &unknown).unwrap_err();
        assert_eq!(e.to_string(), "no issue 99");
        assert_eq!(out, b"");
    }

    #[test]
    fn context_of_an_unknown_issue_is_none() {
        let (data, c) = store_with(json!({"message": "boom"}));
        assert!(issue_context(&c, &data, 99).unwrap().is_none());
    }
}
