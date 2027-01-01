//! Times what the rule evaluator costs on a filled store: the passes over
//! the `issue.frequency`, the `log.count` and the span rules, each with no
//! budget so nothing is cut, then each with the real budgets, and the
//! writer's job for what the passes found.
//!
//! cargo run --release --example rule_eval -- DATA PUBLIC_URL [ROUNDS]
//!
//! `bench/rule-eval.sh` fills DATA and adds the rules; the ones named
//! `live ...` are live, the others drafts. Each kind runs once ("first",
//! right after the store was written, so the OS still caches it), then
//! ROUNDS times, 5 by default, with the writer's job in a transaction that
//! is rolled back, so every round opens the same firings. Then ROUNDS more
//! keep what their job wrote, as a server does: the first opens the
//! firings ("opening job"), the others read them again ("steady").

use anyhow::{Context, Result};
use davy::{
    event::Timestamp,
    query,
    rules::{
        apply::{Found, Reading, apply},
        evaluate::{Budgets, Evaluator},
        writer::OnEvents,
    },
    store,
};
use rusqlite::{Connection, params};
use std::{
    io::Write,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The state each rule of the kind timed gets: live for the rules named
/// `live ...`, a draft for the others. Rules of the other kinds pause.
const STATES: &str = "UPDATE rules SET state = CASE
    WHEN kind<>?1 THEN 'paused' WHEN name LIKE 'live %' THEN 'live' ELSE 'draft' END";

/// What one kind's passes cost.
#[derive(Default)]
struct Timed {
    first: Duration,
    passes: Vec<Duration>,
    jobs: Vec<Duration>,
    opening: Duration,
    steady_passes: Vec<Duration>,
    steady_jobs: Vec<Duration>,
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let data = Path::new(args.first().context("DATA")?);
    let url = url::Url::parse(args.get(1).context("PUBLIC_URL")?)?;
    let rounds: usize = args.get(2).map_or(Ok(5), |n| n.parse())?;
    let on = OnEvents::new(&url);
    let w = store::open(data)?;
    let mut out = std::io::stdout().lock();
    for kind in [
        "issue.frequency",
        "log.count",
        "span.latency",
        "span.error_rate",
    ] {
        w.execute(STATES, params![kind])?;
        let mut ev = Evaluator::new(query::open(data)?, data);
        let timed = time(&mut ev, &w, &on, rounds)?;
        let found = ev.pass(now_ms()?, &Budgets::start())?;
        writeln!(
            out,
            "{kind:15} rules {:3}  first {:7.1} ms  pass p50 {:7.1} ms  max {:7.1} ms  job p50 {:6.1} ms\n\
             {:15} steady: pass p50 {:7.1} ms  max {:7.1} ms  opening job {:6.1} ms  job p50 {:6.1} ms  {}",
            found.rules.len(),
            ms(timed.first),
            ms(median(&timed.passes)),
            ms(max(&timed.passes)),
            ms(median(&timed.jobs)),
            "",
            ms(median(&timed.steady_passes)),
            ms(max(&timed.steady_passes)),
            ms(timed.opening),
            ms(median(&timed.steady_jobs)),
            what(&found, &w)?
        )?;
    }
    w.execute(STATES.replace("kind<>?1", "0").as_str(), [])?;
    Ok(())
}

/// A first pass, then `rounds` passes each followed by the writer's job
/// rolled back, then `rounds` more whose jobs are kept, all without a
/// budget.
fn time(ev: &mut Evaluator, w: &Connection, on: &OnEvents, rounds: usize) -> Result<Timed> {
    let unbounded = Budgets {
        sqlite: Arc::new(|| false),
        logs: Duration::MAX,
        spans: Duration::MAX,
    };
    let t = Instant::now();
    ev.pass(now_ms()?, &unbounded)?;
    let mut timed = Timed {
        first: t.elapsed(),
        ..Timed::default()
    };
    for kept in [false, true] {
        for round in 0..rounds {
            let t = Instant::now();
            let found = ev.pass(now_ms()?, &unbounded)?;
            let pass = t.elapsed();
            let tx = w.unchecked_transaction()?;
            let t = Instant::now();
            apply(&tx, &found, Some(on))?;
            let job = t.elapsed();
            if !kept {
                tx.rollback()?;
                timed.passes.push(pass);
                timed.jobs.push(job);
            } else if round == 0 {
                tx.commit()?;
                timed.opening = job;
            } else {
                tx.commit()?;
                timed.steady_passes.push(pass);
                timed.steady_jobs.push(job);
            }
        }
    }
    Ok(timed)
}

/// What a pass with the real budgets found: rules cut, rules capped,
/// issues over, and the sum of what the log and span rules read; and what
/// the kept jobs wrote.
fn what(found: &Found, w: &Connection) -> Result<String> {
    let (mut cut, mut capped, mut over, mut counted) = (0, 0, 0, 0_i64);
    for (_, reading) in &found.rules {
        match reading {
            Reading::Cut => cut += 1,
            Reading::Frequency(read) => {
                capped += usize::from(read.capped);
                over += read.over.len();
            }
            Reading::Rule(n) => counted += n,
        }
    }
    let (open, sent, suppressed, queued): (i64, i64, i64, i64) = w.query_row(
        "SELECT (SELECT count(*) FROM rule_firings WHERE closed_at IS NULL),
                (SELECT count(*) FROM rule_firings WHERE outcome='sent'),
                (SELECT count(*) FROM rule_firings WHERE outcome='suppressed'),
                (SELECT count(*) FROM notifications WHERE firing_id IS NOT NULL)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(format!(
        "with budgets: cut {cut}, capped {capped}, issues over {over}, sum of numbers read {counted}; \
         firings open {open}, sent {sent}, suppressed {suppressed}, notices {queued}"
    ))
}

fn now_ms() -> Result<Timestamp> {
    Ok(i64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn median(d: &[Duration]) -> Duration {
    let mut d = d.to_vec();
    d.sort();
    d.get(d.len() / 2).copied().unwrap_or_default()
}

fn max(d: &[Duration]) -> Duration {
    d.iter().max().copied().unwrap_or_default()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
