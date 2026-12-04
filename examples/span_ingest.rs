//! Times the trace writer with a log writer beside it, and measures the
//! resident memory of both writers at their limits. See "Memory" and
//! "Storage" under "Traces" in docs/design.md.
//!
//! cargo run --release --example span_ingest -- ingest DATA [SPANS]
//! cargo run --release --example span_ingest -- limits DATA [SECONDS]
//!
//! `ingest`: SPANS (300,000 by default) spans of a web backend, made before
//! the clock starts, are written through the trace queue as fast as the
//! trace writer takes them, while a log writer takes 10,000 logs a second.
//! `limits`: for SECONDS (20 by default) both writers are flooded with rows
//! as heavy as the limits let them be, spans over the 2 days the trace
//! writer keeps open and logs over the 3 the log writer does, so both
//! queues stay full to their bytes. Each part runs in a process of its own,
//! so what one leaves in the allocator does not count in the other. The
//! resident memory of the process is sampled every 100 ms.
//!
//! The trace writer reads a volume of fixed size, so the run is the same on
//! a disk that is below the floor of spans. DATA, which must not exist,
//! gets trace and log indexes of up to a few GB; remove it after.

use anyhow::{Context, Result, bail};
use davy::{
    logs::{
        LogLevel, LogRecord, LogSource,
        store::{LogWriter, QueueError, no_overrides},
    },
    time::{DAY_NS, now_ns},
    traces::{
        AttrValue, Batch, Span, SpanKind, SpanSource, SpanStatus,
        store::{TraceWriter, floor},
    },
};
use serde_json::{Map, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        let i = self.next() % items.len() as u64;
        items[usize::try_from(i).expect("an index below a slice length fits usize")]
    }
    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut id = [0; N];
        for b in &mut id {
            *b = u8::try_from(self.below(255) + 1).expect("below 256");
        }
        id
    }
    fn hex(&mut self, len: usize) -> String {
        (0..len)
            .map(|_| char::from(self.pick(b"0123456789abcdef")))
            .collect()
    }
}

const MIB: f64 = 1024.0 * 1024.0;

/// The resident memory of this process, in bytes.
#[derive(Clone, Copy, Default)]
struct Mem {
    /// All of it, file pages mapped in included.
    rss: u64,
    /// What it allocated, without the pages of files it maps, such as the
    /// segments a merge reads: those the kernel may drop when memory is
    /// short, these it may not. Linux tells them apart; on macOS this is
    /// the whole resident memory.
    anon: u64,
}

impl Mem {
    fn now() -> Result<Self> {
        if cfg!(target_os = "linux") {
            let status = std::fs::read_to_string("/proc/self/status")?;
            let field = |name: &str| -> Result<u64> {
                let line = status
                    .lines()
                    .find_map(|l| l.strip_prefix(name))
                    .with_context(|| format!("no {name} in /proc/self/status"))?;
                Ok(line.trim().trim_end_matches("kB").trim().parse::<u64>()? * 1024)
            };
            return Ok(Self {
                rss: field("VmRSS:")?,
                anon: field("RssAnon:")?,
            });
        }
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()?;
        let rss = String::from_utf8(out.stdout)?.trim().parse::<u64>()? * 1024;
        Ok(Self { rss, anon: rss })
    }
}

impl std::fmt::Display for Mem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (rss, anon) = (mib(self.rss), mib(self.anon));
        write!(f, "{anon:.0} MiB anonymous of {rss:.0} MiB resident")
    }
}

/// Samples [`Mem`] every 100 ms on a thread of its own and keeps the peaks.
struct Sampler {
    peaks: Arc<[AtomicU64; 2]>,
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

impl Sampler {
    fn start() -> Self {
        let peaks = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let stop = Arc::new(AtomicBool::new(false));
        let (p, s) = (Arc::clone(&peaks), Arc::clone(&stop));
        let thread = thread::spawn(move || {
            while !s.load(Relaxed) {
                if let Ok(now) = Mem::now() {
                    p[0].fetch_max(now.rss, Relaxed);
                    p[1].fetch_max(now.anon, Relaxed);
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        Self {
            peaks,
            stop,
            thread,
        }
    }

    /// The peaks since the last call, starting the next ones from now.
    fn take(&self) -> Mem {
        let now = Mem::now().unwrap_or_default();
        Mem {
            rss: self.peaks[0].swap(now.rss, Relaxed).max(now.rss),
            anon: self.peaks[1].swap(now.anon, Relaxed).max(now.anon),
        }
    }

    fn finish(self) {
        self.stop.store(true, Relaxed);
        let _done = self.thread.join().is_ok();
    }
}

const ROUTES: [&str; 6] = [
    "/v1/orders",
    "/v1/cart",
    "/v1/search",
    "/v1/users/:id",
    "/v1/checkout",
    "/health",
];
const TABLES: [&str; 5] = ["orders", "carts", "users", "products", "sessions"];

/// The resource an OTel SDK on Kubernetes sends, as the segment keeps it.
fn resource(rng: &mut Rng, attributes: &mut Vec<(String, AttrValue)>) {
    let pod = format!("api-7d9f-{}", rng.hex(5));
    for (k, v) in [
        ("resource.host.name", pod.clone()),
        ("resource.k8s.pod.name", pod),
        ("resource.k8s.namespace.name", "prod".to_owned()),
        ("resource.k8s.deployment.name", "api".to_owned()),
        ("resource.k8s.node.name", format!("node-{}", rng.below(12))),
        ("resource.process.runtime.name", "nodejs".to_owned()),
        ("resource.process.runtime.version", "22.11.0".to_owned()),
        ("resource.telemetry.sdk.name", "opentelemetry".to_owned()),
        ("resource.telemetry.sdk.version", "1.28.0".to_owned()),
        ("resource.cloud.region", "eu-central".to_owned()),
    ] {
        attributes.push((k.to_owned(), AttrValue::Str(v)));
    }
}

fn s(v: impl Into<String>) -> AttrValue {
    AttrValue::Str(v.into())
}

/// A request to a web backend: a server span and 2 to 16 database, cache
/// and outgoing HTTP spans under it, as a Sentry SDK sends them in
/// projects 1 and 2 and an OTel SDK in projects 3 and 4.
fn trace(rng: &mut Rng, project_id: i64, end: i64) -> Vec<Span> {
    let otel = project_id > 2;
    let trace_id: [u8; 16] = rng.bytes();
    let root_id: [u8; 8] = rng.bytes();
    let route = rng.pick(&ROUTES);
    let status = rng.pick(&[200, 200, 200, 201, 204, 404, 500]);
    let duration = 2_000_000 + rng.below(400_000_000);
    let service = otel.then(|| rng.pick(&["api", "checkout", "search"]).to_owned());
    let mut attributes = vec![
        (
            "http.request.method".to_owned(),
            s(rng.pick(&["GET", "POST"])),
        ),
        ("http.route".to_owned(), s(route)),
        (
            "http.response.status_code".to_owned(),
            AttrValue::Int(status),
        ),
        (
            "url.path".to_owned(),
            s(format!("{route}/{}", rng.below(100_000))),
        ),
        (
            "client.address".to_owned(),
            s(format!("10.0.{}.{}", rng.below(255), rng.below(255))),
        ),
    ];
    if otel {
        resource(rng, &mut attributes);
    } else {
        attributes.push(("sentry.environment".to_owned(), s("production")));
        attributes.push(("sentry.release".to_owned(), s("api@4.12.0")));
    }
    let root = Span {
        project_id,
        trace_id,
        span_id: root_id,
        parent_span_id: None,
        end,
        duration,
        name: format!("GET {route}"),
        op: (!otel).then(|| "http.server".to_owned()),
        service: service.clone(),
        kind: SpanKind::Server,
        status: if status == 500 {
            SpanStatus::Error
        } else {
            SpanStatus::Unset
        },
        segment: true,
        source: if otel {
            SpanSource::Otlp
        } else {
            SpanSource::SpanV2
        },
        attributes,
        resource: None,
    };
    let children = 2 + rng.below(15);
    let mut spans = vec![root];
    for i in 0..children {
        let child_end = end - i64::try_from(i * 1_000_000).unwrap_or(0);
        spans.push(child(rng, &spans[0], child_end));
    }
    spans
}

/// A span of `root`'s request: a query, a cache read or an outgoing call.
fn child(rng: &mut Rng, root: &Span, end: i64) -> Span {
    let otel = root.source == SpanSource::Otlp;
    let roll = rng.below(10);
    let (name, op, kind, attributes) = if roll < 6 {
        let table = rng.pick(&TABLES);
        let statement = format!(
            "SELECT id, status, total, created_at FROM {table} WHERE account_id = $1 AND id = $2 ORDER BY created_at DESC LIMIT {}",
            1 + rng.below(50)
        );
        let attributes = vec![
            ("db.system".to_owned(), s("postgresql")),
            ("db.query.text".to_owned(), s(statement.clone())),
            ("db.collection.name".to_owned(), s(table)),
            ("server.address".to_owned(), s("10.0.1.5")),
        ];
        (
            format!("SELECT {table}"),
            "db",
            SpanKind::Client,
            attributes,
        )
    } else if roll < 8 {
        let key = format!("session:{}", rng.hex(16));
        let attributes = vec![
            ("db.system".to_owned(), s("redis")),
            ("db.operation.name".to_owned(), s("GET")),
            ("cache.key".to_owned(), s(key)),
            ("cache.hit".to_owned(), AttrValue::Bool(rng.below(4) > 0)),
        ];
        ("GET".to_owned(), "cache.get", SpanKind::Client, attributes)
    } else {
        let host = rng.pick(&["payments.internal", "search.internal", "api.stripe.com"]);
        let attributes = vec![
            ("http.request.method".to_owned(), s("POST")),
            ("server.address".to_owned(), s(host)),
            (
                "url.full".to_owned(),
                s(format!("https://{host}/v2/{}", rng.hex(12))),
            ),
            ("http.response.status_code".to_owned(), AttrValue::Int(200)),
        ];
        (
            format!("POST {host}"),
            "http.client",
            SpanKind::Client,
            attributes,
        )
    };
    Span {
        span_id: rng.bytes(),
        parent_span_id: Some(root.span_id),
        end,
        duration: 200_000 + rng.below(40_000_000),
        name,
        op: (!otel).then(|| op.to_owned()),
        kind,
        status: SpanStatus::Unset,
        segment: false,
        attributes,
        resource: None,
        ..root.clone()
    }
}

/// Batches of `per` spans, cut from whole traces as a Collector or an SDK
/// cuts them, ending over the last minute.
fn web_batches(rng: &mut Rng, total: usize, per: usize) -> Vec<Batch> {
    let now = now_ns();
    let (mut batches, mut spans, mut made) = (Vec::new(), Vec::with_capacity(per), 0);
    while made < total {
        let project = i64::try_from(1 + rng.below(4)).unwrap_or(1);
        let end = now - i64::try_from(rng.below(60_000_000_000)).unwrap_or(0);
        for span in trace(rng, project, end).into_iter().take(total - made) {
            spans.push(span);
            made += 1;
            if spans.len() == per {
                batches.push(std::mem::replace(&mut spans, Vec::with_capacity(per)));
            }
        }
    }
    if !spans.is_empty() {
        batches.push(spans);
    }
    batches.into_iter().map(batch).collect()
}

fn batch(spans: Vec<Span>) -> Batch {
    let mut batch = Batch::new();
    batch.spans = spans;
    batch.recount();
    batch
}

/// A log line of a web backend at `timestamp`.
fn log(rng: &mut Rng, timestamp: i64, message: String) -> LogRecord {
    let mut attributes = Map::new();
    attributes.insert("pid".into(), json!(4000 + rng.below(8)));
    attributes.insert("req".into(), json!({"id": format!("r-{}", rng.hex(8))}));
    attributes.insert("responseTime".into(), json!(rng.below(900)));
    LogRecord {
        project_id: i64::try_from(1 + rng.below(4)).unwrap_or(1),
        timestamp,
        observed_at: timestamp,
        source: LogSource::Logtail,
        level: LogLevel::Info,
        level_unknown: false,
        message,
        service: Some("api".into()),
        trace_id: Some(rng.hex(32)),
        span_id: None,
        attributes,
    }
}

/// What a producer pushed, and how often it found its queue full.
#[derive(Default)]
struct Pushed {
    rows: u64,
    heap: usize,
    batches: u64,
    waited: u64,
}

impl Pushed {
    fn count(&mut self, rows: usize, heap: usize, waited: bool) {
        self.rows += rows as u64;
        self.heap += heap;
        self.batches += 1;
        self.waited += u64::from(waited);
    }

    #[expect(clippy::cast_precision_loss, reason = "a share to 2 digits")]
    fn full(&self) -> f64 {
        100.0 * self.waited as f64 / self.batches.max(1) as f64
    }
}

/// Pushes logs to `queue`, as `make` makes them, until `stop`: a batch
/// every 100 ms when `paced`, as fast as the writer takes them when not.
fn feed_logs(
    queue: &davy::logs::store::LogQueue,
    stop: &AtomicBool,
    paced: bool,
    mut make: impl FnMut() -> Vec<LogRecord>,
) -> Result<Pushed> {
    let mut pushed = Pushed::default();
    let mut next = Instant::now();
    while !stop.load(Relaxed) {
        if paced {
            thread::sleep(next.saturating_duration_since(Instant::now()));
            next += Duration::from_millis(100);
        }
        let batch = make();
        let (rows, heap) = (batch.len(), batch.iter().map(davy::heap::of_record).sum());
        let mut waited = false;
        while !queue.has_room(&batch) && !stop.load(Relaxed) {
            waited = true;
            thread::sleep(Duration::from_millis(1));
        }
        match queue.push(batch) {
            Ok(()) => pushed.count(rows, heap, waited),
            Err(QueueError::Full) => {}
            Err(QueueError::TooLarge) => bail!("a log batch is larger than the log queue"),
            Err(QueueError::Stopped) => bail!("the log writer stopped"),
        }
    }
    Ok(pushed)
}

/// Pushes `batch` once the trace queue has room for it.
fn push_spans(writer: &TraceWriter, batch: Batch, pushed: &mut Pushed) -> Result<()> {
    let (rows, heap) = (batch.spans.len(), batch.heap());
    let mut waited = false;
    while !writer.queue.has_room(&batch) {
        waited = true;
        thread::sleep(Duration::from_millis(1));
    }
    match writer.queue.push(batch) {
        Ok(()) => {
            pushed.count(rows, heap, waited);
            Ok(())
        }
        Err(e) => bail!("the trace queue refused a batch it had room for: {e:?}"),
    }
}

fn join(thread: thread::JoinHandle<()>, what: &str) -> Result<()> {
    thread
        .join()
        .map_err(|_panic| anyhow::anyhow!("the {what} panicked"))
}

#[expect(clippy::cast_precision_loss, reason = "bytes to 3 digits")]
fn mib(bytes: impl TryInto<u64>) -> f64 {
    bytes.try_into().unwrap_or(u64::MAX) as f64 / MIB
}

/// Spans of a web backend as fast as the trace writer takes them, with
/// 10,000 logs a second beside them.
fn ingest(data: &Path, total: usize, sampler: &Sampler, out: &mut impl Write) -> Result<()> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let batches = web_batches(&mut rng, total, 500);
    let base = sampler.take();
    let traces = TraceWriter::start_on(data.join("traces"), floor::roomy)?;
    let logs = LogWriter::start(data.join("logs"), 30, no_overrides())?;
    let stop = AtomicBool::new(false);
    let (spans, logged, took) = thread::scope(|scope| -> Result<_> {
        let feeder = scope.spawn(|| {
            let mut rng = Rng(0x2545_f491_4f6c_dd1d);
            feed_logs(&logs.queue, &stop, true, || {
                let now = now_ns();
                let message = || "request completed".to_owned();
                (0..1_000).map(|_| log(&mut rng, now, message())).collect()
            })
        });
        let started = Instant::now();
        let mut spans = Pushed::default();
        for batch in batches {
            push_spans(&traces, batch, &mut spans)?;
        }
        drop(traces.queue);
        join(traces.thread, "trace writer")?;
        let took = started.elapsed();
        stop.store(true, Relaxed);
        let logged = feeder
            .join()
            .map_err(|_panic| anyhow::anyhow!("the feeder panicked"))??;
        Ok((spans, logged, took))
    })?;
    drop(logs.queue);
    join(logs.thread, "log writer")?;
    let peak = sampler.take();
    let secs = took.as_secs_f64();
    #[expect(clippy::cast_precision_loss, reason = "counts to 3 digits")]
    let (rate, per) = (spans.rows as f64 / secs, spans.heap as f64 / total as f64);
    writeln!(
        out,
        "ingest: {} spans ({per:.0} B of heap each) in {secs:.2}s: {rate:.0} spans/s, the queue full before {:.0}% of batches; {} logs beside them",
        spans.rows,
        spans.full(),
        logged.rows,
    )?;
    writeln!(out, "ingest: {base} with the spans made; peak {peak}")?;
    Ok(())
}

/// 64 texts of 8 KiB of words and ids, as long messages and long
/// attributes hold, made once so the floods are not slowed by making them.
struct Texts(Vec<String>);

const WORDS: [&str; 16] = [
    "order", "cart", "payment", "timeout", "retry", "user", "session", "query", "index", "cache",
    "miss", "upstream", "latency", "worker", "batch", "commit",
];

impl Texts {
    fn new(rng: &mut Rng) -> Self {
        let texts = (0..64)
            .map(|_| {
                let mut t = String::with_capacity(8_300);
                while t.len() < 8_192 {
                    if rng.below(4) == 0 {
                        t.push_str(&rng.hex(8));
                    } else {
                        t.push_str(rng.pick(&WORDS));
                    }
                    t.push(' ');
                }
                t
            })
            .collect();
        Self(texts)
    }

    /// `len` bytes of text, starting with an id of its own.
    fn take(&self, rng: &mut Rng, len: usize) -> String {
        let mut t = String::with_capacity(len + 8_192);
        t.push_str(&rng.hex(16));
        while t.len() < len {
            t.push(' ');
            let i = usize::try_from(rng.below(64)).unwrap_or(0);
            t.push_str(&self.0[i]);
        }
        t.truncate(len);
        t
    }
}

/// 100 spans as heavy as the limits let them be: 8 attributes of 7,900
/// bytes, just under the 64 KiB a span's attributes may weigh. Their ends
/// alternate between today and yesterday, the 2 days the writer keeps open.
fn heavy_spans(rng: &mut Rng, texts: &Texts) -> Batch {
    let now = now_ns();
    let mut spans = web_batches(rng, 100, 100)
        .pop()
        .map(|b| b.spans)
        .unwrap_or_default();
    for (i, span) in spans.iter_mut().enumerate() {
        span.end = now - i64::try_from(i % 2).unwrap_or(0) * DAY_NS;
        span.attributes = (0..8)
            .map(|k| (format!("attr.{k}"), AttrValue::Str(texts.take(rng, 7_900))))
            .collect();
    }
    batch(spans)
}

/// 100 logs of 60,000-byte messages, over today and the 2 days before,
/// the 3 days the log writer keeps open.
fn heavy_logs(rng: &mut Rng, texts: &Texts) -> Vec<LogRecord> {
    let now = now_ns();
    (0..100)
        .map(|i| {
            let message = texts.take(rng, 60_000);
            log(rng, now - (i % 3) * DAY_NS, message)
        })
        .collect()
}

/// Both writers, or one of them as `flood` says, flooded with heavy rows
/// for `seconds`; the other is started and left idle.
fn limits(
    data: &Path,
    (seconds, flood): (u64, &str),
    sampler: &Sampler,
    out: &mut impl Write,
) -> Result<()> {
    let texts = Texts::new(&mut Rng(0x1234_5678_9abc_def1));
    let base = sampler.take();
    let traces = TraceWriter::start_on(data.join("traces"), floor::roomy)?;
    let logs = LogWriter::start(data.join("logs"), 30, no_overrides())?;
    let stop = AtomicBool::new(false);
    let (spans, logged) = thread::scope(|scope| -> Result<_> {
        let feeder = scope.spawn(|| {
            let mut rng = Rng(0x2545_f491_4f6c_dd1d);
            let next = || heavy_logs(&mut rng, &texts);
            if flood == "spans" {
                stop.store(true, Relaxed);
            }
            feed_logs(&logs.queue, &stop, false, next)
        });
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut spans = Pushed::default();
        let until = Instant::now() + Duration::from_secs(seconds);
        if flood == "logs" {
            thread::sleep(until.saturating_duration_since(Instant::now()));
        }
        while Instant::now() < until {
            push_spans(&traces, heavy_spans(&mut rng, &texts), &mut spans)?;
        }
        stop.store(true, Relaxed);
        let logged = feeder
            .join()
            .map_err(|_panic| anyhow::anyhow!("the feeder panicked"))??;
        Ok((spans, logged))
    })?;
    let full = sampler.take();
    drop(traces.queue);
    drop(logs.queue);
    join(traces.thread, "trace writer")?;
    join(logs.thread, "log writer")?;
    let after = sampler.take();
    #[expect(clippy::cast_precision_loss, reason = "a rate to 3 digits")]
    let rate = |p: &Pushed| mib(p.heap) / seconds as f64;
    writeln!(
        out,
        "limits: {} heavy spans, {:.0} MiB/s of heap, queue full before {:.0}% of batches; {} heavy logs, {:.0} MiB/s, queue full before {:.0}%; {seconds}s, flooding {flood}",
        spans.rows,
        rate(&spans),
        spans.full(),
        logged.rows,
        rate(&logged),
        logged.full(),
    )?;
    writeln!(
        out,
        "limits: before, {base}; peak while flooded, {full}; peak while the writers closed, {after}"
    )?;
    Ok(())
}

fn main() -> Result<()> {
    let usage = "usage: span_ingest ingest DATA [SPANS] | span_ingest limits DATA [SECONDS [both|spans|logs]]";
    let mut args = std::env::args().skip(1);
    let part = args.next().context(usage)?;
    let data = PathBuf::from(args.next().context(usage)?);
    if data.exists() {
        bail!("{} exists; give a directory that does not", data.display());
    }
    let number = args
        .next()
        .map(|n| n.parse::<u64>())
        .transpose()
        .context(usage)?;
    let sampler = Sampler::start();
    let mut out = std::io::stdout();
    writeln!(out, "start: {}", Mem::now()?)?;
    match part.as_str() {
        "ingest" => {
            let total = usize::try_from(number.unwrap_or(300_000))?;
            ingest(&data, total, &sampler, &mut out)?;
        }
        "limits" => {
            let flood = args.next().unwrap_or_else(|| "both".into());
            if !["both", "spans", "logs"].contains(&flood.as_str()) {
                bail!(usage);
            }
            let seconds = number.unwrap_or(20);
            limits(&data, (seconds, &flood), &sampler, &mut out)?;
        }
        _ => bail!(usage),
    }
    sampler.finish();
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(hwm) = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))
    {
        writeln!(
            out,
            "end: the highest resident memory, VmHWM, {}",
            hwm.trim()
        )?;
    }
    Ok(())
}
