//! A data directory with one distributed trace and one of another
//! project, its error event and its log, for the tests of the trace
//! tools, `davy trace` and `davy traces`.

use super::super::{AttrValue, Batch, Span, SpanKind, SpanSource, SpanStatus, store};
use crate::{
    event::ErrorEvent,
    logs::{self, LogLevel, LogRecord, LogSource, store::LogWriter},
    store as db,
};
use serde_json::json;
use std::path::{Path, PathBuf};

/// The trace of projects `api` (1) and `web` (2): a checkout that failed
/// in its database call.
pub const CHECKOUT: [u8; 16] = [0x4b; 16];
/// A trace of `web` alone.
pub const STOCK: [u8; 16] = [0x5c; 16];
pub const ROOT: [u8; 8] = [1; 8];
pub const PLACE: [u8; 8] = [2; 8];
pub const SELECT: [u8; 8] = [3; 8];
pub const REMOTE: [u8; 8] = [4; 8];
pub const LONE: [u8; 8] = [5; 8];
/// A trace with an error event and a log line but no span, as from an app
/// that sends no spans.
pub const UNSPANNED: [u8; 16] = [0x0e; 16];
const MS: i64 = 1_000_000;

/// A span of the fixture: `name` of `project` ending at `end` after
/// `ms` milliseconds.
fn span(
    project_id: i64,
    ids: ([u8; 16], [u8; 8], Option<[u8; 8]>),
    name: &str,
    end: i64,
    ms: u64,
) -> Span {
    let (trace_id, span_id, parent_span_id) = ids;
    Span {
        project_id,
        trace_id,
        span_id,
        parent_span_id,
        end,
        duration: ms * 1_000_000,
        name: name.into(),
        op: None,
        service: Some(if project_id == 1 { "api" } else { "web" }.into()),
        kind: SpanKind::Internal,
        status: SpanStatus::Ok,
        segment: parent_span_id.is_none(),
        source: SpanSource::SpanV2,
        attributes: Vec::new(),
        resource: None,
    }
}

/// The spans of the fixture, the checkout's root ending at `end`.
pub fn spans(end: i64) -> Vec<Span> {
    let mut root = span(1, (CHECKOUT, ROOT, None), "POST /checkout", end, 1_840);
    root.kind = SpanKind::Server;
    root.status = SpanStatus::Error;
    root.attributes = vec![("http.route".into(), AttrValue::from("/checkout"))];
    let place = span(
        1,
        (CHECKOUT, PLACE, Some(ROOT)),
        "OrderService.place",
        end - 100 * MS,
        1_600,
    );
    let mut select = span(
        1,
        (CHECKOUT, SELECT, Some(PLACE)),
        "SELECT orders",
        end - 150 * MS,
        1_500,
    );
    select.op = Some("db.query".into());
    select.status = SpanStatus::Error;
    select.kind = SpanKind::Client;
    select.attributes = vec![(
        "db.statement".into(),
        AttrValue::from("SELECT * FROM orders"),
    )];
    let mut remote = span(
        2,
        (CHECKOUT, REMOTE, Some(ROOT)),
        "GET /stock",
        end - 1_700 * MS,
        30,
    );
    remote.segment = true;
    remote.kind = SpanKind::Server;
    let lone = span(
        2,
        (STOCK, LONE, None),
        "GET /stock",
        end - 60_000 * MS,
        2_500,
    );
    vec![root, place, select, remote, lone]
}

/// A data directory with projects `api` and `web`, the spans of
/// [`spans`], the error event of the failed select at `end` and a log
/// line of the checkout.
pub fn data(name: &str, end: i64) -> PathBuf {
    let data = crate::test_support::scratch(name);
    let c = db::open(&data).unwrap();
    db::create_project(&c, "api").unwrap();
    db::create_project(&c, "web").unwrap();
    write(&data, spans(end));
    let raw = json!({
        "event_id": format!("{:032x}", 1),
        "message": "deadlock in SELECT orders",
        "timestamp": end / 1_000_000_000,
        "contexts": {"trace": {"trace_id": super::super::hex(&CHECKOUT), "span_id": super::super::hex(&SELECT)}},
    });
    db::insert(&c, 1, &ErrorEvent::parse(raw).unwrap()).unwrap();
    log(&data, end, CHECKOUT, Some(SELECT), "lock wait on orders");
    data
}

/// Stores a warning of project 1 at `end - 200 ms` with `trace` and `span`.
fn log(data: &Path, end: i64, trace: [u8; 16], span: Option<[u8; 8]>, message: &str) {
    let writer = LogWriter::start(logs::dir(data), 30, logs::store::no_overrides()).unwrap();
    let line = LogRecord {
        project_id: 1,
        timestamp: end - 200 * MS,
        observed_at: end,
        source: LogSource::Logtail,
        level: LogLevel::Warn,
        level_unknown: false,
        message: message.into(),
        service: Some("api".into()),
        trace_id: Some(super::super::hex(&trace)),
        span_id: span.map(|s| super::super::hex(&s)),
        attributes: serde_json::Map::new(),
    };
    assert!(writer.queue.push(vec![line]).is_ok());
    drop(writer.queue);
    writer.thread.join().unwrap();
}

/// Adds the [`UNSPANNED`] trace: an error event at `end`, in whole
/// seconds as events are, and a log line 200 ms before it.
pub fn unspanned(data: &Path, end: i64) {
    let c = db::open(data).unwrap();
    let raw = json!({
        "event_id": format!("{:032x}", 0xe0),
        "message": "payment refused",
        "timestamp": end / 1_000_000_000,
        "contexts": {"trace": {"trace_id": super::super::hex(&UNSPANNED)}},
    });
    db::insert(&c, 1, &ErrorEvent::parse(raw).unwrap()).unwrap();
    log(data, end, UNSPANNED, None, "card declined");
}

/// Stores `spans` under `data` as the trace writer does.
pub fn write(data: &Path, spans: Vec<Span>) {
    let writer = store::TraceWriter::start_on(store::dir(data), store::floor::roomy).unwrap();
    let mut batch = Batch::new();
    batch.spans = spans;
    batch.recount();
    assert!(writer.queue.push(batch).is_ok());
    drop(writer.queue);
    writer.thread.join().unwrap();
}

/// Marks project `id` as being removed, as `davy project remove` does
/// before it deletes.
pub fn remove(data: &Path, id: i64, slug: &str) {
    let c = db::open(data).unwrap();
    c.execute(
        "INSERT INTO removed_projects(id, slug, removed_at) VALUES (?1, ?2, 1)",
        rusqlite::params![id, slug],
    )
    .unwrap();
}

/// Adds an error event of the checkout at `end` whose
/// `contexts.trace.span_id` is `span_id`, as an SDK may send it. The
/// message names `n` in a word, as grouping reads a number as any number
/// and would put the events in one issue.
pub fn event(data: &Path, end: i64, n: u32, span_id: &serde_json::Value) {
    const WORDS: [&str; 6] = ["zero", "one", "two", "three", "four", "five"];
    let c = db::open(data).unwrap();
    let raw = json!({
        "event_id": format!("{n:032x}"),
        "message": format!("odd span id {}", WORDS[n as usize]),
        "timestamp": end / 1_000_000_000,
        "contexts": {"trace": {"trace_id": super::super::hex(&CHECKOUT), "span_id": span_id}},
    });
    db::insert(&c, 1, &ErrorEvent::parse(raw).unwrap()).unwrap();
}
