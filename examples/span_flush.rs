//! Sends v2 span containers to the envelope route, as SDKs flush them, and
//! counts how many the span budget refuses. See "Memory" under "Traces"
//! in docs/design.md.
//!
//! cargo run --release --example span_flush -- DATA [SECONDS]
//!
//! The router runs in this process with traces on, as `davy serve
//! --unstable-traces` builds it, and is called without a socket, so a body
//! arrives at once. Containers of 1,000 spans are sent at three sizes: 1 MB,
//! the 5 MB the SDK's span buffer flushes at, and 10 MiB, the most an item
//! may hold. `burst`: 1, 2, 4 and 8 senders each send the next container as
//! soon as the last is answered, for SECONDS (5 by default), far faster
//! than an SDK flushes. `paced`: 2 to 32 senders each send one container a
//! second, each at its own offset, as that many app processes would at a
//! buffer filled every second. A thread empties the trace queue and drops
//! the spans, so the span budget is measured, not the trace writer
//! (`span_ingest` times that). DATA, which must not exist, gets a SQLite
//! store with one project; remove it after.

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    body::{Body, Bytes},
    http::Request,
};
use davy::{
    http::{App, Keys, Traces, body, router},
    logs::store::LogQueue,
    store,
    traces::{
        sentry::SPAN_V2,
        store::{QUEUE_BYTES, QUEUE_SPANS, TraceQueue, floor::Floor},
    },
    usage,
};
use serde_json::json;
use std::{
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;

const SIZES: [(&str, usize); 3] = [
    ("1 MB", 1_000_000),
    ("5 MB", 5_000_000),
    ("10 MiB", 10 * 1024 * 1024),
];
const SPANS: usize = 1_000;

/// The router with traces on, the URI of its one project's envelopes, and
/// the thread that empties the trace queue until `stop`.
fn server(data: &Path, stop: &Arc<AtomicBool>) -> Result<(Router, String)> {
    let db = store::open(data)?;
    let (id, key) = store::create_project(&db, "flush")?;
    let (queue, inbox) = TraceQueue::bounded(QUEUE_SPANS, QUEUE_BYTES, Floor::default());
    let stop = Arc::clone(stop);
    std::thread::spawn(move || {
        while !stop.load(Relaxed) {
            drop(inbox.recv_timeout(Duration::from_millis(50)));
        }
    });
    let (sender, _errors) = crossbeam_channel::bounded(1);
    let app = App {
        keys: Arc::new(Keys::new(store::open(data)?)),
        sender,
        logs: LogQueue::bounded(1, 1 << 20).0,
        sourcemaps: Arc::new(davy::sourcemaps::Store::open(data)),
        budget: body::Budget::new(body::MEMORY),
        usage: usage::Counter::default(),
        traces: Some(Traces::new(queue)),
    };
    let uri = format!("/api/{id}/envelope/?sentry_key={key}");
    Ok((router(app, Router::new()), uri))
}

/// An envelope of one container of [`SPANS`] server spans ended now, each
/// with a SQL statement long enough that the container is `size` bytes.
fn envelope(size: usize) -> Bytes {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is past 1970");
    let t = now.as_secs_f64();
    let span = |i: usize, statement: &str| {
        json!({
            "trace_id": format!("{:032x}", i / 100 + 1), "span_id": format!("{:016x}", i + 1),
            "name": "SELECT carts", "start_timestamp": t - 0.05, "end_timestamp": t,
            "status": "ok", "is_segment": i.is_multiple_of(100),
            "attributes": {
                "sentry.op": {"type": "string", "value": "db.query"},
                "db.system": {"type": "string", "value": "postgresql"},
                "db.statement": {"type": "string", "value": statement},
                "db.rows": {"type": "integer", "value": 3}
            }
        })
    };
    let bare = |s: &str| json!({"version": 2, "items": (0..SPANS).map(|i| span(i, s)).collect::<Vec<_>>()});
    let pad = size.saturating_sub(bare("").to_string().len()) / SPANS;
    let payload = bare(&"x".repeat(pad)).to_string();
    let header = json!({"type": "span", "content_type": SPAN_V2, "item_count": SPANS});
    Bytes::from(format!("{{}}\n{header}\n{payload}\n"))
}

#[derive(Default)]
struct Tally {
    taken: u64,
    refused: u64,
    other: u64,
    slowest: Duration,
}

/// One sender: posts `body` until `until`, each `every` from its offset,
/// or back to back without `every`.
async fn send(
    app: Router,
    uri: String,
    body: Bytes,
    until: Instant,
    every: Option<(Duration, Duration)>,
) -> Tally {
    let mut tally = Tally::default();
    let mut next = Instant::now() + every.map_or(Duration::ZERO, |(_, offset)| offset);
    while next < until {
        tokio::time::sleep_until(next.into()).await;
        let started = Instant::now();
        let req = Request::post(&uri)
            .body(Body::from(body.clone()))
            .expect("a valid request");
        let status = app.clone().oneshot(req).await.unwrap().status().as_u16();
        tally.slowest = tally.slowest.max(started.elapsed());
        match status {
            200 => tally.taken += 1,
            429 => tally.refused += 1,
            _ => tally.other += 1,
        }
        next = every.map_or_else(Instant::now, |(every, _)| next + every);
    }
    tally
}

/// Runs `senders` at once for `seconds` and prints a line of what they got.
#[expect(
    clippy::cast_precision_loss,
    reason = "counts and sizes far below 2^52"
)]
async fn run(
    app: &Router,
    uri: &str,
    size: (&str, usize),
    senders: u32,
    seconds: u64,
    paced: bool,
) -> Result<()> {
    let body = envelope(size.1);
    let until = Instant::now() + Duration::from_secs(seconds);
    let tasks: Vec<_> = (0..senders)
        .map(|i| {
            let offset = Duration::from_secs(1) * i / senders;
            let every = paced.then_some((Duration::from_secs(1), offset));
            tokio::spawn(send(
                app.clone(),
                uri.to_owned(),
                body.clone(),
                until,
                every,
            ))
        })
        .collect();
    let mut all = Tally::default();
    for task in tasks {
        let t = task.await?;
        all.taken += t.taken;
        all.refused += t.refused;
        all.other += t.other;
        all.slowest = all.slowest.max(t.slowest);
    }
    let sent = all.taken + all.refused + all.other;
    let (per_s, refused) = (
        all.taken as f64 / seconds as f64,
        100.0 * all.refused as f64 / sent.max(1) as f64,
    );
    writeln!(
        std::io::stdout().lock(),
        "{:<6} {:<6} {senders:>2} senders: {sent:>5} sent, {per_s:>6.1} taken/s ({:>6.1} MB/s, {:>7.0} spans/s), {refused:>5.1}% refused, {} other, slowest {} ms",
        if paced { "paced" } else { "burst" },
        size.0,
        per_s * size.1 as f64 / 1e6,
        per_s * SPANS as f64,
        all.other,
        all.slowest.as_millis(),
    )?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let usage = "usage: span_flush DATA [SECONDS]";
    let mut args = std::env::args().skip(1);
    let data = std::path::PathBuf::from(args.next().context(usage)?);
    let seconds = args.next().map_or(Ok(5), |s| s.parse()).context(usage)?;
    if data.exists() {
        bail!("{} exists; give a path that does not", data.display());
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (app, uri) = server(&data, &stop)?;
    for size in SIZES {
        for senders in [1, 2, 4, 8] {
            run(&app, &uri, size, senders, seconds, false).await?;
        }
    }
    for size in SIZES {
        for senders in [2, 4, 8, 16, 32] {
            run(&app, &uri, size, senders, seconds, true).await?;
        }
    }
    stop.store(true, Relaxed);
    Ok(())
}
