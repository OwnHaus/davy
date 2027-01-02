//! The retention defaults `davy serve` started with, recorded in
//! `server_defaults` so that a command in another process, such as
//! `davy compare`, reads what the server keeps instead of assuming it.

use super::{Days, Defaults};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::path::Path;

/// The rows of `server_defaults` that hold the error retention, the
/// error retention cap, the trace and the metric retention defaults, in
/// days. The metric row is NULL on a server without metrics.
const ERRORS: &str = "error_retention_days";
const MAX_ERRORS: &str = "max_error_retention_days";
const TRACES: &str = "trace_retention_days";
const METRICS: &str = "metric_retention_days";

/// Records the error retention, its cap (`NULL` for none), the trace
/// retention and the metric retention (`NULL` without metrics) of `d`. `davy serve` calls it before its writers start.
pub fn record(c: &Connection, d: Defaults) -> Result<()> {
    let mut q = c.prepare_cached(
        "INSERT INTO server_defaults(name, value) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET value=excluded.value",
    )?;
    q.execute(params![ERRORS, d.errors.get()])?;
    q.execute(params![MAX_ERRORS, d.max_errors.map(Days::get)])?;
    q.execute(params![TRACES, d.traces.get()])?;
    q.execute(params![METRICS, d.metrics.map(Days::get)])?;
    Ok(())
}

/// `fallback` with the error retention, its cap, the trace and the metric
/// retention
/// the last `davy serve` recorded in their place. A row no server wrote
/// leaves `fallback`'s, and so does a value out of range.
pub fn read(c: &Connection, fallback: Defaults) -> Result<Defaults> {
    let mut q =
        c.prepare_cached("SELECT name, value FROM server_defaults WHERE name IN (?1, ?2, ?3, ?4)")?;
    let mut rows = q.query(params![ERRORS, MAX_ERRORS, TRACES, METRICS])?;
    let mut d = fallback;
    while let Some(r) = rows.next()? {
        let days = r
            .get::<_, Option<u32>>(1)
            .ok()
            .flatten()
            .and_then(|n| Days::new(n).ok());
        match r.get_ref(0)?.as_str()? {
            ERRORS => d.errors = days.unwrap_or(d.errors),
            MAX_ERRORS => d.max_errors = days,
            TRACES => d.traces = days.unwrap_or(d.traces),
            METRICS => d.metrics = days,
            _ => {}
        }
    }
    Ok(d)
}

/// What the last `davy serve` on `data` recorded over the built-in
/// defaults. A directory without a database gives the built-in defaults,
/// as no server started there. A database this build cannot read is an
/// error that says what is wrong with it.
pub fn of(data: &Path) -> Result<Defaults> {
    if !data.join(crate::store::DB_FILE).exists() {
        return Ok(Defaults::default());
    }
    read(&crate::query::open(data)?, Defaults::default())
}

#[cfg(test)]
#[path = "recorded_tests.rs"]
mod tests;
