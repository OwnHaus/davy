//! Metric segments on disk: `data/metrics/YYYY-MM-DD/N/`, one Tantivy
//! index a segment, with the schema of "Storage" under "Metrics" in
//! docs/design.md. A segment keeps the maps from series and bounds to its
//! dense ids, rebuilt from its series and bounds documents when it opens.

use super::{
    Bounds, HashKey, Kind, SeriesKey,
    row::{Row, encode_exemplar},
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};
use tantivy::{
    Index, IndexSettings, IndexWriter, TantivyDocument,
    schema::{
        FAST, Field, IndexRecordOption, NumericOptions, STORED, Schema, TextFieldIndexing,
        TextOptions,
    },
    store::{Compressor, ZstdCompressor},
};

#[path = "store_read.rs"]
mod read;
pub(crate) use read::{Columns, docs, index_searcher};
pub use read::{Stored, day_series, each, last_ended_mark, marks, rows};

/// What a document is, its `doc` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Doc {
    Series = 0,
    Minute = 1,
    Hour = 2,
    Bounds = 3,
    HourBuilt = 4,
    Mark = 5,
}

impl Doc {
    pub fn code(self) -> u64 {
        self as u64
    }

    /// The kind of document of code `code`.
    pub fn of(code: u64) -> Option<Self> {
        Some(match code {
            0 => Self::Series,
            1 => Self::Minute,
            2 => Self::Hour,
            3 => Self::Bounds,
            4 => Self::HourBuilt,
            5 => Self::Mark,
            _ => return None,
        })
    }
}

/// The indexing heap of an open segment.
pub const WRITER_HEAP: usize = 16_000_000;
/// What one series costs in a segment's maps: its slot in the map and its
/// entry, besides its name.
const SERIES_ENTRY: usize = 48 + size_of::<Info>();
/// What one set of bounds costs besides its bounds.
const BOUNDS_ENTRY: usize = 48 + size_of::<(u64, Arc<[f64]>)>();

/// The fields of a metric segment.
#[derive(Clone, Copy)]
pub struct Fields {
    pub doc: Field,
    pub project: Field,
    pub name: Field,
    pub series: Field,
    pub kind: Field,
    pub unit: Field,
    pub attrs: Field,
    pub key: Field,
    pub noisy: Field,
    pub bounds_id: Field,
    pub bounds: Field,
    pub at: Field,
    pub count: Field,
    pub sum: Field,
    pub min: Field,
    pub max: Field,
    pub last: Field,
    pub last_at: Field,
    pub writers: Field,
    pub refused: Field,
    pub buckets: Field,
    pub exemplar: Field,
}

/// An indexed u64 with no field norms: nothing here is scored, and a
/// norm costs a byte a document, a row included.
fn indexed_u64() -> NumericOptions {
    NumericOptions::default().set_indexed().set_fast()
}

/// A raw term per value with no field norms, as [`indexed_u64`].
fn raw_text() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("raw")
            .set_fieldnorms(false)
            .set_index_option(IndexRecordOption::Basic),
    )
}

/// The schema of a metric segment. Fields are only ever appended.
pub fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let fields = Fields {
        doc: b.add_u64_field("doc", indexed_u64()),
        project: b.add_u64_field("project", indexed_u64()),
        name: b.add_text_field("name", raw_text() | FAST),
        series: b.add_u64_field("series", indexed_u64()),
        kind: b.add_text_field("kind", STORED),
        unit: b.add_text_field("unit", STORED),
        attrs: b.add_text_field("attrs", raw_text()),
        key: b.add_bytes_field("key", STORED),
        noisy: b.add_u64_field("noisy", FAST),
        bounds_id: b.add_u64_field("bounds_id", FAST),
        bounds: b.add_bytes_field("bounds", STORED),
        at: b.add_i64_field("at", FAST),
        count: b.add_u64_field("count", FAST),
        sum: b.add_f64_field("sum", FAST),
        min: b.add_f64_field("min", FAST),
        max: b.add_f64_field("max", FAST),
        last: b.add_f64_field("last", FAST),
        last_at: b.add_i64_field("last_at", FAST),
        writers: b.add_u64_field("writers", FAST),
        refused: b.add_u64_field("refused", FAST),
        buckets: b.add_bytes_field("buckets", FAST),
        exemplar: b.add_bytes_field("exemplar", FAST),
    };
    (b.build(), fields)
}

/// The directory of segment `number` of `day` under the metric directory
/// `root`.
pub fn segment_dir(root: &Path, day: Date, number: u32) -> PathBuf {
    root.join(day.to_string()).join(number.to_string())
}

/// The file that says segment `number` of `day` has ended: no row goes
/// into it again, and every hour with minute rows in it is built. Kept
/// beside the index, where Tantivy never removes a file.
pub fn ended_file(root: &Path, day: Date, number: u32) -> PathBuf {
    root.join(day.to_string()).join(format!("{number}.ended"))
}

/// The segments of `day` under `root`, by number, and whether each ended.
pub fn segments(root: &Path, day: Date) -> Result<Vec<(u32, bool)>> {
    let dir = root.join(day.to_string());
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    for entry in entries {
        let name = entry?.file_name();
        let Some(number) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if number > 0 && number.to_string() == name.to_string_lossy() {
            out.push((number, ended_file(root, day, number).exists()));
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// What a segment knows of one of its series.
struct Info {
    project: i64,
    name: Arc<str>,
    kind: Kind,
    noisy: bool,
}

/// One open segment: its index and writer, its maps and its hours.
/// A dense bounds id and its bounds, under their hash.
type BoundsId = (u64, Arc<[f64]>);

pub struct Segment {
    pub day: Date,
    pub number: u32,
    index: Index,
    writer: IndexWriter,
    fields: Fields,
    series: HashMap<u128, u64>,
    /// By dense id, from 1.
    info: Vec<Info>,
    bounds: HashMap<u128, Vec<BoundsId>>,
    next_bounds: u64,
    /// The bytes of the two maps, against the writer's bound.
    pub map_bytes: usize,
    /// Hours with a marker.
    pub marked: BTreeSet<i64>,
    /// Hours with committed minute rows and no marker.
    pub unbuilt: BTreeSet<i64>,
    /// Hours of the minute rows written since the last commit.
    staged: BTreeSet<i64>,
    /// The latest minute with the server's mark, unix seconds.
    pub last_mark: Option<i64>,
    /// What it loses if it is dropped before its next commit, as refused
    /// requests by minute and project: the projects' refusal marks, one
    /// for each project with rows of a minute the writer wrote and forgot,
    /// and under project 0 the server's marks. See [`Segment::stage`].
    pub pending: BTreeMap<(i64, i64), u64>,
    pub dirty: bool,
    /// Set when a write or a commit failed: the writer lost its workers,
    /// so the segment is dropped and opened again from what it committed,
    /// and nothing is written or committed through it meanwhile.
    pub failed: bool,
    /// The failures the tests inject.
    #[cfg(test)]
    pub fail: Faults,
    /// The commits that wrote, for the tests.
    #[cfg(test)]
    pub commits: usize,
    /// Counts the segment alive in its days, for the tests.
    #[cfg(test)]
    pub alive: Option<super::days::Alive>,
}

/// Failures a test injects into a segment.
#[cfg(test)]
#[derive(Default)]
pub struct Faults {
    /// Fails the next commit.
    pub commit: bool,
    /// Fails every write.
    pub adds: bool,
}

impl Segment {
    /// Opens segment `number` of `day` in `root`, made when there is none,
    /// and rebuilds its maps under `key` from its series and bounds
    /// documents.
    pub fn open(root: &Path, day: Date, number: u32, key: &HashKey) -> Result<Self> {
        let dir = segment_dir(root, day, number);
        let (schema, fields) = schema();
        let index = if dir.join("meta.json").exists() {
            Index::open_in_dir(&dir)?
        } else {
            std::fs::create_dir_all(&dir)?;
            Index::builder()
                .schema(schema)
                .settings(IndexSettings {
                    docstore_compression: Compressor::Zstd(ZstdCompressor::default()),
                    ..Default::default()
                })
                .create_in_dir(&dir)?
        };
        let writer = index.writer_with_num_threads(1, WRITER_HEAP)?;
        let mut segment = Self {
            day,
            number,
            index,
            writer,
            fields,
            series: HashMap::new(),
            info: Vec::new(),
            bounds: HashMap::new(),
            next_bounds: 1,
            map_bytes: 0,
            marked: BTreeSet::new(),
            unbuilt: BTreeSet::new(),
            staged: BTreeSet::new(),
            last_mark: None,
            pending: BTreeMap::new(),
            dirty: false,
            failed: false,
            #[cfg(test)]
            fail: Faults::default(),
            #[cfg(test)]
            commits: 0,
            #[cfg(test)]
            alive: None,
        };
        read::rebuild(&mut segment, key).with_context(|| format!("reading {}", dir.display()))?;
        Ok(segment)
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Whether minute rows of hour `hour` were written since the last
    /// commit.
    pub fn staged(&self, hour: i64) -> bool {
        self.staged.contains(&hour)
    }

    /// The dense id of series `key` of `project`, whose hash is `hash`,
    /// with its series document written when it is new here, and again
    /// with `noisy` set the first time a noisy point comes.
    pub fn series_id(
        &mut self,
        hash: u128,
        project: i64,
        key: &SeriesKey,
        noisy: bool,
    ) -> Result<u64> {
        if let Some(&id) = self.series.get(&hash) {
            let at = usize::try_from(id - 1)?;
            if noisy && !self.info[at].noisy {
                self.series_doc(project, key, id, true)?;
                self.info[at].noisy = true;
            }
            return Ok(id);
        }
        let id = self.info.len() as u64 + 1;
        self.series_doc(project, key, id, noisy)?;
        let name: Arc<str> = key.name().into();
        self.map_bytes += SERIES_ENTRY + name.len();
        self.info.push(Info {
            project,
            name,
            kind: key.kind(),
            noisy,
        });
        self.series.insert(hash, id);
        Ok(id)
    }

    fn series_doc(&mut self, project: i64, key: &SeriesKey, id: u64, noisy: bool) -> Result<()> {
        let f = &self.fields;
        let mut d = TantivyDocument::default();
        d.add_u64(f.doc, Doc::Series.code());
        d.add_u64(f.project, project.cast_unsigned());
        d.add_text(f.name, key.name());
        d.add_u64(f.series, id);
        d.add_text(f.kind, key.kind().as_str());
        d.add_text(f.unit, key.unit());
        for (k, v) in key.attrs().as_slice() {
            d.add_text(f.attrs, format!("{k}={}", v.text()));
        }
        d.add_bytes(f.key, &key.encode());
        d.add_u64(f.noisy, u64::from(noisy));
        self.add(d)
    }

    /// The dense id of `bounds`, with its bounds document written when it
    /// is new here. The full bounds are compared on a hit, so two sets
    /// never share an id.
    pub fn bounds_id(&mut self, bounds: &Bounds) -> Result<u64> {
        let same = self.bounds.get(&bounds.id()).and_then(|sets| {
            sets.iter()
                .find(|(_, b)| **b == *bounds.bounds())
                .map(|(id, _)| *id)
        });
        if let Some(id) = same {
            return Ok(id);
        }
        let id = self.next_bounds;
        let mut d = TantivyDocument::default();
        d.add_u64(self.fields.doc, Doc::Bounds.code());
        d.add_u64(self.fields.bounds_id, id);
        let bytes: Vec<u8> = bounds
            .bounds()
            .iter()
            .flat_map(|b| b.to_le_bytes())
            .collect();
        d.add_bytes(self.fields.bounds, &bytes);
        self.add(d)?;
        self.remember_bounds(bounds.id(), id, bounds.bounds().into());
        Ok(id)
    }

    fn remember_bounds(&mut self, hash: u128, id: u64, bounds: Arc<[f64]>) {
        self.map_bytes += BOUNDS_ENTRY + bounds.len() * size_of::<f64>();
        self.next_bounds = self.next_bounds.max(id + 1);
        self.bounds.entry(hash).or_default().push((id, bounds));
    }

    /// The project and kind of series `id`.
    fn series_info(&self, id: u64) -> Option<&Info> {
        self.info.get(usize::try_from(id.checked_sub(1)?).ok()?)
    }

    /// Writes `row` of series `id` as a minute or an hour row at `at`,
    /// unix seconds.
    pub fn add_row(&mut self, doc: Doc, at: i64, id: u64, bounds: u64, row: &Row) -> Result<()> {
        let info = self
            .series_info(id)
            .with_context(|| format!("no series {id} in the segment"))?;
        let f = &self.fields;
        let mut d = TantivyDocument::default();
        d.add_u64(f.doc, doc.code());
        d.add_u64(f.project, info.project.cast_unsigned());
        d.add_text(f.name, &*info.name);
        d.add_u64(f.series, id);
        d.add_i64(f.at, at);
        row_fields(f, &mut d, bounds, row)?;
        if doc == Doc::Minute {
            self.staged.insert(hour_of(at));
        }
        self.add(d)
    }

    /// Writes the marker of hour `at`: its hour rows are built.
    pub fn add_hour_built(&mut self, at: i64) -> Result<()> {
        let mut d = TantivyDocument::default();
        d.add_u64(self.fields.doc, Doc::HourBuilt.code());
        d.add_u64(self.fields.project, 0);
        d.add_i64(self.fields.at, at);
        self.add(d)?;
        self.marked.insert(at);
        self.unbuilt.remove(&at);
        Ok(())
    }

    /// Writes a minute mark at `at`: the server's with project 0, or a
    /// project's with its refused requests.
    pub fn add_mark(&mut self, project: i64, at: i64, refused: Option<u64>) -> Result<()> {
        let mut d = TantivyDocument::default();
        d.add_u64(self.fields.doc, Doc::Mark.code());
        d.add_u64(self.fields.project, project.cast_unsigned());
        d.add_i64(self.fields.at, at);
        if let Some(n) = refused {
            d.add_u64(self.fields.refused, n);
        }
        self.add(d)?;
        if project == 0 {
            self.last_mark = self.last_mark.max(Some(at));
        }
        self.stage((at, project), refused.unwrap_or(1));
        Ok(())
    }

    /// Counts `n` refused requests of minute and project `key` as lost if
    /// the segment is dropped before its next commit.
    pub fn stage(&mut self, key: (i64, i64), n: u64) {
        *self.pending.entry(key).or_default() += n;
    }

    fn add(&mut self, d: TantivyDocument) -> Result<()> {
        anyhow::ensure!(!self.failed, "the segment failed and opens again");
        #[cfg(test)]
        if self.fail.adds {
            self.failed = true;
            anyhow::bail!("a write that fails, for the tests");
        }
        if let Err(e) = self.writer.add_document(d) {
            self.failed = true;
            return Err(e.into());
        }
        self.dirty = true;
        Ok(())
    }

    /// Commits what was written. A failure leaves the writer without its
    /// workers: the segment is marked failed, and the caller drops it and
    /// opens it again.
    pub fn commit(&mut self) -> Result<()> {
        anyhow::ensure!(!self.failed, "the segment failed and opens again");
        if self.dirty {
            #[cfg(test)]
            if std::mem::take(&mut self.fail.commit) {
                self.failed = true;
                anyhow::bail!("a commit that fails, for the tests");
            }
            if let Err(e) = self.writer.commit() {
                self.failed = true;
                return Err(e.into());
            }
            self.dirty = false;
            #[cfg(test)]
            {
                self.commits += 1;
            }
            self.pending.clear();
            for hour in std::mem::take(&mut self.staged) {
                if !self.marked.contains(&hour) {
                    self.unbuilt.insert(hour);
                }
            }
        }
        Ok(())
    }

    /// Commits and waits for the merges.
    pub fn close(mut self) -> Result<()> {
        self.commit()?;
        self.writer.wait_merging_threads()?;
        Ok(())
    }
}

fn row_fields(f: &Fields, d: &mut TantivyDocument, bounds: u64, row: &Row) -> Result<()> {
    let put = |d: &mut TantivyDocument, field, v: Option<f64>| {
        if let Some(v) = v {
            d.add_f64(field, v);
        }
    };
    match row.kind {
        Kind::Counter => put(d, f.sum, row.sum),
        Kind::Gauge => {
            d.add_u64(f.count, row.count);
            put(d, f.sum, row.sum);
            put(d, f.min, row.min);
            put(d, f.max, row.max);
            put(d, f.last, row.last);
            if let Some(at) = row.last_at {
                d.add_i64(f.last_at, at);
            }
            d.add_u64(f.writers, row.writers());
        }
        Kind::Histogram => {
            d.add_u64(f.bounds_id, bounds);
            d.add_u64(f.count, row.count);
            put(d, f.sum, row.sum);
            put(d, f.min, row.min);
            put(d, f.max, row.max);
            if !row.buckets.is_empty() {
                let mut bytes = Vec::new();
                super::hist::encode(&row.buckets, &mut bytes)?;
                d.add_bytes(f.buckets, &bytes);
            }
        }
    }
    if let Some(p) = &row.exemplar {
        d.add_bytes(f.exemplar, &encode_exemplar(&p.exemplar));
    }
    Ok(())
}

/// The start of the hour of `at`, unix seconds.
pub fn hour_of(at: i64) -> i64 {
    at.div_euclid(3_600) * 3_600
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
