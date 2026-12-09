//! The clients of the spike, each in a process of its own so the server's
//! memory and CPU are its own: keep-alive readers of one status path, and
//! a log feeder that posts gzip NDJSON as fast as the server takes it.
//! Each prints `ready` once connected, waits for a line on stdin, runs,
//! and prints one line of results.

use anyhow::{Context, Result, bail};
use std::{
    io::Write as _,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Semaphore,
};

/// Connections opened at once, under the listen backlog of 128.
const OPENING: usize = 64;

/// Sends `request` on `stream` and reads the whole response into `buf`,
/// and returns its status. Requests are never pipelined, so nothing past
/// the response is left in the stream.
pub async fn exchange(stream: &mut TcpStream, request: &[u8], buf: &mut Vec<u8>) -> Result<u16> {
    stream.write_all(request).await?;
    buf.clear();
    let (end, status, length) = loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(&buf[..end])?;
            let status = head
                .split(' ')
                .nth(1)
                .and_then(|s| s.parse().ok())
                .context("no status line")?;
            // A HEAD answer and a 304 carry a length and no body.
            let bodiless = request.starts_with(b"HEAD ") || status == 304;
            let length = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(name, _)| !bodiless && name.eq_ignore_ascii_case("content-length"))
                .map_or(Ok(0), |(_, v)| v.trim().parse::<usize>())?;
            break (end + 4, status, length);
        }
        buf.reserve(32 * 1024);
        if stream.read_buf(buf).await? == 0 {
            bail!("the server closed the connection");
        }
    };
    while buf.len() < end + length {
        buf.reserve(end + length - buf.len());
        if stream.read_buf(buf).await? == 0 {
            bail!("the server closed the connection mid-body");
        }
    }
    Ok(status)
}

/// `conns` connections to `addr`, [`OPENING`] at a time, each tried
/// again until it opens.
async fn connect(addr: SocketAddr, conns: usize) -> Result<Vec<TcpStream>> {
    let gate = Arc::new(Semaphore::new(OPENING));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..conns {
        let gate = Arc::clone(&gate);
        tasks.spawn(async move {
            let _permit = gate.acquire().await?;
            let mut tries = 0;
            loop {
                match TcpStream::connect(addr).await {
                    Ok(s) => {
                        s.set_nodelay(true)?;
                        return Ok::<_, anyhow::Error>(s);
                    }
                    Err(e) if tries == 50 => return Err(e.into()),
                    Err(_) => {
                        tries += 1;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        });
    }
    let mut streams = Vec::with_capacity(conns);
    while let Some(s) = tasks.join_next().await {
        streams.push(s??);
    }
    Ok(streams)
}

/// Prints `ready` and waits for the parent's line on stdin.
async fn ready() -> Result<()> {
    writeln!(std::io::stdout(), "ready")?;
    std::io::stdout().flush()?;
    let mut line = String::new();
    tokio::io::BufReader::new(tokio::io::stdin())
        .read_line(&mut line)
        .await?;
    Ok(())
}

/// What one reader connection did.
#[derive(Default)]
struct Tally {
    ok: u64,
    errors: u64,
    /// The latency of each good response, in microseconds.
    micros: Vec<u32>,
}

/// One reader: requests `request` on `stream` until `until`, one each
/// `every` when paced, its first after `offset` so that the readers of
/// a paced phase spread over the interval instead of asking at once.
async fn read_loop(
    mut stream: TcpStream,
    request: Arc<[u8]>,
    until: Instant,
    (every, offset): (Option<Duration>, Duration),
) -> Tally {
    let mut tally = Tally::default();
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut tick = every.map(|e| {
        let mut t = tokio::time::interval_at(tokio::time::Instant::now() + offset, e);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        t
    });
    while Instant::now() < until {
        if let Some(t) = tick.as_mut() {
            t.tick().await;
        }
        let start = Instant::now();
        if let Ok(200) = exchange(&mut stream, &request, &mut buf).await {
            tally.ok += 1;
            let us = u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX);
            tally.micros.push(us);
        } else {
            tally.errors += 1;
            break;
        }
    }
    tally
}

/// The `readers` client: `conns` keep-alive connections that each GET
/// `path` with gzip for `secs`, as fast as answered, or `rate` requests a
/// second across them all when `rate` is not 0. Prints `done OK ERRORS
/// SECS P50_US P99_US MAX_US`.
pub async fn readers(
    addr: SocketAddr,
    path: &str,
    conns: usize,
    secs: u64,
    rate: u64,
) -> Result<()> {
    let streams = connect(addr, conns).await?;
    ready().await?;
    let request: Arc<[u8]> = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept-Encoding: gzip\r\nUser-Agent: status-spike\r\n\r\n"
    )
    .into_bytes()
    .into();
    let started = Instant::now();
    let until = started + Duration::from_secs(secs);
    let every = (rate > 0).then(|| {
        Duration::from_secs_f64(f64::from(u32::try_from(conns).unwrap_or(u32::MAX)) / rate_f(rate))
    });
    let mut tasks = tokio::task::JoinSet::new();
    let n = u32::try_from(conns).unwrap_or(u32::MAX).max(1);
    for (i, s) in streams.into_iter().enumerate() {
        let i = u32::try_from(i).unwrap_or(u32::MAX);
        let offset = every.map_or(Duration::ZERO, |e| e * i / n);
        tasks.spawn(read_loop(s, Arc::clone(&request), until, (every, offset)));
    }
    if conns == 0 {
        tokio::time::sleep_until(until.into()).await;
    }
    let mut all = Tally::default();
    while let Some(t) = tasks.join_next().await {
        let t = t?;
        all.ok += t.ok;
        all.errors += t.errors;
        all.micros.extend(t.micros);
    }
    let took = started.elapsed().as_secs_f64();
    all.micros.sort_unstable();
    let at = |q: f64| percentile(&all.micros, q);
    writeln!(
        std::io::stdout(),
        "done {} {} {took:.3} {} {} {}",
        all.ok,
        all.errors,
        at(0.50),
        at(0.99),
        all.micros.last().copied().unwrap_or(0),
    )?;
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a request rate for pacing, far below 2^52"
)]
fn rate_f(rate: u64) -> f64 {
    rate as f64
}

/// The `q` quantile of `sorted`, nearest rank.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "an index into a slice far below 2^52"
)]
pub fn percentile(sorted: &[u32], q: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((sorted.len() as f64) * q).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// `count` gzip NDJSON bodies of `rows` pino-shaped rows each.
fn bodies(count: usize, rows: usize) -> Result<Vec<Vec<u8>>> {
    use super::pino::{Rng, row};
    let start = davy::time::now_ms();
    let mut rng = Rng::seeded();
    let mut out = Vec::with_capacity(count);
    for b in 0..count {
        let mut ndjson = Vec::new();
        for i in 0..rows {
            let r = row(&mut rng, i64::try_from(b * rows + i)?, start)?;
            serde_json::to_writer(&mut ndjson, &r)?;
            ndjson.push(b'\n');
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&ndjson)?;
        out.push(gz.finish()?);
    }
    Ok(out)
}

/// What one feeder connection did.
#[derive(Default)]
struct Fed {
    batches: u64,
    throttled: u64,
    failed: u64,
}

async fn feed_loop(
    mut stream: TcpStream,
    posts: Arc<[Vec<u8>]>,
    first: usize,
    until: Instant,
) -> Fed {
    let mut fed = Fed::default();
    let mut buf = Vec::with_capacity(4096);
    let mut i = first;
    while Instant::now() < until {
        match exchange(&mut stream, &posts[i % posts.len()], &mut buf).await {
            Ok(202) => {
                fed.batches += 1;
                i += 1;
            }
            Ok(429 | 503) => {
                fed.throttled += 1;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok(_) | Err(_) => {
                fed.failed += 1;
                break;
            }
        }
    }
    fed
}

/// The `logs` client: `workers` keep-alive connections that post batches
/// of 1,000 log rows with project key `key` for `secs`. Prints `done ROWS
/// SECS THROTTLED FAILED`.
pub async fn logs(addr: SocketAddr, key: &str, secs: u64, workers: usize) -> Result<()> {
    const ROWS: usize = 1_000;
    let posts: Vec<Vec<u8>> = bodies(64, ROWS)?
        .into_iter()
        .map(|body| {
            let mut post = format!(
                "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {key}\r\nContent-Type: application/x-ndjson\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes();
            post.extend_from_slice(&body);
            post
        })
        .collect();
    let posts: Arc<[Vec<u8>]> = posts.into();
    let streams = connect(addr, workers).await?;
    ready().await?;
    let started = Instant::now();
    let until = started + Duration::from_secs(secs);
    let mut tasks = tokio::task::JoinSet::new();
    for (n, s) in streams.into_iter().enumerate() {
        tasks.spawn(feed_loop(s, Arc::clone(&posts), n * 16, until));
    }
    let mut all = Fed::default();
    while let Some(f) = tasks.join_next().await {
        let f = f?;
        all.batches += f.batches;
        all.throttled += f.throttled;
        all.failed += f.failed;
    }
    let took = started.elapsed().as_secs_f64();
    let rows = all.batches * u64::try_from(ROWS)?;
    writeln!(
        std::io::stdout(),
        "done {rows} {took:.3} {} {}",
        all.throttled,
        all.failed
    )?;
    Ok(())
}
