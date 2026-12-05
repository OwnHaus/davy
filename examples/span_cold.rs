//! Measures cold span files as Davy writes them. See "Cold span files"
//! under "Traces" in docs/design.md.
//!
//! cargo run --release --features fake-store --example span_cold -- DATA [SPANS] [LATENCY_MS]
//!
//! SPANS (1,000,000 by default) spans in traces of ten, of two projects,
//! go through a trace writer to the day 11 days back, and a fifth as many
//! each to the days 10 and 12 back. A second trace writer, with 3 hot
//! days, turns the three days cold, and the cold files then move to the
//! test object store, in this process on a loopback port, whose answers
//! wait LATENCY_MS (30 by default). Printed for the hot days, the cold
//! files and their stubs on the store: sizes and blocks, trace lookups by
//! id with their day and without it (newest day first, then the older
//! neighbour of the day that held it), found and not there, a search of
//! failed spans and `span_stats` by name over segments and over all
//! spans. DATA, which must not exist, gets a few hundred MB; remove it
//! after.

use anyhow::{Result, bail};
use davy::{
    cold_store::fake::Fake,
    logs::store::cold::{Kind, remote::Remote},
    retention::TraceLock,
    time::{DAY_NS, day_of, midnight, now_ns},
    traces::{
        AttrValue, Batch, Span, SpanKind, SpanSource, SpanStatus,
        store::{
            Retention, TraceWriter,
            cold::bench::{self, Blocks},
            floor, lock_dir, read_trace,
        },
    },
};
use jiff::civil::Date;
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// Spans a trace.
const TRACE: u64 = 10;
/// Lookups of each kind on local disk, and on the store.
const LOOKUPS: u64 = 200;
const STORE_LOOKUPS: u64 = 40;
const ROOTS: [&str; 3] = ["GET /cart", "POST /checkout", "GET /products/:id"];
const CHILDREN: [(&str, &str); 4] = [
    ("SELECT carts", "db"),
    ("UPDATE orders", "db"),
    ("GET user:*", "cache"),
    ("POST /payments", "http.client"),
];

/// The three days, newest first, and their spans.
struct Days {
    days: [Date; 3],
    spans: [u64; 3],
}

impl Days {
    fn big(&self) -> Date {
        self.days[1]
    }
}

fn out(line: &str) -> Result<()> {
    writeln!(std::io::stdout(), "{line}")?;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(data) = args.first().map(PathBuf::from) else {
        bail!("usage: span_cold DATA [SPANS] [LATENCY_MS]");
    };
    if data.exists() {
        bail!("{} exists", data.display());
    }
    let n: u64 = args.get(1).map_or(Ok(1_000_000), |s| s.parse())?;
    let latency: u64 = args.get(2).map_or(Ok(30), |s| s.parse())?;
    let root = davy::traces::store::dir(&data);
    let back = |d: i64| day_of(now_ns() - d * DAY_NS);
    let days = Days {
        days: [back(10), back(11), back(12)],
        spans: [n / 5, n, n / 5],
    };
    let start = Instant::now();
    fill(&root, &days)?;
    out(&format!(
        "wrote {} spans to {} days in {:.1} s",
        days.spans.iter().sum::<u64>(),
        days.days.len(),
        start.elapsed().as_secs_f64()
    ))?;
    out(&format!(
        "hot day of {n} spans: {}",
        per_span(size(&root.join(days.big().to_string()), "")?, n)
    ))?;
    lookups(&root, &days, "hot", LOOKUPS, None)?;
    turn_cold(&root, &days)?;
    cold_sizes(&root, &days, "dsc")?;
    lookups(&root, &days, "cold", LOOKUPS, None)?;
    scans(&root, days.big(), "cold", None)?;
    let fake = Fake::start();
    let remote = Remote::new(
        fake.config("bucket", "davy"),
        Fake::key(),
        Kind::Spans,
        "5eed5eed5eed5eed".into(),
    )?;
    bench::upload(&root, Arc::new(remote))?;
    cold_sizes(&root, &days, "dsr")?;
    fake.faults().latency = Duration::from_millis(latency);
    let label = format!("store at {latency} ms");
    lookups(&root, &days, &label, STORE_LOOKUPS, Some(&fake))?;
    scans(&root, days.big(), &label, Some(&fake))
}

/// Writes the spans of each day through a trace writer, which stops after
/// them.
fn fill(root: &Path, days: &Days) -> Result<()> {
    let writer = TraceWriter::start_on(root.to_owned(), floor::roomy)?;
    for (no, (day, n)) in days.days.iter().zip(days.spans).enumerate() {
        let mut sent = 0;
        while sent < n {
            let mut batch = Batch::new();
            for i in sent..n.min(sent + 1_000) {
                batch.spans.push(span(no as u64, *day, i, n));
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
    }
    drop(writer.queue);
    if writer.thread.join().is_err() {
        bail!("the trace writer panicked");
    }
    Ok(())
}

/// SplitMix64.
fn mix(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The id of trace `t` of day `no`; day 9 holds none.
fn trace_id(no: u64, t: u64) -> [u8; 16] {
    let a = mix((no << 48) | t);
    let mut id = [0; 16];
    id[..8].copy_from_slice(&a.to_le_bytes());
    id[8..].copy_from_slice(&mix(a).to_le_bytes());
    id
}

/// The project of trace `t`.
fn project(t: u64) -> i64 {
    1 + i64::try_from(t % 2).expect("below 2")
}

/// Span `i` of the `n` of `day`, day `no`: the root of its trace or a
/// child, 1% failed, ends spread over the day.
fn span(no: u64, day: Date, i: u64, n: u64) -> Span {
    let (t, nth) = (i / TRACE, i % TRACE);
    let x = mix((no << 48) | i);
    let pick = |len: usize| usize::try_from(x % len as u64).expect("small");
    let segment = nth == 0;
    let (name, op) = if segment {
        (ROOTS[pick(ROOTS.len())], "http.server")
    } else {
        CHILDREN[pick(CHILDREN.len())]
    };
    let step = (DAY_NS - 1) / i64::try_from(n).expect("spans fit");
    let mut attributes = vec![
        ("host.name".into(), AttrValue::Str(format!("web-{}", x % 4))),
        ("thread.id".into(), AttrValue::Int((x % 64).cast_signed())),
    ];
    if segment {
        attributes.extend([
            ("http.response.status_code".into(), AttrValue::Int(200)),
            ("sentry.release".into(), AttrValue::Str("shop@4.2.0".into())),
            (
                "sentry.environment".into(),
                AttrValue::Str("production".into()),
            ),
            ("user.id".into(), AttrValue::Str(format!("u{}", t % 5_000))),
        ]);
    }
    Span {
        project_id: project(t),
        trace_id: trace_id(no, t),
        span_id: mix(x).to_le_bytes(),
        parent_span_id: (!segment).then(|| mix((no << 48) | (t * TRACE)).to_le_bytes()),
        end: midnight(day) + step * i64::try_from(i).expect("spans fit"),
        // Mostly short, now and then up to a few seconds.
        duration: (x % 1_000).pow(2) * 2_000 + x % 1_000_000,
        name: name.into(),
        op: Some(op.into()),
        service: Some("checkout".into()),
        kind: if segment {
            SpanKind::Server
        } else {
            SpanKind::Client
        },
        status: if (x >> 20).is_multiple_of(100) {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        segment,
        source: SpanSource::Otlp,
        attributes,
        resource: None,
    }
}

/// Turns the days cold through a trace writer with 3 hot days, which
/// stops once their hot indexes are gone.
fn turn_cold(root: &Path, days: &Days) -> Result<()> {
    let lock = TraceLock::default().with_dir(&lock_dir(root));
    let retention = Retention::new(30, || Ok(HashMap::new()), lock).with_hot_days(Some(3));
    let start = Instant::now();
    let writer = TraceWriter::start(root.to_owned(), true, retention, None)?;
    let mut turned = Vec::new();
    while turned.len() < days.days.len() {
        for (day, n) in days.days.iter().zip(days.spans) {
            if !turned.contains(day) && !root.join(day.to_string()).exists() {
                turned.push(*day);
                out(&format!(
                    "{day} ({n} spans) cold after {:.1} s",
                    start.elapsed().as_secs_f64()
                ))?;
            }
        }
        // Not a test: the writer turns a day on its commit tick.
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(writer.queue);
    if writer.thread.join().is_err() {
        bail!("the trace writer panicked");
    }
    Ok(())
}

/// The bytes of the files under `dir`, its subdirectories included, whose
/// names end in `ext` (every file for "").
fn size(dir: &Path, ext: &str) -> Result<u64> {
    let mut bytes = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            bytes += size(&entry.path(), ext)?;
        } else if entry.file_name().to_string_lossy().ends_with(ext) {
            bytes += meta.len();
        }
    }
    Ok(bytes)
}

#[expect(clippy::cast_precision_loss, reason = "ratios to 2 digits")]
fn ratio(a: u64, b: u64) -> f64 {
    a as f64 / b as f64
}

fn per_span(bytes: u64, spans: u64) -> String {
    format!(
        "{}, {:.1} bytes per span",
        davy::text::size(bytes),
        ratio(bytes, spans)
    )
}

/// The size of each day's files ending in `ext`, and the blocks of the big
/// day.
fn cold_sizes(root: &Path, days: &Days, ext: &str) -> Result<()> {
    let cold = root.join(davy::logs::store::cold::DIR);
    for (day, n) in days.days.iter().zip(days.spans) {
        let bytes = size(&cold.join(day.to_string()), ext)?;
        out(&format!("{day}, .{ext}: {}", per_span(bytes, n)))?;
    }
    if ext == "dsc" {
        let count = |b| bench::scan(root, days.big(), b).map(|s| s.blocks);
        out(&format!(
            "blocks of {}: {}, with the segment bit {}, error blocks {}",
            days.big(),
            count(Blocks::All)?,
            count(Blocks::Segments)?,
            count(Blocks::Errors)?
        ))?;
    }
    Ok(())
}

/// The median of `times`, in ms.
fn median(mut times: Vec<Duration>) -> f64 {
    times.sort_unstable();
    times
        .get(times.len() / 2)
        .map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

/// One lookup of a trace: its time, the spans found, the cold blocks read
/// and the ranged GETs it took.
struct Lookup {
    time: Duration,
    spans: usize,
    blocks: u64,
    gets: u32,
}

/// Looks `trace` of `project` up on `days`, newest first, stopping after
/// the older neighbour of the first day that holds it.
fn lookup(
    root: &Path,
    days: &[Date],
    project: i64,
    trace: [u8; 16],
    fake: Option<&Fake>,
) -> Result<Lookup> {
    let gets = || fake.map_or(0, |f| f.counts().ranges);
    let before = gets();
    let start = Instant::now();
    let (mut spans, mut found_at) = (0, None);
    for (i, day) in days.iter().enumerate() {
        if found_at.is_some_and(|f| i > f + 1) {
            break;
        }
        let found = read_trace(root, *day, project, trace)?.len();
        if found > 0 && found_at.is_none() {
            found_at = Some(i);
        }
        spans += found;
    }
    let time = start.elapsed();
    let gets = gets() - before;
    let mut blocks = 0;
    for day in days.iter().take(found_at.map_or(days.len(), |f| f + 2)) {
        let (_, read) = bench::trace_blocks(root, *day, project.cast_unsigned(), &trace)?;
        blocks += u64::try_from(read)?;
    }
    Ok(Lookup {
        time,
        spans,
        blocks,
        gets,
    })
}

/// Trace lookups of `count` ids of the big day and `count` stored nowhere,
/// with their day and without it.
fn lookups(root: &Path, days: &Days, label: &str, count: u64, fake: Option<&Fake>) -> Result<()> {
    let traces = days.spans[1] / TRACE;
    for what in ["found", "not there"] {
        // Day 9 holds no trace.
        let id = |c: u64| match what {
            "found" => (c * traces / count, 1),
            _ => (c, 9),
        };
        for (scope, these) in [
            ("with its day", &days.days[1..2]),
            ("without a day", &days.days[..]),
        ] {
            let mut all = Vec::new();
            for c in 0..count {
                let (t, no) = id(c);
                let l = lookup(root, these, project(t), trace_id(no, t), fake)?;
                let want = if what == "found" { TRACE } else { 0 };
                if u64::try_from(l.spans)? != want {
                    bail!("trace {t} of day {no}: {} spans, not {want}", l.spans);
                }
                all.push(l);
            }
            let blocks = ratio(all.iter().map(|l| l.blocks).sum(), count);
            let gets = ratio(all.iter().map(|l| u64::from(l.gets)).sum(), count);
            out(&format!(
                "{label}: trace {what}, {scope}: {:.2} ms, {blocks:.1} blocks, {gets:.1} GETs",
                median(all.into_iter().map(|l| l.time).collect())
            ))?;
        }
    }
    Ok(())
}

/// A search of failed spans, and `span_stats` by name over segments and
/// over all spans of `day`, with p50, p95 and p99 of each name, each the
/// median of 3 runs.
fn scans(root: &Path, day: Date, label: &str, fake: Option<&Fake>) -> Result<()> {
    for (what, which) in [
        ("failed spans", Blocks::Errors),
        ("span_stats, segments", Blocks::Segments),
        ("span_stats, all spans", Blocks::All),
    ] {
        let mut times = Vec::new();
        let mut summary = String::new();
        for _ in 0..3 {
            let before = fake.map_or(0, |f| f.counts().ranges);
            let start = Instant::now();
            // A store too slow for the budget fails the scan.
            let mut s = match bench::scan(root, day, which) {
                Ok(s) => s,
                Err(e) => {
                    let after = start.elapsed().as_secs_f64();
                    out(&format!(
                        "{label}: {what}: failed after {after:.1} s: {e:#}"
                    ))?;
                    break;
                }
            };
            let mut matched = 0;
            for g in s.groups.values_mut() {
                g.durations.sort_unstable();
                let at = |p: usize| g.durations[(g.durations.len() - 1) * p / 100];
                std::hint::black_box((at(50), at(95), at(99)));
                matched += g.count;
            }
            times.push(start.elapsed());
            let gets = fake.map_or(0, |f| f.counts().ranges) - before;
            summary = format!(
                "{} blocks, {gets} GETs, {matched} spans of {} names",
                s.blocks,
                s.groups.len()
            );
        }
        if !times.is_empty() {
            let ms = median(times);
            out(&format!("{label}: {what}: {ms:.1} ms, {summary}"))?;
        }
    }
    Ok(())
}
