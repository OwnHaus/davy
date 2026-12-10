//! The status page spike, "Spike numbers to measure" under "A public
//! status page" in docs/design.md. It builds a data directory with one
//! page of 20 components, 90 days of rollups and 3 open incidents, starts
//! the server's router in this process on a loopback port, and runs
//! keep-alive readers of the gzip page at 100, 1,000 and 10,000
//! connections for SECONDS each, while a log feeder posts as fast as
//! ingest takes and a monitor goes down and up every 5 s. Then it checks
//! that the page, the JSON and the feed read nothing from the database,
//! and builds a second data directory with 20 pages at every limit for
//! the rebuild times, the web UI's poll and the rollup.
//!
//! cargo run --release --example status_spike -- run DATA [SECONDS]
//!
//! The clients run as child processes of this binary: `readers ADDR PATH
//! CONNS SECONDS RATE` and `logs ADDR KEY SECONDS WORKERS`.

#[path = "status_spike/limits.rs"]
mod limits;
#[path = "status_spike/load.rs"]
mod load;
#[path = "shared/pino.rs"]
mod pino;
#[path = "status_spike/seed.rs"]
mod seed;
#[path = "status_spike/server.rs"]
mod server;

use anyhow::{Context, Result, bail};
use davy::{
    monitor::{Outcome, Reason, cert::Certificate, check::Checked},
    store::{self, Job},
};
use server::Server;
use std::{
    io::Write,
    net::SocketAddr,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
};

/// A duration in milliseconds, three decimals below 10 ms.
pub struct Millis(pub Duration);

impl std::fmt::Display for Millis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = self.0.as_secs_f64() * 1000.0;
        if ms < 10.0 {
            write!(f, "{ms:.3} ms")
        } else {
            write!(f, "{ms:.0} ms")
        }
    }
}

const MIB: f64 = 1024.0 * 1024.0;

/// The resident memory of this process, in bytes, as `ps` reports it.
fn rss() -> Result<u64> {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()?;
    Ok(String::from_utf8(out.stdout)?.trim().parse::<u64>()? * 1024)
}

/// The CPU time this process has used, user and system, as `ps` reports
/// it, `[hh:]mm:ss.cc`.
fn cpu() -> Result<Duration> {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "cputime=", "-p", &pid])
        .output()?;
    let text = String::from_utf8(out.stdout)?;
    let mut secs = 0.0;
    for part in text.trim().split(':') {
        secs = secs * 60.0 + part.parse::<f64>()?;
    }
    Ok(Duration::from_secs_f64(secs))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a size for a report, far below 2^52"
)]
fn mib(bytes: u64) -> f64 {
    bytes as f64 / MIB
}

/// A client process of this binary.
struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Client {
    /// Starts a client with `args` and waits until it is connected.
    async fn start(args: &[String]) -> Result<Self> {
        let mut child = tokio::process::Command::new(std::env::current_exe()?)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let mut lines = BufReader::new(stdout).lines();
        match lines.next_line().await? {
            Some(l) if l == "ready" => Ok(Self {
                child,
                stdin,
                lines,
            }),
            other => bail!("client {args:?} said {other:?}"),
        }
    }

    async fn go(&mut self) -> Result<()> {
        self.stdin.write_all(b"go\n").await?;
        Ok(self.stdin.flush().await?)
    }

    /// The numbers of the client's `done` line, once it exits.
    async fn done(mut self) -> Result<Vec<f64>> {
        let line = self
            .lines
            .next_line()
            .await?
            .context("client said nothing")?;
        let status = self.child.wait().await?;
        anyhow::ensure!(status.success(), "client exited with {status}");
        let fields = line.strip_prefix("done ").context("no done line")?;
        Ok(fields
            .split(' ')
            .map(str::parse)
            .collect::<Result<_, _>>()?)
    }
}

/// What the log feeder took in a phase, in rows a second.
async fn feeder(addr: SocketAddr, key: &str, secs: u64) -> Result<Client> {
    let args = ["logs", &addr.to_string(), key, &secs.to_string(), "4"];
    Client::start(&args.map(str::to_owned)).await
}

fn ingest_line(v: &[f64]) -> String {
    format!(
        "{:.0} log rows a second ({} responses 429 or 503, {} failed)",
        v[0] / v[1],
        v[2],
        v[3]
    )
}

/// The log feeder alone for `secs`, as rows a second.
async fn ingest_alone(server: &Server, key: &str, secs: u64, out: &mut impl Write) -> Result<f64> {
    let mut feed = feeder(server.addr, key, secs).await?;
    let used = cpu()?;
    feed.go().await?;
    let v = feed.done().await?;
    let used = cpu()?.saturating_sub(used);
    writeln!(out, "  ingest alone: {}", ingest_line(&v))?;
    writeln!(
        out,
        "    server process CPU {:.1} s in {:.1} s",
        used.as_secs_f64(),
        v[1]
    )?;
    Ok(v[0] / v[1])
}

/// The flipped component's status in the page as served.
fn shown(server: &Server, component: i64) -> Result<(usize, String)> {
    let built = server
        .cache
        .on_slug("acme")
        .flatten()
        .context("acme not built")?;
    let doc: serde_json::Value = serde_json::from_slice(&built.rendered.json.plain)?;
    let status = doc["components"]
        .as_array()
        .and_then(|cs| cs.iter().find(|c| c["id"] == component))
        .and_then(|c| c["status"].as_str())
        .context("no flipped component in the JSON")?
        .to_owned();
    Ok((Arc::as_ptr(&built) as usize, status))
}

/// One change of the flipped monitor, through the writer as a check
/// would store it, and the time from the writer storing it until the
/// served page shows `expect`.
async fn flip(server: &Server, site: &seed::Served, down: bool) -> Result<Duration> {
    let checks = if down { 2 } else { 1 };
    for _ in 0..checks {
        let outcome = if down {
            Outcome::Down(Reason::Status(500))
        } else {
            Outcome::Up
        };
        let job = Job::Check {
            monitor: site.flip,
            at: davy::time::now_ms(),
            checked: Checked {
                outcome,
                status: Some(if down { 500 } else { 200 }),
                ms: 40,
                certificate: Certificate::None,
                url: None,
            },
            warns: false,
        };
        store::submit(&server.writer.sender, job)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    let stored = Instant::now();
    let expect = if down { "major_outage" } else { "operational" };
    let mut seen = 0;
    loop {
        let (build, status) = shown(server, site.component)?;
        if build != seen {
            seen = build;
            if status == expect {
                return Ok(stored.elapsed());
            }
        }
        if stored.elapsed() > Duration::from_secs(10) {
            bail!("the page did not show {expect} within 10 s");
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Takes the flipped monitor down and up every 5 s until `stop`.
async fn flipper(server: &Server, site: &seed::Served, stop: &AtomicBool) -> Result<Vec<Duration>> {
    let mut times = Vec::new();
    let mut down = true;
    while !stop.load(Relaxed) {
        let start = Instant::now();
        times.push(flip(server, site, down).await?);
        down = !down;
        if let Some(rest) = Duration::from_secs(5).checked_sub(start.elapsed()) {
            tokio::time::sleep(rest).await;
        }
    }
    if !down {
        flip(server, site, false).await?;
    }
    Ok(times)
}

/// Samples [`rss`] every 200 ms until `stop`, and keeps the peak.
async fn sample(peak: &AtomicU64, stop: &AtomicBool) -> Result<()> {
    while !stop.load(Relaxed) {
        peak.fetch_max(rss()?, Relaxed);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

/// One phase of readers: `conns` connections, paced to `pace` requests
/// a second when not 0, with the feeder beside them, and the flipper
/// when `flipping`.
async fn phase(
    server: &Server,
    site: &seed::Served,
    (conns, pace, secs, flipping): (usize, u64, u64, bool),
    out: &mut impl Write,
) -> Result<()> {
    let before = rss()?;
    let args = [
        "readers".to_owned(),
        server.addr.to_string(),
        "/status/acme".to_owned(),
        conns.to_string(),
        secs.to_string(),
        pace.to_string(),
    ];
    let mut readers = Client::start(&args).await?;
    let open = rss()?;
    let mut feed = feeder(server.addr, &site.key, secs).await?;
    let reads = server.cache.reads();
    let (stop, peak) = (AtomicBool::new(false), AtomicU64::new(open));
    let used = cpu()?;
    readers.go().await?;
    feed.go().await?;
    let (flips, sampled, r, f) = tokio::join!(
        async {
            if !flipping {
                return Ok(Vec::new());
            }
            let t = flipper(server, site, &stop).await;
            stop.store(true, Relaxed);
            t
        },
        sample(&peak, &stop),
        async {
            let r = readers.done().await;
            stop.store(true, Relaxed);
            r
        },
        feed.done(),
    );
    let used = cpu()?.saturating_sub(used);
    sampled?;
    let phase = Phase {
        label: (conns, pace, flipping),
        readers: r?,
        ingest: f?,
        cpu: used,
        flips: flips?,
        memory: [before, open, peak.load(Relaxed)],
        reads: server.cache.reads() - reads,
    };
    phase.report(out)
}

/// What one phase measured.
struct Phase {
    /// Connections, pace and whether the monitor changed.
    label: (usize, u64, bool),
    /// The readers' `done` line.
    readers: Vec<f64>,
    /// The feeder's `done` line.
    ingest: Vec<f64>,
    /// The CPU the server process used.
    cpu: Duration,
    flips: Vec<Duration>,
    /// Resident bytes before, with the connections open, and the peak.
    memory: [u64; 3],
    /// Notice pages read from the database.
    reads: u64,
}

impl Phase {
    fn report(&self, out: &mut impl Write) -> Result<()> {
        let (conns, pace, flipping) = self.label;
        let (r, [before, open, peak]) = (&self.readers, self.memory);
        let paced = if pace == 0 {
            String::new()
        } else {
            format!(", paced to {pace} a second")
        };
        let paced = if flipping {
            paced
        } else {
            format!("{paced}, no monitor changes")
        };
        writeln!(
            out,
            "  {conns} connections{paced}: {:.0} requests a second, p50 {} us, p99 {} us, max {} us ({} errors)",
            r[0] / r[2],
            r[3],
            r[4],
            r[5],
            r[1],
        )?;
        writeln!(out, "    beside it: {}", ingest_line(&self.ingest))?;
        writeln!(
            out,
            "    server process CPU {:.1} s in {:.1} s, readers, ingest, flips and sampling together",
            self.cpu.as_secs_f64(),
            r[2],
        )?;
        let worst = self.flips.iter().max().copied().unwrap_or_default();
        let all: Vec<String> = self.flips.iter().map(|d| Millis(*d).to_string()).collect();
        writeln!(
            out,
            "    monitor change to page: max {} of {} changes: {}",
            Millis(worst),
            self.flips.len(),
            all.join(", ")
        )?;
        writeln!(
            out,
            "    memory: {:.1} MiB before, {:.1} MiB with the connections open (+{:.1}), peak {:.1} MiB under load; notice reads {}",
            mib(before),
            mib(open),
            mib(open.saturating_sub(before)),
            mib(peak),
            self.reads,
        )?;
        Ok(())
    }
}

/// Requests that every reader of the page, the JSON and the feed might
/// send, `rounds` times each on one connection, and the SQLite steps
/// they cost; then a notice page and a refresh after a change, which
/// must cost some.
async fn no_reads(server: &Server, data: &Path, out: &mut impl Write) -> Result<()> {
    server.keep.abort();
    // An awaited pass waits for one the aborted task may have started.
    server.cache.refresh().await?;
    let built = server
        .cache
        .on_slug("acme")
        .flatten()
        .context("acme not built")?;
    let r = &built.rendered;
    let mut requests = Vec::new();
    for (path, body) in [
        ("", &r.html),
        ("/status.json", &r.json),
        ("/feed.atom", &r.feed),
    ] {
        for (method, extra) in [
            ("GET", "Accept-Encoding: gzip\r\n".to_owned()),
            ("GET", String::new()),
            ("HEAD", "Accept-Encoding: gzip\r\n".to_owned()),
            (
                "GET",
                format!(
                    "Accept-Encoding: gzip\r\nIf-None-Match: {}\r\n",
                    body.etag_gz
                ),
            ),
            ("GET", format!("If-None-Match: {}\r\n", body.etag)),
        ] {
            requests.push(format!(
                "{method} /status/acme{path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}\r\n"
            ));
        }
    }
    let mut stream = tokio::net::TcpStream::connect(server.addr).await?;
    let mut buf = Vec::new();
    let steps = server.steps.load(Relaxed);
    let mut asked = 0;
    for _ in 0..200 {
        for req in &requests {
            let status = load::exchange(&mut stream, req.as_bytes(), &mut buf).await?;
            anyhow::ensure!(matches!(status, 200 | 304), "{req:?} answered {status}");
            asked += 1;
        }
    }
    let spent = server.steps.load(Relaxed) - steps;
    let id: i64 =
        store::open(data)?.query_row("SELECT max(id) FROM status_notices", [], |r| r.get(0))?;
    let req = format!("GET /status/acme/incidents/{id} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    let before = server.steps.load(Relaxed);
    load::exchange(&mut stream, req.as_bytes(), &mut buf).await?;
    let notice = server.steps.load(Relaxed) - before;
    store::open(data)?.execute("UPDATE status_pages SET version=version+1", [])?;
    let before = server.steps.load(Relaxed);
    server.cache.refresh().await?;
    let rebuilt = server.steps.load(Relaxed) - before;
    writeln!(
        out,
        "  database reads: {asked} requests of the page, the JSON and the feed ran {spent} SQLite steps; a notice page ran {notice}, a rebuild {rebuilt}"
    )?;
    anyhow::ensure!(spent == 0, "the request path read the database");
    anyhow::ensure!(notice > 0 && rebuilt > 0, "the step count counts nothing");
    Ok(())
}

/// Phase one: the served page under readers, ingest and monitor changes.
async fn served(dir: &Path, secs: u64, out: &mut impl Write) -> Result<()> {
    let data = dir.join("serve");
    std::fs::create_dir_all(&data)?;
    let site = seed::served(&store::open(&data)?, davy::time::now_ms())?;
    let server = server::start(&data).await?;
    let built = server
        .cache
        .on_slug("acme")
        .flatten()
        .context("acme not built")?;
    let r = &built.rendered;
    writeln!(
        out,
        "served page: html {} B (gzip {} B), json {} B (gzip {} B), feed {} B (gzip {} B); server at {:.1} MiB",
        r.html.plain.len(),
        r.html.gzip.len(),
        r.json.plain.len(),
        r.json.gzip.len(),
        r.feed.plain.len(),
        r.feed.gzip.len(),
        mib(rss()?),
    )?;
    drop(built);
    let alone = ingest_alone(&server, &site.key, secs, out).await?;
    // No readers: what the sampling, then the flipper, cost ingest.
    phase(&server, &site, (0, 0, secs, false), out).await?;
    for conns in [0, 100, 1_000, 10_000] {
        phase(&server, &site, (conns, 0, secs, true), out).await?;
    }
    for pace in [20_000, 1_000] {
        phase(&server, &site, (1_000, pace, secs, true), out).await?;
    }
    let again = ingest_alone(&server, &site.key, secs, out).await?;
    writeln!(
        out,
        "  ingest alone before and after: {alone:.0} and {again:.0} rows a second"
    )?;
    no_reads(&server, &data, out).await?;
    server.stop();
    let monitors: Vec<i64> = store::open(&data)?
        .prepare("SELECT monitor_id FROM status_components")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    limits::rollups(
        &data,
        &monitors,
        "20 monitors behind one component each",
        out,
    )?;
    Ok(())
}

async fn run(dir: &Path, secs: u64) -> Result<()> {
    let mut out = std::io::stdout();
    let now = davy::time::now_ms();
    let today = (now - davy::status::Day::of(now).start()) / seed::EVERY_MS;
    writeln!(
        out,
        "status spike, {secs} s a phase, rates in requests or rows a second; {} min into the UTC day, {today} checks a monitor today",
        today * seed::EVERY_MS / 60_000
    )?;
    served(dir, secs, &mut out).await?;
    out.flush()?;
    // The limits run in a process of their own, so the memory they report
    // is not what the readers left in this one.
    let limits = dir.join("limits");
    let status = tokio::process::Command::new(std::env::current_exe()?)
        .arg("limits")
        .arg(&limits)
        .status()
        .await?;
    anyhow::ensure!(status.success(), "the limits run failed: {status}");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let usage = "usage: status_spike run DATA [SECONDS] | limits DATA | readers ADDR PATH CONNS SECONDS RATE | logs ADDR KEY SECONDS WORKERS";
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str).context(usage);
    match arg(0)? {
        "run" => {
            let secs = args.get(2).map_or(Ok(30), |s| s.parse()).context(usage)?;
            run(Path::new(arg(1)?), secs).await
        }
        "limits" => limits::run(Path::new(arg(1)?), &mut std::io::stdout()).await,
        "readers" => {
            load::readers(
                arg(1)?.parse()?,
                arg(2)?,
                arg(3)?.parse()?,
                arg(4)?.parse()?,
                arg(5)?.parse()?,
            )
            .await
        }
        "logs" => {
            load::logs(
                arg(1)?.parse()?,
                arg(2)?,
                arg(3)?.parse()?,
                arg(4)?.parse()?,
            )
            .await
        }
        _ => bail!(usage),
    }
}
