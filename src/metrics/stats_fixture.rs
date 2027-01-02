//! Segments written by hand for the read tests: literal rows of literal
//! series at literal times, and the calls that read them back.

use super::{Agg, Cond, Filter, GroupKey, Stats, StatsQuery, Step, metric_stats};
use crate::metrics::{
    AttrValue, Bounds, Exemplar, HashKey, Kind, SeriesKey, hist,
    read::{Budget, HOUR},
    row::{Picked, Row},
    sentry_attributes,
    store::{Doc, Segment},
};
use jiff::civil::Date;
use std::path::{Path, PathBuf};

pub const PROJECT: i64 = 1;
pub const KEY: [u8; 32] = [7; 32];
/// 2026-11-20 00:00 UTC.
pub const DAY0: i64 = 1_795_132_800;
/// Noon of [`DAY0`], the clock of most tests.
pub const NOW: i64 = DAY0 + 12 * HOUR;

pub fn root(name: &str) -> PathBuf {
    crate::test_support::scratch(name).join("metrics")
}

pub fn day(at: i64) -> Date {
    crate::metrics::read::day_of(at)
}

/// A series key of `name` with string attributes.
pub fn key(name: &str, kind: Kind, unit: &str, attrs: &[(&str, &str)]) -> SeriesKey {
    let attrs = attrs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), AttrValue::Str((*v).to_owned())))
        .collect();
    SeriesKey::new(name, kind, unit, sentry_attributes(attrs).unwrap()).unwrap()
}

/// Segment `number` of the day of `at`, opened to write.
pub fn segment(root: &Path, at: i64, number: u32) -> Segment {
    Segment::open(root, day(at), number, &HashKey::new(KEY)).unwrap()
}

/// The dense id of `key` in `seg`.
pub fn id(seg: &mut Segment, key: &SeriesKey) -> u64 {
    let hash = key.id(PROJECT, &HashKey::new(KEY));
    seg.series_id(hash, PROJECT, key, false).unwrap()
}

/// Writes one minute row of `key` at `at`.
pub fn minute(seg: &mut Segment, key: &SeriesKey, at: i64, row: &Row) {
    write(seg, Doc::Minute, key, at, row);
}

/// Writes one hour row of `key` at `at`.
pub fn hour(seg: &mut Segment, key: &SeriesKey, at: i64, row: &Row) {
    write(seg, Doc::Hour, key, at, row);
}

fn write(seg: &mut Segment, doc: Doc, key: &SeriesKey, at: i64, row: &Row) {
    let id = id(seg, key);
    seg.add_row(doc, at, id, 0, row).unwrap();
}

/// A counter row with `sum`.
pub fn counter(sum: f64) -> Row {
    let mut row = Row::empty(Kind::Counter);
    row.sum = Some(sum);
    row
}

/// A gauge row of `values`, the last read at `last_at`, unix seconds.
pub fn gauge(values: &[f64], last_at: i64) -> Row {
    let mut row = Row::empty(Kind::Gauge);
    row.count = values.len() as u64;
    row.sum = Some(values.iter().sum());
    row.min = values.iter().copied().reduce(f64::min);
    row.max = values.iter().copied().reduce(f64::max);
    row.last = values.last().copied();
    row.last_at = Some(last_at * 1_000);
    row.writers = 1;
    row
}

/// A gauge row ended by a staleness marker at `at`, unix seconds.
pub fn stale(at: i64) -> Row {
    let mut row = Row::empty(Kind::Gauge);
    row.last_at = Some(at * 1_000);
    row.writers = 1;
    row
}

/// A histogram row of `values` in the log buckets.
pub fn log_hist(values: &[f64]) -> Row {
    hist_row(values, hist::log_bucket)
}

/// A histogram row of `values` in explicit `bounds`.
pub fn explicit_hist(values: &[f64], bounds: &[f64]) -> Row {
    hist_row(values, |v| {
        let at = bounds.iter().position(|b| v <= *b).unwrap_or(bounds.len());
        u32::try_from(at).unwrap()
    })
}

fn hist_row(values: &[f64], bucket: impl Fn(f64) -> u32) -> Row {
    let mut row = Row::empty(Kind::Histogram);
    row.count = values.len() as u64;
    row.sum = Some(values.iter().sum());
    row.min = values.iter().copied().reduce(f64::min);
    row.max = values.iter().copied().reduce(f64::max);
    let mut buckets: Vec<(u32, u64)> = Vec::new();
    for v in values {
        let b = bucket(*v);
        match buckets.iter_mut().find(|(i, _)| *i == b) {
            Some((_, n)) => *n += 1,
            None => buckets.push((b, 1)),
        }
    }
    buckets.sort_unstable();
    row.buckets = buckets;
    row
}

/// Writes a histogram row of `key` at `at` with explicit `bounds`.
pub fn hist_minute(seg: &mut Segment, key: &SeriesKey, at: i64, values: &[f64], bounds: &[f64]) {
    let id = id(seg, key);
    let b = seg
        .bounds_id(&Bounds::new(bounds, &HashKey::new(KEY)).unwrap())
        .unwrap();
    seg.add_row(Doc::Minute, at, id, b, &explicit_hist(values, bounds))
        .unwrap();
}

/// `row` with an exemplar of trace `trace` and `value`, taken at `at`.
pub fn with_exemplar(mut row: Row, trace: u8, value: f64, at: i64) -> Row {
    row.exemplar = Some(Picked {
        at: at * 1_000_000_000,
        exemplar: Exemplar::new([trace; 16], None, value).unwrap(),
    });
    row
}

/// Commits `seg` and lets it go.
pub fn done(seg: Segment) {
    seg.close().unwrap();
}

/// A call for `name` with `agg` over `[since, until)`.
pub fn query(name: &str, agg: Agg, since: i64, until: i64, step: Step) -> StatsQuery {
    StatsQuery {
        project: PROJECT,
        name: name.to_owned(),
        kind: None,
        unit: None,
        filters: Vec::new(),
        agg,
        by: Vec::new(),
        since: Some(since),
        until: Some(until),
        step,
        limit: None,
        reach_days: 400,
    }
}

/// `where key = value`.
pub fn equal(key: &str, value: &str) -> Filter {
    Filter {
        key: key.to_owned(),
        cond: Cond::AnyOf(vec![value.to_owned()]),
    }
}

/// A budget that never passes and reads no clock.
pub fn ample() -> Budget {
    Budget::checks(usize::MAX)
}

/// `q` answered at `now`.
pub fn stats(root: &Path, q: &StatsQuery, now: i64) -> Stats {
    metric_stats(root, q, now, &ample()).unwrap()
}

/// The refusal of `q` at `now`.
pub fn refused(root: &Path, q: &StatsQuery, now: i64) -> String {
    let err = metric_stats(root, q, now, &ample()).unwrap_err();
    err.downcast::<crate::metrics::read::Refused>()
        .expect("a refusal")
        .to_string()
}

/// Each group's key and its values as `(at, value)`.
pub fn values(s: &Stats) -> Vec<(GroupKey, Vec<(i64, f64)>)> {
    s.groups
        .iter()
        .map(|g| {
            (
                g.key.clone(),
                g.values.iter().map(|r| (r.at, r.value)).collect(),
            )
        })
        .collect()
}

/// The first group's values as `(at, value)`.
pub fn series0(s: &Stats) -> Vec<(i64, f64)> {
    values(s)
        .into_iter()
        .next()
        .map(|g| g.1)
        .unwrap_or_default()
}

/// The first group's total.
pub fn total(s: &Stats) -> Option<f64> {
    s.groups.first().and_then(|g| g.total).map(|t| t.value)
}
