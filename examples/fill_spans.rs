//! Writes synthetic spans straight into a data directory's trace store,
//! traces of ten spread evenly over the last HOURS hours, for timing reads
//! on a large store without timing ingest.
//!
//! cargo run --release --example fill_spans -- DATA SPANS HOURS PROJECTS
//!
//! Each trace is a request and nine calls inside it, 2% of the spans
//! failed, most last a few milliseconds and a few seconds.

use anyhow::{Context, Result, bail};
use davy::{
    time::now_ns,
    traces::{
        AttrValue, Batch, Span, SpanKind, SpanSource, SpanStatus,
        store::{TraceWriter, dir, floor},
    },
};
use std::{io::Write as _, path::PathBuf, time::Instant};

/// Spans a trace.
const TRACE: u64 = 10;
/// Spans a batch.
const BATCH: u64 = 1_000;
const ROUTES: [&str; 4] = ["GET /cart", "POST /checkout", "GET /orders", "GET /search"];
const CALLS: [(&str, &str); 3] = [
    ("SELECT orders", "db.query"),
    ("GET inventory", "http.client"),
    ("cache.get", "cache.get"),
];

/// SplitMix64.
fn mix(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Span `i`, which ends at `end`, of a trace of one of `projects`.
fn span(i: u64, end: i64, projects: u64) -> Result<Span> {
    let (trace, nth) = (i / TRACE, i % TRACE);
    let x = mix(i);
    let pick = |len: usize| usize::try_from(x % len as u64);
    let segment = nth == 0;
    let (name, op) = if segment {
        (ROUTES[pick(ROUTES.len())?], "http.server")
    } else {
        CALLS[pick(CALLS.len())?]
    };
    let mut trace_id = [0; 16];
    trace_id[..8].copy_from_slice(&mix(trace).to_le_bytes());
    trace_id[8..].copy_from_slice(&mix(!trace).to_le_bytes());
    Ok(Span {
        project_id: 1 + i64::try_from(trace % projects)?,
        trace_id,
        span_id: x.to_le_bytes(),
        parent_span_id: (!segment).then(|| mix(trace * TRACE).to_le_bytes()),
        end,
        duration: (x % 1_000).pow(2) * 2_000 + x % 1_000_000,
        name: name.into(),
        op: Some(op.into()),
        service: Some("checkout".into()),
        kind: if segment {
            SpanKind::Server
        } else {
            SpanKind::Client
        },
        status: if (x >> 20).is_multiple_of(50) {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        segment,
        source: SpanSource::Otlp,
        attributes: vec![
            ("host.name".into(), AttrValue::Str(format!("web-{}", x % 4))),
            (
                "sentry.release".into(),
                AttrValue::Str(format!("shop@1.{}.0", trace % 4)),
            ),
        ],
        resource: None,
    })
}

fn main() -> Result<()> {
    let usage = "usage: fill_spans DATA SPANS HOURS PROJECTS";
    let mut args = std::env::args().skip(1);
    let mut next = || args.next().context(usage);
    let data = PathBuf::from(next()?);
    let spans: u64 = next()?.parse().context(usage)?;
    let hours: u64 = next()?.parse().context(usage)?;
    let projects: u64 = next()?.parse().context(usage)?;
    if spans == 0 || projects == 0 {
        bail!(usage);
    }
    let step = hours * 3_600_000_000_000 / spans;
    let end = now_ns();
    let start = Instant::now();
    let writer = TraceWriter::start_on(dir(&data), floor::roomy)?;
    for first in (0..spans).step_by(usize::try_from(BATCH)?) {
        let mut batch = Batch::new();
        for i in first..spans.min(first + BATCH) {
            let ago = i64::try_from((spans - i) * step)?;
            batch.spans.push(span(i, end - ago, projects)?);
        }
        batch.recount();
        while !writer.queue.has_room(&batch) {
            std::thread::yield_now();
        }
        if let Err(e) = writer.queue.push(batch) {
            bail!("the trace queue refused spans: {e:?}");
        }
    }
    drop(writer.queue);
    if writer.thread.join().is_err() {
        bail!("the trace writer panicked");
    }
    writeln!(
        std::io::stdout(),
        "wrote {spans} spans in {:.1} s",
        start.elapsed().as_secs_f64()
    )?;
    Ok(())
}
