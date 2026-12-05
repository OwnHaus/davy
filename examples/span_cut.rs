//! Times a trace retention cut of one project from a large day. See
//! "Retention, usage and backup" under "Traces" in docs/design.md.
//!
//! cargo run --release --example span_cut -- DATA [SPANS]
//!
//! SPANS (1,000,000 by default) spans of two projects, taking turns, are
//! written to the day before yesterday through a trace writer, which then
//! stops. A second trace writer, which takes no spans, runs retention with
//! project 1 kept 1 day and the others 30: it cuts project 1's half from
//! the day. Printed: the day's size before and after, how long the pass
//! took until the cut was committed, which is what it holds the trace
//! retention lock for and what a trace retention change waits for, and
//! until the deleted spans were merged away. DATA, which must not exist,
//! gets a day of a few hundred MB; remove it after.

use anyhow::{Result, bail};
use davy::{
    logs::store::log_days::Mark,
    retention::TraceLock,
    time::{DAY_NS, now_ns},
    traces::{
        AttrValue, Batch, Span, SpanKind, SpanSource, SpanStatus,
        store::{Retention, TraceWriter, floor},
    },
};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};

const ROUTES: [&str; 6] = [
    "GET /cart",
    "POST /checkout",
    "GET /products/:id",
    "SELECT carts",
    "UPDATE orders",
    "GET /health",
];

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(data) = args.first().map(PathBuf::from) else {
        bail!("usage: span_cut DATA [SPANS]");
    };
    if data.exists() {
        bail!("{} exists", data.display());
    }
    let n: u64 = args.get(1).map_or(Ok(1_000_000), |s| s.parse())?;
    let root = davy::traces::store::dir(&data);
    let end = now_ns() - 2 * DAY_NS;
    let day = root.join(davy::time::day_of(end).to_string());
    fill(&root, n, end)?;
    writeln!(
        std::io::stdout(),
        "{n} spans of two projects: {}",
        size(&day)?
    )?;
    let read = || Ok(HashMap::from([(1, 1)]));
    let lock = TraceLock::default().with_dir(&davy::traces::store::lock_dir(&root));
    let retention = Retention::new(30, read, lock);
    let start = Instant::now();
    let writer = TraceWriter::start(root, false, retention, None)?;
    // The cut is marked under the lock, right after its commit.
    loop {
        let flush = writer.days.take();
        let marks = flush.segments.iter().flat_map(|s| &s.marks);
        if marks.into_iter().any(|m| matches!(m, Mark::Only(..))) {
            break;
        }
        std::thread::yield_now();
    }
    let committed = start.elapsed();
    // The pass ends before the writer sees its queue closed.
    drop(writer.queue);
    if writer.thread.join().is_err() {
        bail!("the trace writer panicked");
    }
    let merged = start.elapsed();
    writeln!(
        std::io::stdout(),
        "cut of project 1: committed after {:.2} s, merged after {:.2} s, {} left",
        committed.as_secs_f64(),
        merged.as_secs_f64(),
        size(&day)?
    )?;
    Ok(())
}

/// Writes `n` spans that end at `end` through a trace writer, which stops
/// after them.
fn fill(root: &Path, n: u64, end: i64) -> Result<()> {
    let writer = TraceWriter::start_on(root.to_owned(), floor::roomy)?;
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut sent = 0;
    while sent < n {
        let mut batch = Batch::new();
        for i in sent..n.min(sent + 1_000) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            batch.spans.push(span(i, x, end));
        }
        batch.recount();
        let len = batch.spans.len() as u64;
        while !writer.queue.has_room(&batch) {
            std::thread::yield_now();
        }
        if let Err(e) = writer.queue.push(batch) {
            bail!("the trace queue refused spans: {e:?}");
        }
        sent += len;
    }
    drop(writer.queue);
    if writer.thread.join().is_err() {
        bail!("the trace writer panicked");
    }
    Ok(())
}

/// Span `i` of project 1 or 2, with ids from `x`.
fn span(i: u64, x: u64, end: i64) -> Span {
    let segment = i.is_multiple_of(8);
    let route = ROUTES[usize::try_from(x % 6).expect("below 6")];
    Span {
        project_id: if i.is_multiple_of(2) { 1 } else { 2 },
        trace_id: u128::from(x).wrapping_mul(0x9e37_79b9).to_le_bytes(),
        span_id: x.to_le_bytes(),
        parent_span_id: (!segment).then(|| x.rotate_left(17).to_le_bytes()),
        end: end + i64::try_from(i % 1_000_000).expect("below a million"),
        duration: x % 2_000_000_000,
        name: route.into(),
        op: Some(
            if route.starts_with(['G', 'P']) {
                "http.server"
            } else {
                "db"
            }
            .into(),
        ),
        service: Some("checkout".into()),
        kind: SpanKind::Server,
        status: if x.is_multiple_of(50) {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        segment,
        source: SpanSource::Otlp,
        attributes: vec![
            ("http.status_code".into(), AttrValue::Int(200)),
            ("host.name".into(), AttrValue::Str(format!("web-{}", x % 4))),
        ],
        resource: None,
    }
}

/// The bytes of the files under `dir`, as text.
fn size(dir: &Path) -> Result<String> {
    let mut bytes = 0;
    for entry in std::fs::read_dir(dir)? {
        bytes += entry?.metadata()?.len();
    }
    Ok(davy::text::size(bytes))
}
