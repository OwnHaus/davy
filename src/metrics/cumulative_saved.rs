//! `streams.bin`: the state of the cumulative streams, saved after the
//! last commit of a clean stop and read at the next start when it is
//! under [`FRESH`] old. See "Restarts" under "Metrics" in docs/design.md.
//! The file holds the stream key and the bounds key with the entries
//! hashed under them, the horizons and the refused-at stamps, and ends in
//! a blake3 of all before it.

use super::{Entry, Last, RESETS, Streams};
use crate::logs::store::cold::format::{Reader, put_varint};
use anyhow::{Result, bail, ensure};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"DAVYSTRM";
/// The format; a file of another version is ignored.
const VERSION: u8 = 1;
/// How old a saved state may be and still be read, nanoseconds.
pub const FRESH: i64 = 15 * 60 * 1_000_000_000;
const HASH: usize = 32;

/// The keys a saved state's hashes were made with: the stream key, and
/// the bounds key a histogram's last value names its bounds by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keys {
    pub streams: [u8; 32],
    pub bounds: [u8; 32],
}

/// `streams.bin` in the metric directory `root`.
pub fn file(root: &Path) -> PathBuf {
    root.join("streams.bin")
}

impl Streams {
    /// The state as `streams.bin` holds it, saved at `now`.
    pub fn save(&self, keys: &Keys, now: i64) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&now.to_le_bytes());
        out.extend_from_slice(&keys.streams);
        out.extend_from_slice(&keys.bounds);
        let mut projects: Vec<_> = self.projects.iter().collect();
        projects.sort_unstable_by_key(|(id, _)| **id);
        put_varint(&mut out, projects.len() as u64);
        for (id, p) in projects {
            for v in [*id, p.horizon, p.refused_at] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            let mut entries: Vec<_> = p.entries.iter().collect();
            entries.sort_unstable_by_key(|(stream, _)| **stream);
            put_varint(&mut out, entries.len() as u64);
            for (stream, entry) in entries {
                out.extend_from_slice(&stream.to_le_bytes());
                put_entry(&mut out, entry);
            }
        }
        let hash = blake3::hash(&out);
        out.extend_from_slice(hash.as_bytes());
        out
    }

    /// The state `bytes` saved, at most `budget` of it, when it reads
    /// whole and was saved at most [`FRESH`] before `now`.
    pub fn load(bytes: &[u8], budget: usize, now: i64) -> Result<(Self, Keys)> {
        let (mut r, saved_at) = head(bytes)?;
        let age = now.saturating_sub(saved_at);
        ensure!(
            (0..FRESH).contains(&age),
            "saved {}s before the start, at most {}s are read",
            age / 1_000_000_000,
            FRESH / 1_000_000_000
        );
        let keys = Keys {
            streams: r.take(32)?.try_into()?,
            bounds: r.take(32)?.try_into()?,
        };
        let mut streams = Self::new(budget);
        for _ in 0..r.varint()? {
            let (id, horizon, refused_at) = (r.i64()?, r.i64()?, r.i64()?);
            let p = streams.project(id, now);
            p.horizon = horizon;
            p.refused_at = refused_at;
            for _ in 0..r.varint()? {
                let stream = u128::from_le_bytes(r.take(16)?.try_into()?);
                let entry = read_entry(&mut r)?;
                streams.put(id, stream, entry);
            }
            streams.bound(id, now);
        }
        ensure!(r.left() == 0, "{} bytes past the state", r.left());
        Ok((streams, keys))
    }
}

/// A reader past the head of `bytes`, whose checksum, magic and version
/// match, and when they were saved.
fn head(bytes: &[u8]) -> Result<(Reader<'_>, i64)> {
    let Some((body, hash)) = bytes.split_at_checked(bytes.len().saturating_sub(HASH)) else {
        bail!("shorter than its checksum");
    };
    ensure!(
        hash.len() == HASH && blake3::hash(body).as_bytes() == hash,
        "the checksum does not match"
    );
    let mut r = Reader::new(body);
    ensure!(r.take(MAGIC.len())? == MAGIC, "not a stream state");
    let version = r.u8()?;
    ensure!(
        version == VERSION,
        "version {version}, this build reads {VERSION}"
    );
    let saved_at = r.i64()?;
    Ok((r, saved_at))
}

/// When `bytes`, a `streams.bin`, were saved, unix nanoseconds, if they
/// read whole, however old they are: `davy doctor` checks the file so.
pub fn saved_at(bytes: &[u8]) -> Result<i64> {
    let (_, saved_at) = head(bytes)?;
    Streams::load(bytes, super::BUDGET, saved_at)?;
    Ok(saved_at)
}

fn put_entry(out: &mut Vec<u8>, entry: &Entry) {
    for v in [entry.start, entry.at, entry.seen_at] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    put_option(out, entry.interval.map(i64::to_le_bytes));
    for v in entry.resets {
        out.extend_from_slice(&v.to_le_bytes());
    }
    match &entry.last {
        Last::Sum(v) => {
            out.push(0);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Last::Hist {
            bounds,
            count,
            counts,
            sum,
        } => {
            out.push(1);
            out.extend_from_slice(&bounds.to_le_bytes());
            put_varint(out, *count);
            put_varint(out, counts.len() as u64);
            for c in counts {
                put_varint(out, *c);
            }
            put_option(out, sum.map(f64::to_le_bytes));
        }
    }
}

fn put_option(out: &mut Vec<u8>, v: Option<[u8; 8]>) {
    match v {
        Some(bytes) => {
            out.push(1);
            out.extend_from_slice(&bytes);
        }
        None => out.push(0),
    }
}

fn read_entry(r: &mut Reader<'_>) -> Result<Entry> {
    let (start, at, seen_at) = (r.i64()?, r.i64()?, r.i64()?);
    let interval = read_option(r)?.map(i64::from_le_bytes);
    let mut resets = [0; RESETS];
    for v in &mut resets {
        *v = r.i64()?;
    }
    let last = match r.u8()? {
        0 => Last::Sum(f64::from_le_bytes(r.take(8)?.try_into()?)),
        1 => {
            let bounds = u128::from_le_bytes(r.take(16)?.try_into()?);
            let count = r.varint()?;
            let n = usize::try_from(r.varint()?)?;
            // Every count takes a byte at least, so a length past what is
            // left is refused before anything is held for it.
            ensure!(n <= r.left(), "{n} bucket counts in {} bytes", r.left());
            let counts = (0..n).map(|_| r.varint()).collect::<Result<Box<[u64]>>>()?;
            let sum = read_option(r)?.map(f64::from_le_bytes);
            Last::Hist {
                bounds,
                count,
                counts,
                sum,
            }
        }
        tag => bail!("a last value of kind {tag}"),
    };
    Ok(Entry {
        start,
        at,
        last,
        seen_at,
        interval,
        resets,
    })
}

fn read_option(r: &mut Reader<'_>) -> Result<Option<[u8; 8]>> {
    match r.u8()? {
        0 => Ok(None),
        1 => Ok(Some(r.take(8)?.try_into()?)),
        tag => bail!("an option tagged {tag}"),
    }
}

#[cfg(test)]
#[path = "cumulative_saved_tests.rs"]
mod tests;
