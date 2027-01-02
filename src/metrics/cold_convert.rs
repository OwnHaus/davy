//! Turns one hot metric segment into its cold files: for each project a
//! `<project>.dmh` with its series, the bounds its rows use and its hour
//! rows, and a `<project>.dmm` with its minute rows and minute marks, the
//! server's of project 0 into `0.dmm`. Hour markers are left out: every
//! hour with minute rows must be built first, so a cold hour is always
//! read from `.dmh`.

use super::{
    file::{BLOCK_BYTES, LEVEL, Writer},
    format::{Meta, Part, SeriesEntry, bloom_id},
};
use crate::{
    logs::store::cold::layout::{self, Kind as ColdKind},
    metrics::{
        SeriesKey,
        store::{self, Columns, Doc, docs, hour_of, index_searcher},
    },
    traces::store::cold::file::yyyymmdd,
};
use anyhow::{Context as _, Result, bail, ensure};
use jiff::civil::Date;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};
use tantivy::{DocAddress, Index, TantivyDocument, schema::Value as _};

/// How many rows a conversion writes between looks at its stop flag.
const STOP_EVERY: usize = 4096;

/// One file the conversion of a segment wrote.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the tests read what a conversion wrote")
)]
pub(crate) struct Converted {
    pub(crate) part: Part,
    pub(crate) project: u64,
    pub(crate) path: PathBuf,
    pub(crate) rows: u64,
    pub(crate) bytes: u64,
}

/// A series document of the segment, with the bloom ids of its name and
/// `key=value` pairs when its key reads.
struct Named {
    project: u64,
    entry: SeriesEntry,
    name: String,
    ids: Option<([u8; 16], Vec<[u8; 16]>)>,
}

/// Where a row lies in the segment, ordered for the files: by project and
/// part, then by name, series, bounds id and time.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    project: u64,
    part: u8,
    name: u32,
    series: u64,
    bounds: u64,
    at: i64,
    doc: u8,
    ord: u32,
    d: u32,
}

/// What a pass over the segment found.
#[derive(Default)]
struct Found {
    series: Vec<Named>,
    bounds: BTreeMap<u64, Vec<u8>>,
    keys: Vec<Key>,
    built: BTreeSet<i64>,
    minute_hours: BTreeSet<i64>,
}

/// Writes hot segment `number` of `day` under the metric directory
/// `root`: hour files into `hours` and minute files into `minutes`.
/// Returns what it wrote. `stop` is asked every few thousand rows and
/// ends the work. An hour with minute rows and no marker fails it: the
/// caller builds every hour first.
pub(crate) fn segment(
    root: &Path,
    day: Date,
    number: u32,
    (hours, minutes): (&Path, &Path),
    stop: &dyn Fn() -> bool,
) -> Result<Vec<Converted>> {
    let dir = store::segment_dir(root, day, number);
    let index = Index::open_in_dir(&dir).with_context(|| format!("open {}", dir.display()))?;
    let searcher = index_searcher(&index)?;
    let columns = searcher
        .segment_readers()
        .iter()
        .map(Columns::of)
        .collect::<Result<Vec<_>>>()?;
    let mut found = read(&searcher, &columns)?;
    if let Some(hour) = found.minute_hours.difference(&found.built).next() {
        bail!("segment {number} of {day} holds minutes of hour {hour} and not its hour rows");
    }
    let ranks = ranks(&found.series);
    for k in &mut found.keys {
        k.name = ranks.get(&k.series).copied().unwrap_or(0);
    }
    found.keys.sort_unstable();
    let mut projects: BTreeSet<u64> = found.series.iter().map(|s| s.project).collect();
    projects.extend(found.keys.iter().map(|k| k.project));
    let mut w = Write {
        found: &found,
        columns: &columns,
        by_id: found.series.iter().map(|s| (s.entry.id, s)).collect(),
        at: (day, number),
        stop,
        written: 0,
    };
    let mut out = Vec::new();
    for project in projects {
        for (part, dir) in [(Part::Hours, hours), (Part::Minutes, minutes)] {
            out.extend(w.file(project, part, dir)?);
        }
    }
    Ok(out)
}

/// What the files of one segment are written from.
struct Write<'a> {
    found: &'a Found,
    columns: &'a [Columns],
    by_id: HashMap<u64, &'a Named>,
    /// The day and the segment's number.
    at: (Date, u32),
    stop: &'a dyn Fn() -> bool,
    /// The rows written so far, for [`STOP_EVERY`].
    written: usize,
}

impl Write<'_> {
    /// Writes the file of `part` of `project` into `dir`, none when the
    /// project has nothing of that part.
    fn file(&mut self, project: u64, part: Part, dir: &Path) -> Result<Option<Converted>> {
        let (day, number) = self.at;
        let found = self.found;
        let rows: Vec<&Key> = (found.keys.iter())
            .filter(|k| k.project == project && k.part == part as u8)
            .collect();
        let series: Vec<&Named> = (found.series.iter())
            .filter(|s| part == Part::Hours && s.project == project)
            .collect();
        if rows.is_empty() && series.is_empty() {
            return Ok(None);
        }
        let kind = if part == Part::Hours {
            ColdKind::MetricHours
        } else {
            ColdKind::MetricMinutes
        };
        let path = layout::file(kind, dir, project);
        let mut w = Writer::create(&path, LEVEL, BLOCK_BYTES)?;
        for s in series {
            w.series(&s.entry)?;
        }
        if part == Part::Hours {
            let used = project_bounds(&found.keys, project);
            for (id, bytes) in found.bounds.range(..).filter(|(id, _)| used.contains(id)) {
                w.bounds(*id, bytes)?;
            }
        }
        for k in &rows {
            if self.written.is_multiple_of(STOP_EVERY) {
                ensure!(!(self.stop)(), "the conversion of {day} was stopped");
            }
            self.written += 1;
            let mut row = self.columns[k.ord as usize].cold(k.d, k.at)?;
            row.doc = k.doc;
            let ids = self.by_id.get(&k.series).and_then(|s| s.ids.as_ref());
            match ids.filter(|_| u64::from(k.doc) != Doc::Mark.code()) {
                Some((name, pairs)) => w.push(row, Some(name), pairs)?,
                None => w.push(row, None, &[])?,
            }
        }
        let meta = Meta {
            day: yyyymmdd(day),
            project,
            seq: number,
            part,
        };
        let bytes = w.finish(meta)?;
        Ok(Some(Converted {
            part,
            project,
            path,
            rows: rows.len() as u64,
            bytes,
        }))
    }
}

/// One pass over every live document of the segment.
fn read(searcher: &tantivy::Searcher, columns: &[Columns]) -> Result<Found> {
    let fields = store::schema().1;
    let mut found = Found::default();
    for (ord, reader) in searcher.segment_readers().iter().enumerate() {
        let ord = u32::try_from(ord)?;
        let c = &columns[ord as usize];
        for (d, code) in docs(reader)? {
            let at = c.at.as_ref().and_then(|a| a.first(d)).unwrap_or(0);
            let project = Columns::u64(c.project.as_ref(), d).unwrap_or(0);
            let series = Columns::u64(c.series.as_ref(), d).unwrap_or(0);
            let bounds = Columns::u64(c.bounds_id.as_ref(), d).unwrap_or(0);
            let stored =
                || -> Result<TantivyDocument> { Ok(searcher.doc(DocAddress::new(ord, d))?) };
            let bytes = |doc: &TantivyDocument, field| {
                (doc.get_first(field).and_then(|v| v.as_bytes())).map(<[u8]>::to_vec)
            };
            let part = match code.and_then(Doc::of) {
                Some(Doc::Series) => {
                    let key = bytes(&stored()?, fields.key).context("a series without its key")?;
                    found.series.push(named(project, series, c, d, key));
                    continue;
                }
                Some(Doc::Bounds) => {
                    let b = bytes(&stored()?, fields.bounds).context("bounds without bytes")?;
                    found.bounds.insert(bounds, b);
                    continue;
                }
                Some(Doc::HourBuilt) => {
                    found.built.insert(at);
                    continue;
                }
                Some(Doc::Hour) => Part::Hours,
                Some(Doc::Minute) => {
                    found.minute_hours.insert(hour_of(at));
                    Part::Minutes
                }
                Some(Doc::Mark) => Part::Minutes,
                None => continue,
            };
            found.keys.push(Key {
                project,
                part: part as u8,
                name: 0,
                series,
                bounds,
                at,
                doc: u8::try_from(code.unwrap_or(0))?,
                ord,
                d,
            });
        }
    }
    Ok(found)
}

/// A series document with the bloom ids of its key, when it reads.
fn named(project: u64, id: u64, c: &Columns, d: u32, key: Vec<u8>) -> Named {
    let decoded = SeriesKey::decode(&key);
    let name = decoded
        .as_ref()
        .map(|k| k.name().to_owned())
        .unwrap_or_default();
    let ids = decoded.map(|k| {
        let pairs = (k.attrs().as_slice().iter())
            .map(|(k, v)| bloom_id(&format!("{k}={}", v.text())))
            .collect();
        (bloom_id(k.name()), pairs)
    });
    Named {
        project,
        entry: SeriesEntry {
            id,
            noisy: Columns::u64(c.noisy.as_ref(), d) == Some(1),
            key,
        },
        name,
        ids,
    }
}

/// Each series id's place among the segment's names, from 1.
fn ranks(series: &[Named]) -> HashMap<u64, u32> {
    let names: BTreeSet<&str> = series.iter().map(|s| s.name.as_str()).collect();
    let rank: HashMap<&str, u32> = names.into_iter().zip(1..).collect();
    series
        .iter()
        .map(|s| (s.entry.id, rank[s.name.as_str()]))
        .collect()
}

/// The bounds ids the rows of `project` use.
fn project_bounds(keys: &[Key], project: u64) -> BTreeSet<u64> {
    (keys.iter())
        .filter(|k| k.project == project && k.bounds != 0)
        .map(|k| k.bounds)
        .collect()
}
