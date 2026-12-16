//! The retention defaults `davy serve` started with, recorded in
//! `server_defaults` so that a command in another process, such as
//! `davy compare`, reads what the server keeps instead of assuming it.

use super::{Days, Defaults};
use anyhow::Result;
use rusqlite::{Connection, params};

/// The rows of `server_defaults` that hold the error retention, the
/// error retention cap and the trace retention defaults, in days.
const ERRORS: &str = "error_retention_days";
const MAX_ERRORS: &str = "max_error_retention_days";
const TRACES: &str = "trace_retention_days";

/// Records the error retention, its cap (`NULL` for none) and the trace
/// retention of `d`. `davy serve` calls it before its writers start.
pub fn record(c: &Connection, d: Defaults) -> Result<()> {
    let mut q = c.prepare_cached(
        "INSERT INTO server_defaults(name, value) VALUES (?1, ?2)
         ON CONFLICT(name) DO UPDATE SET value=excluded.value",
    )?;
    q.execute(params![ERRORS, d.errors.get()])?;
    q.execute(params![MAX_ERRORS, d.max_errors.map(Days::get)])?;
    q.execute(params![TRACES, d.traces.get()])?;
    Ok(())
}

/// `fallback` with the error retention, its cap and the trace retention
/// the last `davy serve` recorded in their place. A row no server wrote
/// leaves `fallback`'s, and so does a value out of range.
pub fn read(c: &Connection, fallback: Defaults) -> Result<Defaults> {
    let mut q =
        c.prepare_cached("SELECT name, value FROM server_defaults WHERE name IN (?1, ?2, ?3)")?;
    let mut rows = q.query(params![ERRORS, MAX_ERRORS, TRACES])?;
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
            _ => {}
        }
    }
    Ok(d)
}

#[cfg(test)]
#[path = "recorded_tests.rs"]
mod tests;
