//! The trace store: one Tantivy index per UTC day of a span's end, under
//! `data/traces/YYYY-MM-DD/`, written by the trace writer thread
//! ([`TraceWriter`]). See "Storage" under "Traces" in docs/design.md.

use super::{AttrValue, Span, SpanKind, SpanStatus, hex};
use crate::{logs::store::open_day, time::day_of};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tantivy::{
    DocAddress, Index, IndexWriter, ReloadPolicy, Searcher, TantivyDocument, Term,
    collector::DocSetCollector,
    query::TermQuery,
    schema::{
        FAST, Field, INDEXED, IndexRecordOption, OwnedValue, STORED, STRING, Schema, TEXT,
        Value as _,
    },
};

#[path = "writer.rs"]
mod writer;
pub use writer::{SpanInbox, TraceQueue, TraceQueueError, TraceWriter};

#[path = "floor.rs"]
pub mod floor;

/// The directory under the data directory the trace indexes live in.
pub const DIR: &str = "traces";

/// Where the trace indexes of the data directory `data` live.
pub fn dir(data: &Path) -> PathBuf {
    data.join(DIR)
}

/// Days the writer keeps open, half the log writer's 3: keyed by its end, a
/// span lands in today's index, or yesterday's just after midnight.
pub const MAX_OPEN_DAYS: usize = 2;
/// The indexing heap of each open day, half the log writer's.
pub const WRITER_HEAP: usize = 32_000_000;
/// Spans the trace queue holds at most, beside [`QUEUE_BYTES`].
pub const QUEUE_SPANS: usize = 20_000;
/// The heap the spans in the trace queue may hold, by
/// [`super::Batch::heap`].
pub const QUEUE_BYTES: usize = 32 * 1024 * 1024;
const COMMIT_EVERY: Duration = Duration::from_secs(1);
const COMMIT_AT_SPANS: usize = 100_000;
/// The heap of the spans that may wait in Tantivy's channels, by
/// [`super::heap`], at which the writer commits before the next span.
/// Tantivy's `IndexWriter` holds up to [`PIPELINE`] documents in a channel
/// before its indexing thread, whatever they weigh, and a commit is the one
/// call that waits for that channel to empty. Without this, 2 open days of
/// spans of 64 KiB of attributes held about 1.1 GB there (measured in
/// "Memory" under "Traces" in docs/design.md).
pub const COMMIT_AT_HEAP: usize = 32 * 1024 * 1024;
/// Documents Tantivy 0.27's `IndexWriter` holds in its channel at most
/// (`PIPELINE_MAX_SIZE_IN_DOCS`, which it does not let a caller set).
const PIPELINE: usize = 10_000;
const IDLE_CLOSE: Duration = Duration::from_secs(600);

#[derive(Clone, Copy)]
struct Fields {
    project: Field,
    end: Field,
    dur: Field,
    trace_id: Field,
    span_id: Field,
    parent: Field,
    service: Field,
    name: Field,
    op: Field,
    kind: Field,
    status: Field,
    segment: Field,
    attributes: Field,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let f = Fields {
        project: b.add_u64_field("project", INDEXED | FAST | STORED),
        end: b.add_i64_field("end", INDEXED | FAST | STORED),
        dur: b.add_u64_field("dur", INDEXED | FAST | STORED),
        trace_id: b.add_text_field("trace_id", STRING | STORED),
        span_id: b.add_text_field("span_id", STRING | STORED),
        parent: b.add_text_field("parent", STORED),
        service: b.add_text_field("service", STRING | FAST | STORED),
        name: b.add_text_field("name", STRING | FAST | STORED),
        op: b.add_text_field("op", STRING | FAST | STORED),
        kind: b.add_u64_field("kind", INDEXED | FAST | STORED),
        status: b.add_u64_field("status", INDEXED | FAST | STORED),
        segment: b.add_u64_field("segment", INDEXED | FAST),
        attributes: b.add_json_field("attributes", TEXT | STORED),
    };
    (b.build(), f)
}

fn document(f: &Fields, span: Span) -> TantivyDocument {
    let mut d = TantivyDocument::default();
    d.add_u64(f.project, span.project_id.cast_unsigned());
    d.add_i64(f.end, span.end);
    d.add_u64(f.dur, span.duration);
    d.add_text(f.trace_id, hex(&span.trace_id));
    d.add_text(f.span_id, hex(&span.span_id));
    if let Some(parent) = span.parent_span_id {
        d.add_text(f.parent, hex(&parent));
    }
    if let Some(service) = &span.service {
        d.add_text(f.service, service);
    }
    d.add_text(f.name, &span.name);
    if let Some(op) = &span.op {
        d.add_text(f.op, op);
    }
    d.add_u64(f.kind, span.kind as u64);
    d.add_u64(f.status, span.status as u64);
    d.add_u64(f.segment, u64::from(span.segment));
    let mut attributes = BTreeMap::new();
    for (k, v) in span.attributes {
        attributes.entry(k).or_insert_with(|| owned(v));
    }
    // The adapters leave out of a segment's resource the keys it has
    // itself, so the span's own value is kept either way.
    for (k, v) in span.resource.iter().flat_map(|r| r.iter()) {
        if !attributes.contains_key(k) {
            attributes.insert(k.to_owned(), owned(v.clone()));
        }
    }
    d.add_object(f.attributes, attributes);
    d
}

fn owned(v: AttrValue) -> OwnedValue {
    match v {
        AttrValue::Str(s) => OwnedValue::Str(s),
        AttrValue::Int(n) => OwnedValue::I64(n),
        AttrValue::Float(n) => OwnedValue::F64(n),
        AttrValue::Bool(b) => OwnedValue::Bool(b),
        AttrValue::Array(items) => OwnedValue::Array(items.into_iter().map(owned).collect()),
    }
}

struct OpenDay {
    writer: IndexWriter,
    last_write: Instant,
    dirty: bool,
    pipeline: Pipeline,
}

/// The weights of the last [`PIPELINE`] spans handed to a day since its
/// last commit: those that may still wait in Tantivy's channel. Spans of
/// a kilobyte never fill [`COMMIT_AT_HEAP`] this way, so they commit once
/// a second as before; only heavy ones commit sooner.
#[derive(Default)]
struct Pipeline {
    weights: VecDeque<usize>,
    heap: usize,
}

impl Pipeline {
    fn push(&mut self, weight: usize) {
        self.weights.push_back(weight);
        self.heap += weight;
        if self.weights.len() > PIPELINE
            && let Some(old) = self.weights.pop_front()
        {
            self.heap -= old;
        }
    }

    fn clear(&mut self) {
        self.weights.clear();
        self.heap = 0;
    }
}

/// The open days of the trace writer and what it has not committed.
pub(super) struct State {
    root: PathBuf,
    fields: Fields,
    open: HashMap<Date, OpenDay>,
    uncommitted: usize,
}

impl State {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            fields: schema().1,
            open: HashMap::new(),
            uncommitted: 0,
        }
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// The writer of `day`, opened when it is not, closing the day written
    /// least recently when [`MAX_OPEN_DAYS`] are open.
    fn writer(&mut self, day: Date) -> Result<&mut OpenDay> {
        if !self.open.contains_key(&day) {
            if self.open.len() >= MAX_OPEN_DAYS
                && let Some(oldest) = self
                    .open
                    .iter()
                    .min_by_key(|(_, o)| o.last_write)
                    .map(|(d, _)| *d)
            {
                self.close(oldest)?;
            }
            let index = open_day(&self.root, day, schema().0)?;
            let writer = index.writer_with_num_threads(1, WRITER_HEAP)?;
            let open = OpenDay {
                writer,
                last_write: Instant::now(),
                dirty: false,
                pipeline: Pipeline::default(),
            };
            self.open.insert(day, open);
        }
        Ok(self.open.get_mut(&day).expect("inserted above"))
    }

    /// Adds `spans`, each to the day of its end. A day that cannot be
    /// opened, such as a stray in its place, loses its own spans, not those
    /// of the other days.
    pub(super) fn add(&mut self, spans: Vec<Span>) -> Result<()> {
        let fields = self.fields;
        let (mut failed, mut first) = (HashSet::new(), None);
        for span in spans {
            let day = day_of(span.end);
            if failed.contains(&day) {
                continue;
            }
            let waiting: usize = self.open.values().map(|o| o.pipeline.heap).sum();
            if waiting >= COMMIT_AT_HEAP
                && let Err(e) = self.commit()
            {
                first.get_or_insert(e);
            }
            let weight = super::heap(&span);
            let open = match self.writer(day) {
                Ok(open) => open,
                Err(e) => {
                    failed.insert(day);
                    first.get_or_insert(e);
                    continue;
                }
            };
            if let Err(e) = open.writer.add_document(document(&fields, span)) {
                self.open.remove(&day);
                return Err(e.into());
            }
            open.last_write = Instant::now();
            open.dirty = true;
            open.pipeline.push(weight);
            self.uncommitted += 1;
        }
        if self.uncommitted >= COMMIT_AT_SPANS {
            self.commit()?;
        }
        first.map_or(Ok(()), Err)
    }

    pub(super) fn commit(&mut self) -> Result<()> {
        let mut failed = Vec::new();
        for (day, open) in self.open.iter_mut().filter(|(_, o)| o.dirty) {
            match open.writer.commit() {
                Ok(_) => {
                    open.dirty = false;
                    open.pipeline.clear();
                }
                Err(e) => failed.push((*day, e)),
            }
        }
        self.uncommitted = 0;
        // A failed commit leaves tantivy's IndexWriter without indexing
        // workers, so the next add_document would block forever. The day
        // opens again on its next span.
        let mut first = None;
        for (day, e) in failed {
            self.open.remove(&day);
            first.get_or_insert(e);
        }
        first.map_or(Ok(()), |e| Err(e.into()))
    }

    fn close(&mut self, day: Date) -> Result<()> {
        let Some(mut open) = self.open.remove(&day) else {
            return Ok(());
        };
        open.writer.commit()?;
        open.writer.wait_merging_threads()?;
        Ok(())
    }

    pub(super) fn close_idle(&mut self) -> Result<()> {
        let idle: Vec<_> = self
            .open
            .iter()
            .filter(|(_, o)| o.last_write.elapsed() >= IDLE_CLOSE)
            .map(|(d, _)| *d)
            .collect();
        self.close_each(idle)
    }

    /// Closes every open day, whatever fails on the way.
    pub(super) fn close_all(&mut self) -> Result<()> {
        let days = self.open.keys().copied().collect();
        self.close_each(days)
    }

    fn close_each(&mut self, mut days: Vec<Date>) -> Result<()> {
        days.sort_unstable();
        let mut first = None;
        for day in days {
            if let Err(e) = self.close(day) {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }

    #[cfg(test)]
    fn open_days(&self) -> Vec<Date> {
        let mut days: Vec<_> = self.open.keys().copied().collect();
        days.sort_unstable();
        days
    }
}

/// A span as a day index holds it. Its resource attributes are among its
/// attributes, as `resource.<k>`, and its source is not kept.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSpan {
    pub project_id: i64,
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub end: i64,
    pub duration: u64,
    pub name: String,
    pub op: Option<String>,
    pub service: Option<String>,
    pub kind: SpanKind,
    pub status: SpanStatus,
    pub segment: bool,
    pub attributes: Map<String, Value>,
}

/// The spans of `trace` the index of `day` under `root` holds, by end and
/// then span id. None of them when the day has no index.
pub fn read_trace(root: &Path, day: Date, trace: [u8; 16]) -> Result<Vec<StoredSpan>> {
    let dir = root.join(day.to_string());
    if !dir.join("meta.json").exists() {
        return Ok(Vec::new());
    }
    let index = Index::open_in_dir(&dir).with_context(|| format!("open {}", dir.display()))?;
    let searcher = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .map(|r: tantivy::IndexReader| r.searcher())?;
    let f = schema().1;
    let term = Term::from_field_text(f.trace_id, &hex(&trace));
    let query = TermQuery::new(term, IndexRecordOption::Basic);
    let mut spans = searcher
        .search(&query, &DocSetCollector)?
        .into_iter()
        .map(|at| stored(&searcher, &f, at))
        .collect::<Result<Vec<_>>>()?;
    spans.sort_by_key(|s| (s.end, s.span_id));
    Ok(spans)
}

fn stored(searcher: &Searcher, f: &Fields, at: DocAddress) -> Result<StoredSpan> {
    let doc: TantivyDocument = searcher.doc(at)?;
    let first = |field: Field| doc.get_first(field);
    let uint = |field: Field| first(field).and_then(|v| v.as_u64()).unwrap_or(0);
    let code = |field: Field| i32::try_from(uint(field)).unwrap_or(0);
    let string = |field: Field| first(field).and_then(|v| v.as_str().map(str::to_owned));
    let id = |field: Field| string(field).and_then(|s| super::span_id(&s));
    let segment = searcher
        .segment_reader(at.segment_ord)
        .fast_fields()
        .u64("segment")?
        .first(at.doc_id)
        .unwrap_or(0);
    let attributes = match first(f.attributes).map(|v| OwnedValue::from(v.as_value())) {
        Some(o @ OwnedValue::Object(_)) => match serde_json::to_value(&o)? {
            Value::Object(m) => m,
            _ => Map::new(),
        },
        _ => Map::new(),
    };
    Ok(StoredSpan {
        project_id: uint(f.project).cast_signed(),
        trace_id: string(f.trace_id)
            .and_then(|s| super::trace_id(&s))
            .context("a stored span without a trace id")?,
        span_id: id(f.span_id).context("a stored span without a span id")?,
        parent_span_id: id(f.parent),
        end: first(f.end).and_then(|v| v.as_i64()).unwrap_or(0),
        duration: uint(f.dur),
        name: string(f.name).unwrap_or_default(),
        op: string(f.op),
        service: string(f.service),
        kind: SpanKind::from_otlp(code(f.kind)),
        status: SpanStatus::from_otlp(code(f.status)),
        segment: segment == 1,
        attributes,
    })
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
