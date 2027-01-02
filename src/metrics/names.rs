//! `metric_names`: the metrics a project has, from series documents
//! only, newest day first, with the budget and the partial answers of
//! `metric_stats`. A day the budget cuts is left out whole. See
//! "Queries" under "Metrics" in docs/design.md.

use super::{
    Kind,
    read::{self, Budget, DAY, HOUR, MAX_SERIES, Opened, RowQuery, SeriesDoc, day_start},
    store::Doc,
};
use anyhow::Result;
use jiff::civil::Date;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::ControlFlow,
    path::Path,
};

/// At most this many names an answer.
pub const MAX_NAMES: usize = 200;
/// At most this many values of an attribute key.
pub const MAX_VALUES: usize = 10;

/// What `metric_names` asks for. `since` and `until` are unix seconds.
#[derive(Debug, Clone, Default)]
pub struct NamesQuery {
    pub project: i64,
    /// A substring of the name.
    pub matching: Option<String>,
    /// Exactly one name, answered with its attribute keys.
    pub name: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// The days of metrics the project keeps, which a read never reaches
    /// past.
    pub reach_days: i64,
}

/// One metric: a name with a kind and a unit.
#[derive(Debug, Clone, PartialEq)]
pub struct Metric {
    pub name: String,
    pub kind: Kind,
    pub unit: String,
    pub series: u64,
    /// The newest day with one of its series.
    pub last_seen: Date,
    pub noisy: bool,
    /// Some gauge series had more than one writer in more than half of
    /// its minutes of the range's last hour; `None` when the budget cut
    /// that read, and for a counter or a histogram `Some(false)`.
    pub shared: Option<bool>,
    /// It has an overflow series in the range.
    pub overflow: bool,
    /// With `name` only: its attribute keys, by key.
    pub keys: Vec<Key>,
}

/// An attribute key of a metric.
#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    pub key: String,
    /// Its distinct values.
    pub values: u64,
    /// Up to [`MAX_VALUES`] values with their series, the most first.
    pub top: Vec<(String, u64)>,
}

/// The answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Names {
    pub from: i64,
    pub to: i64,
    pub metrics: Vec<Metric>,
    /// Metrics past [`MAX_NAMES`] left out.
    pub more: usize,
    pub partial: bool,
    /// Nothing before it was read, when the budget cut the read of the
    /// series documents; a cut read of `shared` leaves it `None`.
    pub unscanned_to: Option<i64>,
    /// Segments and documents that did not read, left out.
    pub skipped: u64,
}

/// A metric as its series documents are read.
#[derive(Default)]
struct Seen {
    series: u64,
    newest: Option<Date>,
    noisy: bool,
    overflow: bool,
    values: BTreeMap<String, HashMap<String, u64>>,
    /// For a gauge: its series' hashes by dense id, in each segment of
    /// the range's last hour, to read `shared`.
    ids: HashMap<(Date, u32), HashMap<u64, u128>>,
}

/// What the series pass read.
#[derive(Default)]
struct Read {
    metrics: BTreeMap<(String, Kind, String), Seen>,
    /// Every series read, by hash.
    all: HashSet<u128>,
    /// The segments of the range's last hour, open for `shared`.
    last_hour: Vec<Opened>,
    cut: Option<Date>,
    skipped: u64,
}

/// Answers `q` at `now`, unix seconds, from the metric directory `root`,
/// until `budget` passes.
pub fn metric_names(root: &Path, q: &NamesQuery, now: i64, budget: &Budget) -> Result<Names> {
    let (from, to) = read::range((q.since, q.until), DAY, now, q.reach_days)?;
    let hour = to.saturating_sub(HOUR).max(from);
    let mut r = Read::default();
    for day in read::days(root, from, to)? {
        if !series_of_day(root, q, day, hour, &mut r, budget)? {
            r.cut = Some(day);
            break;
        }
    }
    let Read {
        metrics: seen,
        last_hour,
        cut,
        mut skipped,
        ..
    } = r;
    let mut metrics: Vec<(Metric, Seen)> = (seen.into_iter())
        .map(|((name, kind, unit), s)| (metric(name, kind, unit, &s, q.name.is_some()), s))
        .collect();
    metrics.sort_by(|a, b| {
        b.0.series
            .cmp(&a.0.series)
            .then_with(|| a.0.name.cmp(&b.0.name))
    });
    let more = metrics.len().saturating_sub(MAX_NAMES);
    metrics.truncate(MAX_NAMES);
    let mut unsure = false;
    for (m, s) in &mut metrics {
        if m.kind == Kind::Gauge && !unsure {
            let (seen, s) = shared(&last_hour, q.project, m, s, (hour, to), budget)?;
            (m.shared, unsure) = (seen, seen.is_none());
            skipped += s;
        }
    }
    Ok(Names {
        from,
        to,
        metrics: metrics.into_iter().map(|(m, _)| m).collect(),
        more,
        partial: cut.is_some() || unsure || skipped > 0,
        unscanned_to: cut.map(|d| (day_start(d) + DAY).clamp(from, to)),
        skipped,
    })
}

/// Reads the series documents of `day` into `r`, whole or not at all.
/// Whether it read them all before `budget` passed and within
/// [`MAX_SERIES`]; it stops at the first document past it, so a day
/// holds at most that many documents before they are noted.
fn series_of_day(
    root: &Path,
    q: &NamesQuery,
    day: Date,
    hour: i64,
    r: &mut Read,
    budget: &Budget,
) -> Result<bool> {
    let in_hour = day_start(day) + DAY > hour;
    let mut docs: Vec<(u32, SeriesDoc)> = Vec::new();
    let mut opened = Vec::new();
    for number in read::segments(root, day)? {
        if budget.passed() {
            return Ok(false);
        }
        let Ok(seg) = Opened::open(root, day, number) else {
            r.skipped += 1;
            continue;
        };
        let (all, skipped) = seg.series(q.project, q.name.as_deref(), budget, |doc| {
            let matching = q.matching.as_ref();
            if matching.is_none_or(|m| doc.key.name().contains(m.as_str())) {
                docs.push((number, doc));
            }
            if r.all.len().saturating_add(docs.len()) > MAX_SERIES {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        })?;
        r.skipped += skipped;
        if !all {
            return Ok(false);
        }
        if in_hour {
            opened.push(seg);
        }
    }
    for (number, doc) in &docs {
        note(r, q, (day, *number), doc, in_hour);
    }
    r.last_hour.extend(opened);
    Ok(true)
}

/// Adds the series document `doc` of segment `seg` to its metric.
fn note(r: &mut Read, q: &NamesQuery, seg: (Date, u32), doc: &SeriesDoc, in_hour: bool) {
    let k = &doc.key;
    let hash = read::series_hash(k);
    let new = r.all.insert(hash);
    let s = (r.metrics)
        .entry((k.name().to_owned(), k.kind(), k.unit().to_owned()))
        .or_default();
    s.newest = s.newest.max(Some(seg.0));
    s.noisy |= doc.noisy;
    s.overflow |= k.is_overflow();
    s.series += u64::from(new);
    if k.kind() == Kind::Gauge && in_hour {
        s.ids.entry(seg).or_default().insert(doc.id, hash);
    }
    if new && q.name.is_some() {
        for (key, value) in k.attrs().as_slice() {
            *(s.values.entry(key.clone()).or_default())
                .entry(value.text())
                .or_default() += 1;
        }
    }
}

fn metric(name: String, kind: Kind, unit: String, s: &Seen, keys: bool) -> Metric {
    let keys = if keys {
        (s.values.iter())
            .map(|(key, values)| {
                let mut top: Vec<(String, u64)> =
                    values.iter().map(|(v, n)| (v.clone(), *n)).collect();
                top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                top.truncate(MAX_VALUES);
                Key {
                    key: key.clone(),
                    values: values.len() as u64,
                    top,
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    Metric {
        name,
        kind,
        unit,
        series: s.series,
        last_seen: s.newest.unwrap_or_default(),
        noisy: s.noisy,
        shared: (kind != Kind::Gauge).then_some(false),
        overflow: s.overflow,
        keys,
    }
}

/// Whether some series of gauge `m` had more than one writer in more
/// than half of its minute rows in `[from, to)`, counted by series
/// across segments, `None` when `budget` passed, and the rows skipped.
fn shared(
    segments: &[Opened],
    project: i64,
    m: &Metric,
    s: &Seen,
    (from, to): (i64, i64),
    budget: &Budget,
) -> Result<(Option<bool>, u64)> {
    let mut counts: HashMap<u128, (u64, u64)> = HashMap::new();
    let mut skipped = 0;
    for seg in segments {
        let Some(ids) = s.ids.get(&(seg.day, seg.number)) else {
            continue;
        };
        let q = RowQuery {
            doc: Doc::Minute,
            project,
            name: &m.name,
            from,
            to,
        };
        let keep = |id: u64, _| ids.contains_key(&id).then_some(Kind::Gauge);
        let (all, s) = seg.rows(&q, budget, keep, |r| {
            let c = counts.entry(ids[&r.series]).or_default();
            c.0 += u64::from(r.row.writers > 1);
            c.1 += 1;
            Ok(())
        })?;
        skipped += s;
        if !all {
            return Ok((None, skipped));
        }
    }
    let shared = counts.values().any(|&(multi, rows)| 2 * multi > rows);
    Ok((Some(shared), skipped))
}

#[cfg(test)]
#[path = "names_tests.rs"]
mod tests;
