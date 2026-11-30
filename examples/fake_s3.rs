//! The object store of the end-to-end run, see e2e/run.sh: the in-process
//! fake of the tests on a loopback port, with its fixed key.
//!
//! cargo run --release --features fake-store --example fake_s3 -- PORT [LATENCY_FILE]
//!
//! Prints `ready ENDPOINT` once it listens, then `+ BUCKET/KEY` when an
//! object appears, `- BUCKET/KEY` when one goes and `ranges N` when the
//! ranged GETs it answered reach N, until it is killed.
//! LATENCY_FILE, read again as it changes, holds the milliseconds each
//! answer waits, for bench/cold-remote.sh; 0 when it is absent.

use anyhow::{Context, Result};
use davy::cold_store::fake::Fake;
use std::{collections::BTreeSet, io::Write, net::SocketAddr, thread, time::Duration};

/// How often the objects are compared with what was printed.
const LOOK: Duration = Duration::from_millis(50);

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let port: u16 = args
        .next()
        .context("usage: fake_s3 PORT [LATENCY_FILE]")?
        .parse()
        .context("PORT is a number")?;
    let latency_file = args.next();
    let fake = Fake::start_on(SocketAddr::from(([127, 0, 0, 1], port)))?;
    let mut out = std::io::stdout().lock();
    writeln!(out, "ready {}", fake.endpoint())?;
    let mut seen = BTreeSet::new();
    let mut ranges = 0;
    loop {
        if let Some(path) = &latency_file {
            let ms = std::fs::read_to_string(path).unwrap_or_default();
            fake.faults().latency = Duration::from_millis(ms.trim().parse().unwrap_or(0));
        }
        let now: BTreeSet<String> = fake.objects().into_iter().map(|(key, _)| key).collect();
        for key in now.difference(&seen) {
            writeln!(out, "+ {key}")?;
        }
        for key in seen.difference(&now) {
            writeln!(out, "- {key}")?;
        }
        if fake.counts().ranges != ranges {
            ranges = fake.counts().ranges;
            writeln!(out, "ranges {ranges}")?;
        }
        out.flush()?;
        seen = now;
        thread::sleep(LOOK);
    }
}
