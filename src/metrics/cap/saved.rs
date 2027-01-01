//! `book.bin`: the series book, saved next to `streams.bin` after the
//! last commit of a clean stop and read at the next start when it is of
//! that day or the one before, so the start keeps the book the stop had
//! rather than one rebuilt from the stored series: its folds, warnings,
//! sketches and evictions. The file holds the book's hash key, its day,
//! and each project's metrics, series and sketches, and ends in a blake3
//! of all before it. A file that breaks any bound a live book keeps is
//! refused whole, so the start rebuilds the book. The counts of
//! `metric_days` not stored yet are not saved: the file is written before
//! the last flush, which would count them twice; a last flush that fails
//! loses them, as it loses the usage counts, and says so. See "The cap"
//! under "Metrics" in docs/design.md.

use super::{
    BOOK_BYTES, Book,
    inner::{
        Ident, Inner, Metric, NAME_BYTES, Project, SERIES_BYTES, SKETCH_BUDGET, SKETCH_BYTES,
        SKETCH_KEYS, Side,
    },
};
use crate::{
    logs::store::cold::format::{Reader, put_varint},
    metrics::{Kind, limits, series::HashKey},
};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use jiff::civil::Date;
use std::{
    hash::Hash,
    path::{Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"DAVYBOOK";
/// The format; a file of another version is ignored.
const VERSION: u8 = 1;
const HASH: usize = 32;
/// The most bytes of `book.bin` a start reads: a book within
/// [`BOOK_BYTES`] saves in fewer, as each entry saves in no more than it
/// is charged.
pub const MAX_FILE: u64 = 64 << 20;

/// `book.bin` in the metric directory `root`.
pub fn file(root: &Path) -> PathBuf {
    root.join("book.bin")
}

impl Book {
    /// The book as `book.bin` holds it; none for a book that never saw a
    /// day.
    pub fn save(&self) -> Option<Vec<u8>> {
        let inner = self.lock();
        let day = inner.day?;
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&self.key.raw());
        out.extend_from_slice(&day_number(day).to_le_bytes());
        let mut projects: Vec<_> = (inner.projects.iter())
            .filter(|(_, p)| !p.names.is_empty() || !p.series.is_empty())
            .collect();
        projects.sort_unstable_by_key(|(id, _)| **id);
        put_varint(&mut out, projects.len() as u64);
        for (id, p) in projects {
            out.extend_from_slice(&id.to_le_bytes());
            out.push(u8::from(p.warned));
            put_varint(&mut out, p.counted.0);
            put_varint(&mut out, p.counted.1);
            put_side(&mut out, &p.names, |out, m| put_bytes(out, m));
            put_side(&mut out, &p.series, |out, (id, check)| {
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&check.to_le_bytes());
            });
            put_varint(&mut out, p.sketches.len() as u64);
            for (metric, keys) in &p.sketches {
                put_bytes(&mut out, metric);
                put_varint(&mut out, keys.len() as u64);
                for (key, bits) in keys {
                    put_bytes(&mut out, key.as_bytes());
                    out.extend_from_slice(&bits.to_le_bytes());
                }
            }
        }
        let hash = blake3::hash(&out);
        out.extend_from_slice(hash.as_bytes());
        Some(out)
    }

    /// The book `bytes` saved, moved to `today`, when it reads whole, is
    /// of today or yesterday, and keeps every bound a live book keeps:
    /// within [`BOOK_BYTES`], counted as it is read, each project once and
    /// with something in it, sketches within their bounds and none once
    /// warned, yesterday's apart from today's, and no more of today's
    /// counted as yesterday's than today holds.
    pub fn load(bytes: &[u8], today: Date) -> Result<Self> {
        ensure!(
            bytes.len() as u64 <= MAX_FILE,
            "{} bytes, past the {MAX_FILE} a book saves in",
            bytes.len()
        );
        let Some((body, hash)) = bytes.split_at_checked(bytes.len().saturating_sub(HASH)) else {
            bail!("shorter than its checksum");
        };
        ensure!(
            hash.len() == HASH && blake3::hash(body).as_bytes() == hash,
            "the checksum does not match"
        );
        let mut r = Reader::new(body);
        ensure!(r.take(MAGIC.len())? == MAGIC, "not a series book");
        let version = r.u8()?;
        ensure!(
            version == VERSION,
            "version {version}, this build reads {VERSION}"
        );
        let key: [u8; 32] = r.take(32)?.try_into()?;
        let day = day_of_number(r.i64()?)?;
        ensure!(
            day == today || today.yesterday().is_ok_and(|y| y == day),
            "of {day}, a start on {today} reads only that day's or the one before"
        );
        let mut inner = Inner::new(BOOK_BYTES);
        inner.day = Some(day);
        let mut left = inner.limit;
        for _ in 0..r.varint()? {
            let id = r.i64()?;
            let project =
                read_project(&mut r, &mut left).with_context(|| format!("project {id}"))?;
            ensure!(
                inner.projects.insert(id, project).is_none(),
                "project {id} twice"
            );
        }
        ensure!(r.left() == 0, "{} bytes past the book", r.left());
        inner.tally();
        ensure!(
            inner.bytes <= inner.limit,
            "{} bytes, past the book's {}",
            inner.bytes,
            inner.limit
        );
        inner.roll(today);
        Ok(Self::of(HashKey::new(key), inner))
    }
}

/// Takes `cost` from the bytes `left` to the book being read.
fn charge(left: &mut usize, cost: usize) -> Result<()> {
    *left = (left.checked_sub(cost)).context("past the book's bytes")?;
    Ok(())
}

fn read_project(r: &mut Reader<'_>, left: &mut usize) -> Result<Project> {
    let warned = match r.u8()? {
        0 => false,
        1 => true,
        n => bail!("warned is {n}"),
    };
    let mut p = Project {
        warned,
        counted: (r.varint()?, r.varint()?),
        names: read_side(r, |r| read_metric(r, left, NAME_BYTES))?,
        series: read_side(r, |r| {
            charge(left, SERIES_BYTES)?;
            let id = u128::from_le_bytes(r.take(16)?.try_into()?);
            let check = u64::from_le_bytes(r.take(8)?.try_into()?);
            Ok::<Ident, anyhow::Error>((id, check))
        })?,
        ..Project::default()
    };
    ensure!(!p.names.is_empty() || !p.series.is_empty(), "nothing in it");
    let today = (p.series.today.len() as u64, p.names.today.len() as u64);
    ensure!(
        p.counted.0 <= today.0 && p.counted.1 <= today.1,
        "counted {:?}, past today's {today:?}",
        p.counted
    );
    for _ in 0..r.varint()? {
        ensure!(!p.warned, "sketches after its warning");
        let metric = read_metric(r, left, SKETCH_BYTES)?;
        let mut keys: Vec<(Box<str>, u128)> = Vec::new();
        for _ in 0..r.varint()? {
            ensure!(keys.len() < SKETCH_KEYS, "a sketch past {SKETCH_KEYS} keys");
            let key = std::str::from_utf8(read_bytes(r)?)?;
            charge(left, SKETCH_BYTES + key.len())?;
            let bits = u128::from_le_bytes(r.take(16)?.try_into()?);
            ensure!(keys.iter().all(|(k, _)| **k != *key), "a sketch key twice");
            keys.push((key.into(), bits));
        }
        ensure!(p.sketches.insert(metric, keys).is_none(), "a sketch twice");
    }
    p.sketch_bytes = p.sketch_cost();
    ensure!(
        p.sketch_bytes <= SKETCH_BUDGET,
        "sketches of {} bytes, past {SKETCH_BUDGET}",
        p.sketch_bytes
    );
    Ok(p)
}

/// Reads a metric, charged `cost` and its bytes before it is copied, and
/// refuses one ingest would: a name or unit out of their rules, so no
/// made-up name reaches a warning.
fn read_metric(r: &mut Reader<'_>, left: &mut usize, cost: usize) -> Result<Metric> {
    let bytes = read_bytes(r)?;
    charge(left, cost + bytes.len())?;
    let mut m = Reader::new(bytes);
    ensure!(Kind::from_code(m.u8()?).is_some(), "a metric of no kind");
    let name = std::str::from_utf8(read_bytes(&mut m)?)?;
    limits::name(name).map_err(|e| anyhow!("a metric: {e}"))?;
    let unit = std::str::from_utf8(read_bytes(&mut m)?)?;
    limits::unit(unit).map_err(|e| anyhow!("a metric: {e}"))?;
    ensure!(m.left() == 0, "a metric with bytes past its unit");
    Ok(Metric::from(bytes))
}

fn put_side<T>(out: &mut Vec<u8>, side: &Side<T>, put: impl Fn(&mut Vec<u8>, &T)) {
    put_varint(out, side.from_yesterday.into());
    for set in [&side.yesterday, &side.today] {
        put_varint(out, set.len() as u64);
        for item in set {
            put(out, item);
        }
    }
}

fn read_side<T: Hash + Eq>(
    r: &mut Reader<'_>,
    mut read: impl FnMut(&mut Reader<'_>) -> Result<T>,
) -> Result<Side<T>> {
    let mut side = Side {
        from_yesterday: u32::try_from(r.varint()?)?,
        ..Side::default()
    };
    for _ in 0..r.varint()? {
        ensure!(
            side.yesterday.insert(read(r)?),
            "an entry of yesterday twice"
        );
    }
    for _ in 0..r.varint()? {
        let item = read(r)?;
        ensure!(
            !side.yesterday.contains(&item),
            "an entry of yesterday and today"
        );
        ensure!(side.today.insert(item), "an entry of today twice");
    }
    ensure!(
        side.from_yesterday as usize <= side.today.len(),
        "{} of today's counted as yesterday's, of {}",
        side.from_yesterday,
        side.today.len()
    );
    Ok(side)
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn read_bytes<'a>(r: &mut Reader<'a>) -> Result<&'a [u8]> {
    let len = usize::try_from(r.varint()?)?;
    r.take(len)
}

/// `day` as the number `yyyymmdd`.
fn day_number(day: Date) -> i64 {
    i64::from(day.year()) * 10_000 + i64::from(day.month()) * 100 + i64::from(day.day())
}

fn day_of_number(n: i64) -> Result<Date> {
    Ok(Date::new(
        i16::try_from(n / 10_000)?,
        i8::try_from(n / 100 % 100)?,
        i8::try_from(n % 100)?,
    )?)
}

#[cfg(test)]
#[path = "saved_tests.rs"]
mod tests;
