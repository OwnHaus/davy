//! `GET /healthz`: whether the server serves, its database answers and
//! neither writer is stuck or failing to write, for a supervisor, a load
//! balancer or Docker. It takes no credential, so it says nothing past
//! `ok` or `fail` per check, and one check runs at a time with its answer
//! kept for [`FRESH`] from when it finished, so a flood reads a cached
//! answer, even one that arrives while a slow check runs.

use crate::beat::Beat;
use axum::{
    Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use rusqlite::Connection;
use serde::Serialize;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// How long an answer is reused.
const FRESH: Duration = Duration::from_secs(1);
/// How long the database may take to answer.
const DATABASE_WAIT: Duration = Duration::from_secs(2);

/// What `/healthz` checks.
pub struct Health {
    /// A connection of its own, so the check waits for no pool and no
    /// writer. Held by one check at a time; a check that finds it held
    /// by one that hangs fails.
    db: Arc<Mutex<Connection>>,
    writer: Beat,
    log_writer: Beat,
    /// The trace writer's, under `--unstable-traces` only.
    trace_writer: Option<Beat>,
    /// The last answer and when its check finished.
    last: tokio::sync::Mutex<Option<(Instant, Report)>>,
    /// [`DATABASE_WAIT`], shorter in tests.
    wait: Duration,
    /// [`Instant::now`], set by tests.
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
}

/// The answer: each check `ok` or `fail`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub database: Check,
    pub writer: Check,
    #[serde(rename = "log writer")]
    pub log_writer: Check,
    #[serde(rename = "trace writer", skip_serializing_if = "Option::is_none")]
    pub trace_writer: Option<Check>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Check {
    Ok,
    Fail,
}

impl Check {
    fn of(ok: bool) -> Self {
        if ok { Self::Ok } else { Self::Fail }
    }
}

impl Report {
    fn ok(self) -> bool {
        [self.database, self.writer, self.log_writer]
            .into_iter()
            .chain(self.trace_writer)
            .all(|c| c == Check::Ok)
    }
}

impl Health {
    #[must_use]
    pub fn new(db: Connection, writer: Beat, log_writer: Beat) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
            writer,
            log_writer,
            trace_writer: None,
            last: tokio::sync::Mutex::new(None),
            wait: DATABASE_WAIT,
            clock: Box::new(Instant::now),
        }
    }

    /// Watches the trace writer too, by `beat`.
    #[must_use]
    pub fn with_traces(mut self, beat: Beat) -> Self {
        self.trace_writer = Some(beat);
        self
    }

    /// The last answer while it is fresh, else a new one. Requests that
    /// arrive during a check wait for it and take its answer: it finished
    /// after they arrived, so it is fresh for them.
    pub async fn report(&self) -> Report {
        let arrived = (self.clock)();
        let mut last = self.last.lock().await;
        if let Some((at, report)) = *last
            && arrived.saturating_duration_since(at) < FRESH
        {
            return report;
        }
        // The writers first: they answer at once, the database may take
        // its wait.
        let writer = Check::of(self.writer.state().healthy());
        let log_writer = Check::of(self.log_writer.state().healthy());
        let trace_writer = self
            .trace_writer
            .as_ref()
            .map(|b| Check::of(b.state().healthy()));
        let report = Report {
            database: Check::of(self.database().await),
            writer,
            log_writer,
            trace_writer,
        };
        *last = Some(((self.clock)(), report));
        report
    }

    /// Whether the database answers within [`DATABASE_WAIT`].
    /// `schema_version` starts a read transaction, which reads the file's
    /// header and the WAL index, where `SELECT 1` would read nothing.
    async fn database(&self) -> bool {
        let db = Arc::clone(&self.db);
        let read = tokio::task::spawn_blocking(move || {
            let Ok(c) = db.try_lock() else {
                return false;
            };
            c.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
                .is_ok()
        });
        matches!(tokio::time::timeout(self.wait, read).await, Ok(Ok(true)))
    }
}

#[derive(Serialize)]
struct Answer {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    checks: Option<Report>,
}

async fn healthz(State(health): State<Arc<Health>>) -> Response {
    let report = health.report().await;
    let (code, answer) = if report.ok() {
        let ok = Answer {
            status: "ok",
            checks: None,
        };
        (StatusCode::OK, ok)
    } else {
        let fail = Answer {
            status: "fail",
            checks: Some(report),
        };
        (StatusCode::SERVICE_UNAVAILABLE, fail)
    };
    // Four fixed shapes, so serializing cannot fail.
    let body = serde_json::to_vec(&answer).unwrap_or_default();
    let json = [(axum::http::header::CONTENT_TYPE, "application/json")];
    (code, json, body).into_response()
}

/// `/healthz`, for `GET` and `HEAD`.
pub fn routes(health: Health) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .with_state(Arc::new(health))
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;
