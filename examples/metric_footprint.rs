//! Writes a day of metrics through the metric writer's state and prints
//! what it costs on disk, in `key=value` lines, for "Measured" in
//! `docs/design.md`. Run it in release mode:
//!
//! cargo run --release --example metric_footprint -- DIR [SERIES]
//!
//! For each kind it writes SERIES series (1,000 by default), each with
//! points in every minute of one UTC day, into its own directory under
//! DIR, then reads the rows back, merges each segment into one and prints
//! the bytes per minute row before and after the merge. The bytes are
//! everything on disk, so they include the series documents, the hour
//! rows (one for every 60 minute rows) and the marks. The clock is the
//! points' own: nothing waits, and every minute commits, as a writer that
//! always has points does.

use anyhow::{Context, Result, bail};
use davy::metrics::{
    AttrValue, Bounds, Exemplar, HashKey, Kind, Point, SeriesKey, Value,
    cumulative::Batch,
    minutes::{Limits, Refusals, State},
    otlp_attributes,
    store::{self, Doc, Segment},
};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};
use tantivy::{Index, IndexWriter, ReloadPolicy, TantivyDocument};

const NS: i64 = 1_000_000_000;
/// 2027-01-15 00:00:00 UTC, unix seconds.
const DAY: i64 = 1_799_971_200;
const MINUTES: i64 = 1_440;
const KEY: [u8; 32] = [7; 32];

/// The kinds measured: a name, the series of the run and how a point of
/// series `i` in a minute looks.
#[derive(Clone, Copy)]
enum Shape {
    Counter,
    CounterExemplar,
    Gauge,
    Explicit,
    Measure,
    Busy,
}

impl Shape {
    const ALL: [Self; 6] = [
        Self::Counter,
        Self::CounterExemplar,
        Self::Gauge,
        Self::Explicit,
        Self::Measure,
        Self::Busy,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::CounterExemplar => "counter_exemplar",
            Self::Gauge => "gauge",
            Self::Explicit => "histogram_explicit",
            Self::Measure => "histogram_log",
            Self::Busy => "histogram_log_busy",
        }
    }

    /// A busy distribution is a few series of a wide spread, as the
    /// design's "Disk" counts 50 of them.
    fn series(self, series: usize) -> usize {
        match self {
            Self::Busy => series / 20,
            _ => series,
        }
    }

    fn kind(self) -> Kind {
        match self {
            Self::Counter | Self::CounterExemplar => Kind::Counter,
            Self::Gauge => Kind::Gauge,
            Self::Explicit | Self::Measure | Self::Busy => Kind::Histogram,
        }
    }
}

/// xorshift64, so every run writes the same values.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// A value spread over `decades` powers of ten from 1.
    #[expect(
        clippy::cast_precision_loss,
        reason = "a random value, any f64 will do"
    )]
    fn spread(&mut self, decades: f64) -> f64 {
        let unit = (self.next() >> 11) as f64 / (1u64 << 53) as f64;
        10f64.powf(unit * decades)
    }
}

fn out(line: &str) -> Result<()> {
    writeln!(std::io::stdout(), "{line}")?;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (dir, series) = match args.as_slice() {
        [dir] => (PathBuf::from(dir), 1_000),
        [dir, n] => (PathBuf::from(dir), n.parse()?),
        _ => bail!("usage: metric_footprint DIR [SERIES]"),
    };
    let key = HashKey::new(KEY);
    let bounds = Bounds::new(
        &[
            1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0, 1e3, 2e3, 5e3, 1e4, 2e4, 5e4,
            1e5, 2e5, 5e5, 1e6, 2e6,
        ],
        &key,
    )?;
    for shape in Shape::ALL {
        let root = dir.join(shape.name());
        if root.exists() {
            bail!("{} exists, give an empty DIR", root.display());
        }
        measure(shape, shape.series(series), &root, &bounds)?;
    }
    Ok(())
}

/// What writing a day took.
struct Run {
    points: u64,
    peak: usize,
    /// In `State::add`: the accumulators, the maps and early writes.
    add_secs: f64,
    /// In `State::tick`: writing closed minutes, building hours, commits.
    tick_secs: f64,
}

/// Writes the day of `keys` into `root`, a tick after each minute's
/// points, then the ticks that close its last minutes and build its last
/// hour, and a clean stop.
fn write_day(shape: Shape, keys: &[SeriesKey], root: &Path, bounds: &Bounds) -> Result<Run> {
    let mut r = Random(0x9e37_79b9_7f4a_7c15);
    let mut state = State::start(root, HashKey::new(KEY), Limits::default(), DAY * NS)?;
    let refusals = Refusals::default();
    let mut run = Run {
        points: 0,
        peak: 0,
        add_secs: 0.0,
        tick_secs: 0.0,
    };
    for m in 0..MINUTES {
        let minute = DAY + m * 60;
        let batch = Batch {
            points: minute_points(shape, keys, bounds, minute, &mut r)?,
            noisy: Vec::new(),
        };
        run.points += batch.points.len() as u64;
        let now = (minute + 59) * NS;
        let started = Instant::now();
        state.add(&batch, now)?;
        run.add_secs += started.elapsed().as_secs_f64();
        run.peak = run.peak.max(state.bytes());
        let started = Instant::now();
        state.tick(&refusals, now)?;
        run.tick_secs += started.elapsed().as_secs_f64();
    }
    let end = DAY + MINUTES * 60;
    for now in [end + 120, end + 400] {
        state.tick(&refusals, now * NS)?;
    }
    state.stop(&refusals, (end + 400) * NS)?;
    Ok(run)
}

/// Writes the day for one shape and prints its lines.
#[expect(clippy::cast_precision_loss, reason = "counts of a day fit an f64")]
fn measure(shape: Shape, series: usize, root: &Path, bounds: &Bounds) -> Result<()> {
    let keys = keys(shape, series)?;
    let run = write_day(shape, &keys, root, bounds)?;
    let (minute_rows, hour_rows) = count_rows(root)?;
    let before = disk_bytes(root)?;
    let segments = merge(root)?;
    let after = disk_bytes(root)?;
    let name = shape.name();
    out(&format!("{name}.series={series}"))?;
    out(&format!("{name}.points={}", run.points))?;
    out(&format!("{name}.minute_rows={minute_rows}"))?;
    out(&format!("{name}.hour_rows={hour_rows}"))?;
    out(&format!("{name}.segments={segments}"))?;
    out(&format!("{name}.peak_accumulator_bytes={}", run.peak))?;
    out(&format!("{name}.add_secs={:.2}", run.add_secs))?;
    out(&format!("{name}.tick_secs={:.2}", run.tick_secs))?;
    let us = |secs: f64| secs * 1e6 / run.points as f64;
    out(&format!("{name}.add_us_per_point={:.2}", us(run.add_secs)))?;
    out(&format!(
        "{name}.tick_ms_per_minute={:.1}",
        run.tick_secs * 1e3 / MINUTES as f64
    ))?;
    out(&format!("{name}.bytes={before}"))?;
    out(&format!("{name}.bytes_merged={after}"))?;
    let per = |b: u64| b as f64 / minute_rows as f64;
    out(&format!("{name}.bytes_per_minute_row={:.1}", per(before)))?;
    out(&format!(
        "{name}.bytes_per_minute_row_merged={:.1}",
        per(after)
    ))?;
    fields(name, root, minute_rows)
}

/// The series keys of a run, one attribute apart.
fn keys(shape: Shape, series: usize) -> Result<Vec<SeriesKey>> {
    let unit = match shape {
        Shape::Counter | Shape::CounterExemplar | Shape::Gauge => "",
        _ => "ms",
    };
    (0..series)
        .map(|i| {
            let resource = vec![("service.name".to_owned(), AttrValue::Str("shop".to_owned()))];
            let attrs = otlp_attributes(
                resource,
                vec![("route".to_owned(), AttrValue::Str(format!("/r/{i}")))],
            )?;
            Ok(SeriesKey::new(shape.name(), shape.kind(), unit, attrs)?)
        })
        .collect()
}

/// The points of every series in one minute.
#[expect(clippy::cast_precision_loss, reason = "random values, any f64 will do")]
fn minute_points(
    shape: Shape,
    keys: &[SeriesKey],
    bounds: &Bounds,
    minute: i64,
    r: &mut Random,
) -> Result<Vec<Point>> {
    let mut points = Vec::with_capacity(keys.len());
    for (i, series) in keys.iter().enumerate() {
        let at = (minute + 30) * NS;
        let point = |value, exemplar| Point {
            project_id: 1,
            series: series.clone(),
            at,
            value,
            exemplar,
            stream: Some(i as u64),
            span: None,
        };
        match shape {
            Shape::Counter => points.push(point(Value::Count(r.below(1_000) as f64), None)),
            Shape::CounterExemplar => {
                let trace = (u128::from(r.next()) << 64 | u128::from(r.next())).to_le_bytes();
                let span = r.next().to_le_bytes();
                let exemplar = Exemplar::new(trace, Some(span), 1.0);
                points.push(point(Value::Count(r.below(1_000) as f64), exemplar));
            }
            Shape::Gauge => points.push(point(Value::Gauge(r.spread(3.0)), None)),
            Shape::Explicit => points.push(point(explicit(bounds, r)?, None)),
            Shape::Measure => {
                for _ in 0..10 {
                    points.push(point(Value::Measure(r.spread(3.0)), None));
                }
            }
            Shape::Busy => {
                for _ in 0..600 {
                    points.push(point(Value::Measure(r.spread(5.0)), None));
                }
            }
        }
    }
    Ok(points)
}

/// An explicit histogram of 20 bounds with a minute's requests in about
/// half of its 21 buckets.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the slot of a value from 1 to 10^4 is 0 to 12"
)]
fn explicit(bounds: &Bounds, r: &mut Random) -> Result<Value> {
    let mut counts = vec![0u64; 21];
    let (mut sum, mut min, mut max) = (0.0, f64::MAX, 0.0f64);
    for _ in 0..40 {
        let v = r.spread(4.0);
        let slot = (v.log10() * 3.0) as usize;
        counts[slot.min(20)] += 1;
        sum += v;
        min = min.min(v);
        max = max.max(v);
    }
    Ok(Value::buckets(
        bounds.clone(),
        counts,
        40,
        Some(sum),
        Some(min),
        Some(max),
    )?)
}

/// The minute and hour rows of every segment, read back.
fn count_rows(root: &Path) -> Result<(usize, usize)> {
    let (mut minutes, mut hours) = (0, 0);
    let key = HashKey::new(KEY);
    for (day, number, _) in segment_dirs(root)? {
        let segment = Segment::open(root, day, number, &key)?;
        minutes += store::rows(&segment, Doc::Minute, 0, i64::MAX)?.len();
        hours += store::rows(&segment, Doc::Hour, 0, i64::MAX)?.len();
        segment.close()?;
    }
    Ok((minutes, hours))
}

/// Each segment directory under `root`: its day, number and path.
fn segment_dirs(root: &Path) -> Result<Vec<(jiff::civil::Date, u32, PathBuf)>> {
    let mut found = Vec::new();
    for day in std::fs::read_dir(root)? {
        let day = day?.path();
        if !day.is_dir() {
            continue;
        }
        let date: jiff::civil::Date = day
            .file_name()
            .context("a day has a name")?
            .to_string_lossy()
            .parse()?;
        for segment in std::fs::read_dir(&day)? {
            let path = segment?.path();
            if path.join("meta.json").exists() {
                let number = path
                    .file_name()
                    .context("a name")?
                    .to_string_lossy()
                    .parse()?;
                found.push((date, number, path));
            }
        }
    }
    found.sort_by_key(|(d, n, _)| (*d, *n));
    Ok(found)
}

/// Merges each segment's index into one tantivy segment, as a quiet day
/// ends up, and returns the segment directories.
fn merge(root: &Path) -> Result<usize> {
    let dirs = segment_dirs(root)?;
    for (_, _, dir) in &dirs {
        let index = Index::open_in_dir(dir)?;
        let ids = index.searchable_segment_ids()?;
        let mut writer: IndexWriter<TantivyDocument> =
            index.writer_with_num_threads(1, 64_000_000)?;
        if ids.len() > 1 {
            writer.merge(&ids).wait()?;
        }
        writer.garbage_collect_files().wait()?;
        writer.wait_merging_threads()?;
    }
    Ok(dirs.len())
}

/// Bytes of every file under `dir`.
fn disk_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        total += if meta.is_dir() {
            disk_bytes(&entry.path())?
        } else {
            meta.len()
        };
    }
    Ok(total)
}

/// Bytes per minute row of each field after the merge, as tantivy counts
/// them, the largest first, and the document store.
#[expect(clippy::cast_precision_loss, reason = "counts of a day fit an f64")]
fn fields(name: &str, root: &Path, minute_rows: usize) -> Result<()> {
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    let mut stored = 0;
    for (_, _, dir) in segment_dirs(root)? {
        let index = Index::open_in_dir(&dir)?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let usage = reader.searcher().space_usage()?;
        for s in usage.segments() {
            for part in [
                s.termdict(),
                s.postings(),
                s.positions(),
                s.fast_fields(),
                s.fieldnorms(),
            ] {
                for f in part.fields() {
                    *totals.entry(f.field_name().to_owned()).or_default() += f.total().get_bytes();
                }
            }
            stored += s.store().total().get_bytes();
        }
    }
    let mut sorted: Vec<_> = totals.into_iter().filter(|(_, b)| *b > 0).collect();
    sorted.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
    let per = |b: u64| b as f64 / minute_rows as f64;
    let list: Vec<String> = sorted
        .iter()
        .map(|(f, b)| format!("{f}:{:.1}", per(*b)))
        .collect();
    out(&format!(
        "{name}.field_bytes_per_minute_row={}",
        list.join(",")
    ))?;
    out(&format!(
        "{name}.stored_bytes_per_minute_row={:.2}",
        per(stored)
    ))
}
