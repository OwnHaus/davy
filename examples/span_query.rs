//! Checks the budgets of trace lookups, span search and span stats on a
//! large day and a week of cold days. See "Queries" under "Traces" in
//! docs/design.md.
//!
//! cargo run --release --features fake-store --example span_query -- DATA [HOT] [DAY] [LATENCY_MS] [MODE]
//!
//! HOT spans (5,000,000 by default) in traces of ten, of two projects, go
//! through a trace writer to yesterday, and DAY spans (1,000,000 by
//! default) to each of the seven days 4 to 10 back. Measured with every
//! day hot, then after a second trace writer with 3 hot days turned the
//! week cold, then after the cold files moved to the test object store,
//! in this process on a loopback port, whose answers wait LATENCY_MS (30
//! by default): trace lookups by id with a time near the trace and
//! without one, found and not there, span searches, span stats and the
//! spans of two release cohorts as a comparison reads them, over
//! yesterday or the week and over all eight days. Each line says
//! when a call took longer than its budget. DATA, which must not exist,
//! gets a few GB; remove it after.
//!
//! MODE is `tagged` (the default), `untagged` or `mixed`. `untagged`
//! makes every day's index first as a Davy before the release and
//! environment fields made it, and `mixed` yesterday only, so the writer
//! keeps writing those days without them. Both measure the hot tier
//! only: the cold files take the fields from the stored attributes,
//! whatever the hot index held, so their cold and store tiers are the
//! ones `tagged` measures.

use anyhow::{Result, bail};
use davy::{
    cold_store::fake::Fake,
    logs::store::aggregate::Key,
    logs::store::cold::{Kind, remote::Remote},
    retention::TraceLock,
    time::{DAY_NS, day_of, midnight, now_ns},
    traces::{
        AttrValue, Batch, Span, SpanKind, SpanSource, SpanStatus,
        store::{
            Retention, TraceWriter,
            cold::bench,
            floor, lock_dir,
            query::{
                BUDGET, By, ColdScan, HOT_BUDGET, Kept, Order, Sort, SpanQuery, StatsQuery,
                TraceQuery, search, stats, trace,
            },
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
/// Runs of each search and stats call; the median is printed.
const RUNS: usize = 3;
/// The day number of trace ids stored nowhere.
const NOWHERE: u64 = 99;
/// How far past the budget a cut call may end: the budget is checked
/// between blocks, so a cut call ends after the block it was reading, one
/// GET of the store at most.
const CUT_SLACK: Duration = Duration::from_millis(250);
const ROOTS: [&str; 3] = ["GET /cart", "POST /checkout", "GET /products/:id"];
/// The releases of the segments, by trace: two of one minor version, a
/// third, and a full commit hash, which holds no word the index keeps,
/// so its cohort reads every segment.
const RELEASES: [&str; 4] = [
    "shop@4.2.0",
    "shop@4.2.1",
    "shop@4.3.0",
    "4f1c2a9e8b7d6c5f4e3d2c1b0a9f8e7d6c5b4a39",
];
const CHILDREN: [(&str, &str); 4] = [
    ("SELECT carts", "db"),
    ("UPDATE orders", "db"),
    ("GET user:*", "cache"),
    ("POST /payments", "http.client"),
];

/// The days written, newest first, and their spans: yesterday, then the
/// week of days 4 to 10 back.
struct Days {
    days: Vec<Date>,
    spans: Vec<u64>,
}

impl Days {
    /// The first and last nanosecond of the days `from` to `to` of the
    /// list, both included, `from` the newer.
    fn window(&self, from: usize, to: usize) -> (i64, i64) {
        let end = midnight(self.days[from]) + DAY_NS - 1;
        (midnight(self.days[to]), end)
    }
}

/// Where the spans are at a measurement.
#[derive(Clone, Copy, PartialEq)]
enum Tier {
    Hot,
    Cold,
    Store,
}

impl Tier {
    fn label(self, latency: u64) -> String {
        match self {
            Self::Hot => "hot".into(),
            Self::Cold => "cold".into(),
            Self::Store => format!("store at {latency} ms"),
        }
    }
}

fn out(line: &str) -> Result<()> {
    writeln!(std::io::stdout(), "{line}")?;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(data) = args.first().map(PathBuf::from) else {
        bail!("usage: span_query DATA [HOT] [DAY] [LATENCY_MS] [tagged|untagged|mixed]");
    };
    if data.exists() {
        bail!("{} exists", data.display());
    }
    let hot: u64 = args.get(1).map_or(Ok(5_000_000), |s| s.parse())?;
    let day: u64 = args.get(2).map_or(Ok(1_000_000), |s| s.parse())?;
    let latency: u64 = args.get(3).map_or(Ok(30), |s| s.parse())?;
    let root = davy::traces::store::dir(&data);
    let back = |d: i64| day_of(now_ns() - d * DAY_NS);
    let days = Days {
        days: [1, 4, 5, 6, 7, 8, 9, 10].map(back).to_vec(),
        spans: [hot, day, day, day, day, day, day, day].to_vec(),
    };
    let untagged = match args.get(4).map_or("tagged", String::as_str) {
        "tagged" => 0,
        "mixed" => 1,
        "untagged" => days.days.len(),
        other => bail!("{other}: MODE is tagged, untagged or mixed"),
    };
    for day in &days.days[..untagged] {
        davy::traces::store::untagged_day(&root, *day)?;
    }
    let start = Instant::now();
    fill(&root, &days)?;
    let spans = days.spans.iter().sum::<u64>();
    let bytes = size(&root)?;
    out(&format!(
        "wrote {spans} spans to {} days in {:.1} s, {} on disk, {:.1} B/span",
        days.days.len(),
        start.elapsed().as_secs_f64(),
        davy::text::size(bytes),
        per(bytes, spans),
    ))?;
    measure(&root, &days, Tier::Hot, None, latency)?;
    if untagged > 0 {
        return Ok(());
    }
    turn_cold(&root, &days)?;
    let cold = size(&root.join("cold"))?;
    let week: u64 = days.spans[1..].iter().sum();
    out(&format!(
        "cold: {} on disk, the week's cold files {} ({:.1} B/span)",
        davy::text::size(size(&root)?),
        davy::text::size(cold),
        per(cold, week),
    ))?;
    measure(&root, &days, Tier::Cold, None, latency)?;
    let fake = Fake::start();
    let remote = Remote::new(
        fake.config("bucket", "davy"),
        Fake::key(),
        Kind::Spans,
        "5eed5eed5eed5eed".into(),
    )?;
    bench::upload(&root, Arc::new(remote))?;
    out(&format!(
        "uploaded: {} on disk",
        davy::text::size(size(&root)?)
    ))?;
    fake.faults().latency = Duration::from_millis(latency);
    measure(&root, &days, Tier::Store, Some(&fake), latency)
}

/// Every measurement of one tier.
fn measure(root: &Path, days: &Days, tier: Tier, fake: Option<&Fake>, latency: u64) -> Result<()> {
    let label = tier.label(latency);
    // Yesterday stays hot, so the cold and store tiers look up the week.
    let nth = usize::from(tier != Tier::Hot);
    let count = if fake.is_some() {
        STORE_LOOKUPS
    } else {
        LOOKUPS
    };
    lookups(root, days, (&label, nth), count, fake)?;
    let (own, own_name) = if tier == Tier::Hot {
        (days.window(0, 0), "yesterday")
    } else {
        (days.window(1, days.days.len() - 1), "the week")
    };
    let all = days.window(0, days.days.len() - 1);
    for (window, name) in [(own, own_name), (all, "eight days")] {
        searches(root, window, &format!("{label}, {name}"), fake)?;
        span_stats(root, window, &format!("{label}, {name}"), fake)?;
        cohorts(root, window, &format!("{label}, {name}"), fake)?;
    }
    Ok(())
}

/// Writes the spans of each day through a trace writer, which stops after
/// them.
fn fill(root: &Path, days: &Days) -> Result<()> {
    let writer = TraceWriter::start_on(root.to_owned(), floor::roomy)?;
    for (no, (day, n)) in (0..).zip(days.days.iter().zip(&days.spans)) {
        let mut sent = 0;
        while sent < *n {
            let mut batch = Batch::new();
            for i in sent..(*n).min(sent + 1_000) {
                batch.spans.push(span(no, *day, i, *n));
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

/// The id of trace `t` of day `no`; day [`NOWHERE`] holds none.
fn trace_id(no: u64, t: u64) -> [u8; 16] {
    let a = mix((no << 48) | t);
    let mut id = [0; 16];
    id[..8].copy_from_slice(&a.to_le_bytes());
    id[8..].copy_from_slice(&mix(a).to_le_bytes());
    id
}

/// The release of trace `t`, spread over both projects.
fn release(t: u64) -> &'static str {
    RELEASES[usize::try_from(t / 2 % 4).expect("below 4")]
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
            ("sentry.release".into(), AttrValue::Str(release(t).into())),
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
        service: Some(if segment { "checkout" } else { op }.into()),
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

/// Turns the days past the first cold through a trace writer with 3 hot
/// days, which stops once their hot indexes are gone.
fn turn_cold(root: &Path, days: &Days) -> Result<()> {
    let lock = TraceLock::default().with_dir(&lock_dir(root));
    let retention = Retention::new(30, || Ok(HashMap::new()), lock).with_hot_days(Some(3));
    let start = Instant::now();
    let writer = TraceWriter::start(root.to_owned(), retention, None)?;
    let week = &days.days[1..];
    while week.iter().any(|d| root.join(d.to_string()).exists()) {
        // Not a test: the writer turns a day on its commit tick.
        std::thread::sleep(Duration::from_millis(20));
    }
    out(&format!(
        "the week cold after {:.1} s",
        start.elapsed().as_secs_f64()
    ))?;
    drop(writer.queue);
    if writer.thread.join().is_err() {
        bail!("the trace writer panicked");
    }
    Ok(())
}

/// The bytes of the files under `dir`, its subdirectories included.
fn size(dir: &Path) -> Result<u64> {
    let mut bytes = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        bytes += if meta.is_dir() {
            size(&entry.path())?
        } else {
            meta.len()
        };
    }
    Ok(bytes)
}

#[expect(clippy::cast_precision_loss, reason = "bytes a span to 1 digit")]
fn per(bytes: u64, spans: u64) -> f64 {
    bytes as f64 / spans.max(1) as f64
}

#[expect(clippy::cast_precision_loss, reason = "ratios to 1 digit")]
fn ratio(a: u64, b: u64) -> f64 {
    a as f64 / b as f64
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times.get(times.len() / 2).copied().unwrap_or_default()
}

/// Ranged GETs the store answered so far.
fn gets(fake: Option<&Fake>) -> u64 {
    fake.map_or(0, |f| u64::from(f.counts().ranges))
}

/// `at` as the day it falls on, or "-".
fn day_or_dash(at: Option<i64>) -> String {
    at.map_or_else(|| "-".into(), |at| day_of(at).to_string())
}

/// ", OVER BUDGET" when `time` is past `budget`, or for a call that was
/// cut, ", cut at the budget" while it ended within [`CUT_SLACK`] of it.
fn verdict(time: Duration, budget: Duration, cut: bool) -> &'static str {
    match (cut, time > budget) {
        (_, false) => "",
        (true, _) if time <= budget + CUT_SLACK => ", cut at the budget",
        _ => ", OVER BUDGET",
    }
}

/// Trace lookups of `count` ids of day `nth` of the list and of `count`
/// ids stored nowhere, with a time near the trace and without one.
fn lookups(
    root: &Path,
    days: &Days,
    (label, nth): (&str, usize),
    count: u64,
    fake: Option<&Fake>,
) -> Result<()> {
    let (traces, day) = (days.spans[nth] / TRACE, nth as u64);
    let noon = midnight(days.days[nth]) + DAY_NS / 2;
    for found in [true, false] {
        for at in [Some(noon), None] {
            let (mut times, before) = (Vec::new(), gets(fake));
            let mut stopped = 0;
            for c in 0..count {
                let (t, no) = if found {
                    (c * traces / count, day)
                } else {
                    (c, NOWHERE)
                };
                let q = TraceQuery {
                    trace: trace_id(no, t),
                    project: Some(project(t)),
                    at,
                    kept: Kept::default(),
                };
                let start = Instant::now();
                let got = trace(root, &q)?;
                times.push(start.elapsed());
                let want = if found { TRACE } else { 0 };
                if got.total != want {
                    bail!("trace {t} of day {no}: {} spans, not {want}", got.total);
                }
                stopped += u64::from(got.unscanned_to.is_some());
            }
            let longest = times.iter().max().copied().unwrap_or_default();
            out(&format!(
                "{label}: trace {}, {}: median {:.2} ms, longest {:.1} ms, {:.1} GETs, {stopped} stopped{}",
                if found { "found" } else { "not there" },
                if at.is_some() {
                    "with at"
                } else {
                    "without at"
                },
                ms(median(times)),
                ms(longest),
                ratio(gets(fake) - before, count),
                verdict(longest, HOT_BUDGET + BUDGET, stopped > 0)
            ))?;
        }
    }
    Ok(())
}

/// What one call answered: what it found, where it stopped and the cold
/// tier it read.
struct Answer {
    found: String,
    unscanned_to: Option<i64>,
    cold: Option<ColdScan>,
}

/// Runs `call` [`RUNS`] times and prints the median time and the last
/// answer.
fn timed(label: &str, fake: Option<&Fake>, mut call: impl FnMut() -> Result<Answer>) -> Result<()> {
    let (mut times, mut last, before) = (Vec::new(), None, gets(fake));
    for _ in 0..RUNS {
        let start = Instant::now();
        let a = call()?;
        times.push(start.elapsed());
        last = Some(a);
    }
    let Some(a) = last else {
        return Ok(());
    };
    let rows = a.cold.as_ref().map_or(0, |c| c.rows);
    let failed = if a.cold.as_ref().is_some_and(|c| c.store_failed) {
        ", store failed"
    } else {
        ""
    };
    let time = median(times);
    out(&format!(
        "{label}: {:.1} ms, {}, {rows} cold rows, {:.0} GETs, unscanned to {}{failed}{}",
        ms(time),
        a.found,
        ratio(gets(fake) - before, RUNS as u64),
        day_or_dash(a.unscanned_to),
        verdict(time, BUDGET, a.unscanned_to.is_some())
    ))
}

/// Span searches over `window`.
fn searches(
    root: &Path,
    (since, until): (i64, i64),
    label: &str,
    fake: Option<&Fake>,
) -> Result<()> {
    for (text, order, limit) in [
        ("status:error", Order::Newest, 100),
        ("status:error", Order::Slowest, 100),
        (r"attributes.user\.id:u42", Order::Newest, 100),
        ("duration:>1s", Order::Slowest, 20),
    ] {
        let q = SpanQuery {
            project: None,
            since,
            until,
            text: vec![text.into()],
            order,
            limit,
            kept: Kept::default(),
        };
        let what = format!("{label}: search {text:?} {order:?} {limit}");
        timed(&what, fake, || {
            let s = search(root, &q)?;
            Ok(Answer {
                found: format!("{} spans", s.spans.len()),
                unscanned_to: s.unscanned_to,
                cold: s.cold,
            })
        })?;
    }
    Ok(())
}

/// Span stats over `window`.
fn span_stats(
    root: &Path,
    (since, until): (i64, i64),
    label: &str,
    fake: Option<&Fake>,
) -> Result<()> {
    for (text, by, sort) in [
        (None, By::Name, Sort::P95),
        (Some("segment:true"), By::Name, Sort::P95),
        (None, By::Service, Sort::Total),
        (
            Some("segment:true AND status:error"),
            By::Attribute("user.id".into()),
            Sort::Count,
        ),
    ] {
        let q = StatsQuery {
            project: None,
            since,
            until,
            text: text.into_iter().map(str::to_owned).collect(),
            by: by.clone(),
            sort,
            top: 10,
            values: Vec::new(),
            kept: Kept::default(),
        };
        let what = format!(
            "{label}: stats {} by {by:?} {sort:?}",
            text.unwrap_or("all")
        );
        timed(&what, fake, || {
            let s = stats(root, &q)?;
            Ok(Answer {
                found: format!(
                    "{} spans, {} groups{}",
                    s.total,
                    s.distinct
                        .map_or_else(|| "capped".into(), |d| d.to_string()),
                    s.groups.first().map_or_else(String::new, |g| format!(
                        ", first p50 {} p95 {} p99 {}{}",
                        g.p50,
                        g.p95,
                        g.p99,
                        if g.partial { " partial" } else { "" }
                    ))
                ),
                unscanned_to: s.unscanned_to,
                cold: s.cold,
            })
        })?;
    }
    Ok(())
}

/// The segments of project 1 in two release cohorts over `window`, by
/// the span stats read a comparison makes (`compare::spans`): two
/// releases of one minor version, then a third and a full commit hash.
/// A day with the release field reads both cohorts by its terms; a day
/// without it finds the first by the words of `sentry.release`, and the
/// hash, which holds no word the index keeps, makes it read every segment.
fn cohorts(
    root: &Path,
    (since, until): (i64, i64),
    label: &str,
    fake: Option<&Fake>,
) -> Result<()> {
    for values in [&RELEASES[..2], &RELEASES[2..]] {
        let q = StatsQuery {
            project: Some(1),
            since,
            until,
            text: vec!["segment:true".into()],
            by: By::Release,
            sort: Sort::Count,
            top: values.len(),
            values: values.iter().map(|v| Key::Text((*v).into())).collect(),
            kept: Kept::default(),
        };
        timed(&format!("{label}: cohorts {values:?}"), fake, || {
            let s = stats(root, &q)?;
            let counts: Vec<String> = (s.groups.iter())
                .map(|g| format!("{} p95 {}", g.count, g.p95))
                .collect();
            Ok(Answer {
                found: format!("{} spans: {}", s.total, counts.join(", ")),
                unscanned_to: s.unscanned_to,
                cold: s.cold,
            })
        })?;
    }
    Ok(())
}
