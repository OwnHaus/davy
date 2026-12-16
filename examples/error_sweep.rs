//! What the error sweep deletes within its budget. Fills a store with
//! 300,000 events received over 100 days, in ISSUES issues round robin,
//! three releases and two environments, keeps errors 10 days, so 270,000
//! expire, and sweeps as the writer does, one transaction per sweep with
//! `retention::errors::BUDGET`, until none is left, on a connection set up
//! as the writer sets up its own (`store::temp_in_memory`), with SQLite's
//! default page cache of 2 MiB. See "Errors" in docs/design.md.
//!
//! cargo run --release --example error_sweep -- WORK ISSUES [bare]
//!
//! WORK is an empty directory for the database. With `bare` the delete
//! triggers of `issue_days` and `event_hourly` are dropped before the
//! sweeps, to time the sweep without them.

use anyhow::{Result, bail};
use davy::{
    event::ErrorEvent,
    retention::{Days, ErrorDays, errors},
    store,
};
use serde_json::json;
use std::{io::Write, path::Path, time::Instant};

const EVENTS: i64 = 300_000;
const DAY_MS: i64 = 86_400_000;
/// Days the events span, and days they are kept.
const SPAN: i64 = 100;
const KEEP: u32 = 10;
/// Events per transaction while filling.
const CHUNK: i64 = 1_000;

/// The store in `data`, opened as the writer's connection is.
fn writer(data: &Path) -> Result<rusqlite::Connection> {
    let c = store::open(data)?;
    store::temp_in_memory(&c)?;
    Ok(c)
}

fn out(line: &str) -> Result<()> {
    writeln!(std::io::stdout(), "{line}")?;
    Ok(())
}

/// Event `i` of `issues`, received at `at`.
fn event(i: i64, issues: i64, at: i64) -> Result<ErrorEvent> {
    let frames: Vec<_> = (0..5)
        .map(|f| json!({"filename": format!("app/handlers/h{f}.py"), "function": format!("handle_{f}"), "lineno": 10 + f}))
        .collect();
    let raw = json!({
        "event_id": format!("{:032x}", i + 1),
        "level": if i % 4 == 0 { "warning" } else { "error" },
        "platform": "python",
        "fingerprint": [format!("sweep-{}", i % issues)],
        "release": format!("app@1.0.{}", i % 3),
        "environment": if i % 10 == 0 { "staging" } else { "production" },
        "exception": {"values": [{"type": "ValueError", "value": format!("bad input {i}"),
            "stacktrace": {"frames": frames}}]},
    });
    let mut e = ErrorEvent::parse(raw)?;
    e.received_at = at;
    e.timestamp = at;
    Ok(e)
}

fn fill(c: &rusqlite::Connection, project: i64, issues: i64, end: i64) -> Result<()> {
    for chunk in 0..EVENTS / CHUNK {
        c.execute_batch("BEGIN")?;
        for i in chunk * CHUNK..(chunk + 1) * CHUNK {
            let at = end - SPAN * DAY_MS + SPAN * DAY_MS * i / EVENTS;
            store::insert(c, project, &event(i, issues, at)?)?;
        }
        c.execute_batch("COMMIT")?;
    }
    Ok(())
}

/// The events deleted so far: they go oldest first, and ids were given in
/// the order the events were received.
fn deleted(c: &rusqlite::Connection) -> Result<i64> {
    let first: Option<i64> = c.query_row("SELECT min(id) FROM events", [], |r| r.get(0))?;
    Ok(first.map_or(EVENTS, |id| id - 1))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (work, issues, bare) = match args.as_slice() {
        [work, issues] => (work, issues.parse::<i64>()?, false),
        [work, issues, bare] if bare == "bare" => (work, issues.parse::<i64>()?, true),
        _ => bail!("usage: error_sweep WORK ISSUES [bare]"),
    };
    let data = Path::new(work).join("data");
    let c = writer(&data)?;
    let (project, _) = store::create_project(&c, "sweep")?;
    let end = davy::time::now_ms();
    let started = Instant::now();
    fill(&c, project, issues, end)?;
    out(&format!(
        "filled {EVENTS} events in {issues} issues in {:.1} s",
        started.elapsed().as_secs_f64()
    ))?;
    // Swept as a server started on the store would sweep it: the WAL
    // checkpointed, the page cache empty.
    drop(c);
    let c = writer(&data)?;
    if bare {
        c.execute_batch("DROP TRIGGER events_days_delete; DROP TRIGGER events_hourly_delete")?;
    }
    let days = ErrorDays::from(Days::new(KEEP).map_err(anyhow::Error::msg)?);
    let expired = EVENTS - EVENTS * i64::from(KEEP) / SPAN;
    let (mut sweeps, mut per, mut swept, mut longest, mut commit) = (0, vec![], 0.0, 0.0, 0.0_f64);
    let mut before = deleted(&c)?;
    while before < expired {
        let t = Instant::now();
        c.execute_batch("BEGIN IMMEDIATE")?;
        errors::sweep(&c, end, days, errors::BUDGET)?;
        let sweep = t.elapsed().as_secs_f64() * 1e3;
        c.execute_batch("COMMIT")?;
        commit = commit.max(t.elapsed().as_secs_f64() * 1e3 - sweep);
        let now = deleted(&c)?;
        (sweeps, swept, longest) = (sweeps + 1, swept + sweep, f64::max(longest, sweep));
        per.push(now - before);
        before = now;
    }
    // The last sweep finds what is left, less than a budget's worth.
    let n = per.len().saturating_sub(1).max(1);
    let full = &mut per[..n];
    full.sort_unstable();
    let median = full[full.len() / 2];
    #[expect(clippy::cast_precision_loss, reason = "under 2^53 events")]
    let us = swept * 1e3 / expired as f64;
    out(&format!(
        "{} triggers: {sweeps} sweeps for {expired} events, {median} a sweep (median, {} to {}), \
         {us:.2} us per event, longest sweep {longest:.0} ms, longest commit {commit:.0} ms",
        if bare { "without" } else { "with" },
        full[0],
        full[full.len() - 1],
    ))
}
