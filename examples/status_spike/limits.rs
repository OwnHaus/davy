//! What the spike measures without readers: rebuild times at 20 and 100
//! components and at every limit, the web UI's poll of the status list
//! at the limits, and the rollup of a monitor day of 2,880 checks.

use super::{Millis, load, seed, server::Server};
use anyhow::{Context, Result, anyhow};
use davy::{
    accounts::{Email, Secret, hash_password, store as accounts},
    status::{
        Day,
        cache::Rendered,
        json,
        rollup::{self, BUDGET, CLOSE_MS, Folds},
        view,
    },
    store,
};
use rusqlite::{Connection, params};
use std::{
    io::Write,
    time::{Duration, Instant},
};

/// Times of `runs` of `f`, sorted.
async fn times<F, Fut>(runs: usize, mut f: F) -> Result<Vec<Duration>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Duration>>,
{
    let mut out = Vec::with_capacity(runs);
    for _ in 0..runs {
        out.push(f().await?);
    }
    out.sort_unstable();
    Ok(out)
}

/// `median / max` of sorted `t`.
pub fn spread(t: &[Duration]) -> String {
    let median = t.get(t.len() / 2).copied().unwrap_or_default();
    let max = t.last().copied().unwrap_or_default();
    format!("median {} / max {}", Millis(median), Millis(max))
}

/// Times a rebuild of the pages `slugs`: their `version` bumped, then one
/// awaited refresh, which also reads every page's fingerprint.
async fn rebuild(server: &Server, db: &Connection, slugs: &[&str]) -> Result<Duration> {
    for s in slugs {
        db.execute(
            "UPDATE status_pages SET version=version+1 WHERE slug=?1",
            [s],
        )?;
    }
    let start = Instant::now();
    server.cache.refresh().await?;
    Ok(start.elapsed())
}

/// Where a rebuild of page `slug` goes: its view built from the store
/// with the folds warm, as the cache keeps them, then its three bodies
/// rendered with their gzip copies.
fn split(data: &std::path::Path, slug: &str, out: &mut impl Write) -> Result<()> {
    let c = store::open(data)?;
    let id: i64 = c.query_row("SELECT id FROM status_pages WHERE slug=?1", [slug], |r| {
        r.get(0)
    })?;
    let now = davy::time::now_ms();
    let mut folds = Folds::default();
    folds.feed(&c, now)?;
    view::view_with(&c, id, now, &mut folds)?.context("the page is gone")?;
    let (mut views, mut renders) = (Vec::new(), Vec::new());
    let public = url::Url::parse("http://localhost/")?;
    let base = json::base(None, slug, Some(&public)).map_err(|e| anyhow!(e))?;
    for _ in 0..20 {
        let start = Instant::now();
        folds.feed(&c, now)?;
        let v = view::view_with(&c, id, now, &mut folds)?.context("the page is gone")?;
        views.push(start.elapsed());
        let start = Instant::now();
        Rendered::build(&v, &base)?;
        renders.push(start.elapsed());
    }
    views.sort_unstable();
    renders.sort_unstable();
    writeln!(
        out,
        "    of which the view {}, the bodies and their gzip {}",
        spread(&views),
        spread(&renders)
    )?;
    Ok(())
}

/// The rebuild times and body sizes of the at-limit pages.
async fn rebuilds(
    server: &Server,
    data: &std::path::Path,
    pages: &[String],
    out: &mut impl Write,
) -> Result<()> {
    let db = store::open(data)?;
    let idle = times(20, || async {
        let start = Instant::now();
        server.cache.refresh().await?;
        Ok(start.elapsed())
    })
    .await?;
    writeln!(
        out,
        "  refresh with nothing changed (fingerprint of 20 pages): {}",
        spread(&idle)
    )?;
    for slug in ["c20", "c100", "bounds"] {
        let one = [slug];
        let t = times(20, || rebuild(server, &db, &one)).await?;
        let built = server
            .cache
            .on_slug(slug)
            .flatten()
            .with_context(|| format!("page {slug} not built"))?;
        let r = &built.rendered;
        writeln!(
            out,
            "  rebuild {slug}: {}; html {} B (gzip {} B), json {} B (gzip {} B), feed {} B (gzip {} B)",
            spread(&t),
            r.html.plain.len(),
            r.html.gzip.len(),
            r.json.plain.len(),
            r.json.gzip.len(),
            r.feed.plain.len(),
            r.feed.gzip.len(),
        )?;
        split(data, slug, out)?;
    }
    let all: Vec<&str> = pages.iter().map(String::as_str).collect();
    let t = times(5, || rebuild(server, &db, &all)).await?;
    writeln!(out, "  rebuild of all 20 pages at once: {}", spread(&t))?;
    let t = times(5, || async {
        let start = Instant::now();
        server.cache.minute().await?;
        Ok(start.elapsed())
    })
    .await?;
    writeln!(out, "  minute pass over all 20 pages: {}", spread(&t))?;
    Ok(())
}

/// A session cookie of a person signed in to the web UI.
fn session(c: &Connection, now: i64) -> Result<String> {
    let invite = Secret::random()?;
    let email = Email::parse("ann@example.com").map_err(|e| anyhow!(e))?;
    accounts::add(c, &email, &invite.hash(), now)?.context("the person exists")?;
    let session = Secret::random()?;
    let welcome = accounts::Change::Welcome {
        invite: invite.hash(),
        password: hash_password("spike password 1234")?,
        session: session.hash(),
        at: now,
    };
    accounts::apply(c, &welcome)?.map_err(|e| anyhow!(e))?;
    Ok(format!(
        "{}={}",
        davy::ui::session::COOKIE,
        session.encode()
    ))
}

/// The web UI's poll of the status list, one request at a time on one
/// keep-alive connection, 200 times with gzip and 200 without.
async fn poll(server: &Server, data: &std::path::Path, out: &mut impl Write) -> Result<()> {
    let cookie = session(&store::open(data)?, davy::time::now_ms())?;
    for encoding in ["gzip", "identity"] {
        let request = format!(
            "GET /ui/api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept-Encoding: {encoding}\r\nCookie: {cookie}\r\n\r\n"
        )
        .into_bytes();
        polls(server, &request, encoding, out).await?;
    }
    Ok(())
}

/// 200 exchanges of `request` in a row on one connection, and the size
/// of the last body.
async fn polls(
    server: &Server,
    request: &[u8],
    encoding: &str,
    out: &mut impl Write,
) -> Result<()> {
    let mut stream = tokio::net::TcpStream::connect(server.addr).await?;
    let mut buf = Vec::new();
    let mut micros = Vec::new();
    let started = Instant::now();
    for _ in 0..200 {
        let start = Instant::now();
        let status = load::exchange(&mut stream, request, &mut buf).await?;
        anyhow::ensure!(status == 200, "the status list answered {status}");
        micros.push(u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX));
    }
    let took = started.elapsed();
    micros.sort_unstable();
    let head = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("no end of the head")?;
    let packed = std::str::from_utf8(&buf[..head])?
        .to_ascii_lowercase()
        .contains("content-encoding: gzip");
    writeln!(
        out,
        "  GET /ui/api/status at the limits, Accept-Encoding {encoding}, 200 in a row: p50 {} us, p99 {} us, max {} us, {:.0} a second, body {} B{}",
        load::percentile(&micros, 0.5),
        load::percentile(&micros, 0.99),
        micros.last().copied().unwrap_or(0),
        200.0 / took.as_secs_f64(),
        buf.len() - head - 4,
        if packed { " gzipped" } else { "" },
    )?;
    Ok(())
}

/// Monitor day `day` of each of `monitors` given 2,880 checks and two
/// outages of 5 minutes, its rollup rows gone.
fn day_of_checks(c: &Connection, monitors: &[i64], day: Day) -> Result<()> {
    let tx = c.unchecked_transaction()?;
    {
        let mut check =
            tx.prepare("INSERT INTO checks(monitor_id,at,ok,status,ms) VALUES(?1,?2,1,200,40)")?;
        let mut outage = tx.prepare(
            "INSERT INTO incidents(monitor_id,started_at,resolved_at,reason) VALUES(?1,?2,?3,'status 500')",
        )?;
        for &m in monitors {
            tx.execute(
                "DELETE FROM checks WHERE monitor_id=?1 AND at>=?2 AND at<?3",
                params![m, day.start(), day.end()],
            )?;
            for k in 0..2_880 {
                check.execute(params![m, day.start() + k * seed::EVERY_MS])?;
            }
            for hour in [3, 15] {
                let start = day.start() + hour * 3_600_000;
                outage.execute(params![m, start, start + 300_000])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Removes the rollup rows of `monitors` from `day` on.
fn unroll(c: &Connection, monitors: &[i64], day: Day) -> Result<()> {
    for &m in monitors {
        c.execute(
            "DELETE FROM status_daily WHERE monitor_id=?1 AND day>=?2",
            params![m, day.0],
        )?;
    }
    Ok(())
}

fn rolled(c: &Connection, monitors: &[i64], day: Day) -> Result<usize> {
    let mut n = 0;
    for &m in monitors {
        let found: i64 = c.query_row(
            "SELECT count(*) FROM status_daily WHERE monitor_id=?1 AND day=?2",
            params![m, day.0],
            |r| r.get(0),
        )?;
        n += usize::try_from(found)?;
    }
    Ok(n)
}

/// The rollup of the last closed day of `monitors` in `data`, each
/// behind the components it has there: the whole day rolled without a
/// budget, then the days one sweep of [`BUDGET`] rolls, then the fold
/// alone.
pub fn rollups(
    data: &std::path::Path,
    monitors: &[i64],
    what: &str,
    out: &mut impl Write,
) -> Result<()> {
    let c = store::open(data)?;
    let now = davy::time::now_ms();
    let day = Day(Day::of(now - CLOSE_MS).0 - 1);
    day_of_checks(&c, monitors, day)?;
    let mut full = Vec::new();
    for _ in 0..3 {
        unroll(&c, monitors, day)?;
        let start = Instant::now();
        rollup::roll(&c, now, Duration::MAX)?;
        full.push(start.elapsed());
        anyhow::ensure!(
            rolled(&c, monitors, day)? == monitors.len(),
            "a day was not rolled"
        );
    }
    full.sort_unstable();
    let per = full[1] / u32::try_from(monitors.len())?;
    unroll(&c, monitors, day)?;
    let start = Instant::now();
    rollup::roll(&c, now, BUDGET)?;
    let swept = start.elapsed();
    let made = rolled(&c, monitors, day)?;
    let mut folds = Vec::new();
    for &m in monitors {
        let start = Instant::now();
        rollup::read(&c, m, day, now)?;
        folds.push(start.elapsed());
    }
    folds.sort_unstable();
    writeln!(
        out,
        "  rollup ({what}): {} monitor days of 2,880 checks in {} (median of 3), {} each; one sweep of {} rolled {made} in {}; the fold alone {}",
        monitors.len(),
        Millis(full[1]),
        Millis(per),
        Millis(BUDGET),
        Millis(swept),
        spread(&folds),
    )?;
    Ok(())
}

/// Phase two: the pages at every limit.
pub async fn run(data: &std::path::Path, out: &mut impl Write) -> Result<()> {
    std::fs::create_dir_all(data)?;
    let seeding = Instant::now();
    let limits = seed::limits(&store::open(data)?, davy::time::now_ms())?;
    writeln!(
        out,
        "limits: 20 pages seeded in {}",
        Millis(seeding.elapsed())
    )?;
    let building = Instant::now();
    let server = super::server::start(data).await?;
    writeln!(
        out,
        "  first build of all 20 pages, server start included: {}; server at {:.1} MiB",
        Millis(building.elapsed()),
        super::mib(super::rss()?),
    )?;
    server.keep.abort();
    rebuilds(&server, data, &limits.pages, out).await?;
    poll(&server, data, out).await?;
    server.stop();
    rollups(
        data,
        &limits.monitors,
        "100 monitors behind 19 components each",
        out,
    )?;
    Ok(())
}
