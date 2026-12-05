//! The trace store: one Tantivy index per UTC day of a span's end, under
//! `data/traces/YYYY-MM-DD/`, written by the trace writer thread
//! ([`TraceWriter`]). See "Storage" under "Traces" in docs/design.md.

use super::{AttrValue, Span, SpanKind, SpanStatus, hex};
use crate::{
    logs::store::{
        LogDays,
        cold::parts::{Parts, retrying},
        open_day,
    },
    pipeline::{Pipeline, by_day},
    time::day_of,
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tantivy::{
    DocAddress, Index, IndexWriter, ReloadPolicy, Searcher, TantivyDocument, Term,
    collector::DocSetCollector,
    query::{BooleanQuery, Query, TermQuery},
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

#[path = "retention.rs"]
mod retention;
pub use retention::Retention;

#[path = "cold.rs"]
pub mod cold;

/// The directory under the data directory the trace indexes live in.
pub const DIR: &str = "traces";

/// Where the trace indexes of the data directory `data` live.
pub fn dir(data: &Path) -> PathBuf {
    data.join(DIR)
}

/// The directory in the trace directory `root` that
/// [`crate::retention::TraceLock`] locks across processes. Not `root`
/// itself, which the trace writer holds shared for backups (see
/// `src/backup/pause.rs`): the cut would wait for its own writer. The
/// trace writer makes it when `root` is there; a dot keeps it out of the
/// days and of backups.
pub fn lock_dir(root: &Path) -> PathBuf {
    root.join(".retention")
}

/// Days the writer keeps open, half the log writer's 3: keyed by its end, a
/// span lands in today's index, or yesterday's just after midnight.
pub const MAX_OPEN_DAYS: usize = 2;
/// The indexing heap of each open day, half the log writer's.
pub const WRITER_HEAP: usize = 32_000_000;
/// Spans the trace queue holds at most, beside [`QUEUE_BYTES`].
pub const QUEUE_SPANS: usize = 20_000;
/// The heap the spans in the trace queue may hold, by
/// [`super::Batch::heap`]: the span budget's 64 MiB, so a batch parsed
/// within the budget is one the queue can take once it is empty.
pub const QUEUE_BYTES: usize = 64 * 1024 * 1024;
const COMMIT_EVERY: Duration = Duration::from_secs(1);
const COMMIT_AT_SPANS: usize = 100_000;
/// The heap of the spans that may wait in Tantivy's channels, by
/// [`weight`], at which the writer commits before the next span. Tantivy's
/// `IndexWriter` holds up to [`crate::pipeline::DOCS`] documents in a
/// channel before its indexing thread, whatever they weigh, and a commit is
/// the one call that waits for that channel to empty. Without this, 2 open
/// days of spans of 64 KiB of attributes held about 1.1 GB there (measured
/// in "Memory" under "Traces" in docs/design.md).
pub const COMMIT_AT_HEAP: usize = 32 * 1024 * 1024;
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

/// What a span's document holds and may wait in Tantivy's channel: the
/// span, and the attributes of its resource, which [`document`] copies
/// into each segment's document while the batch holds them once.
fn weight(span: &Span) -> usize {
    super::heap(span) + span.resource.as_ref().map_or(0, |r| r.heap())
}

fn owned(v: AttrValue) -> OwnedValue {
    match v {
        AttrValue::Str(s) => OwnedValue::Str(s),
        AttrValue::Int(n) => OwnedValue::I64(n),
        // JSON has no NaN or infinity, so the index would read them back as
        // null. They are kept as OTLP JSON writes them.
        AttrValue::Float(n) if n.is_nan() => OwnedValue::Str("NaN".into()),
        AttrValue::Float(n) if n.is_infinite() => {
            OwnedValue::Str(if n > 0.0 { "Infinity" } else { "-Infinity" }.into())
        }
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
    /// What the day stores per project since its last commit, by
    /// [`weight`], for `trace_days` once the commit holds.
    pending: HashMap<i64, crate::usage::Count>,
}

/// The open days of the trace writer and what it has not committed.
pub(super) struct State {
    root: PathBuf,
    fields: Fields,
    open: HashMap<Date, OpenDay>,
    uncommitted: usize,
    /// [`COMMIT_AT_HEAP`], [`COMMIT_AT_SPANS`] and [`IDLE_CLOSE`], lower in
    /// tests.
    commit_at_heap: usize,
    commit_at_spans: usize,
    idle_close: Duration,
    /// The days written to since retention last looked.
    written: HashSet<Date>,
    /// What the commits stored and retention cut, for `trace_days`.
    days: LogDays,
    /// The days turning cold and what a crash left of them.
    cold: cold::Cold,
}

impl State {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            fields: schema().1,
            open: HashMap::new(),
            uncommitted: 0,
            commit_at_heap: COMMIT_AT_HEAP,
            commit_at_spans: COMMIT_AT_SPANS,
            idle_close: IDLE_CLOSE,
            written: HashSet::new(),
            days: LogDays::new(crate::time::now_ms()),
            cold: cold::Cold::new(),
        }
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// Closes the day written least recently when [`MAX_OPEN_DAYS`] are open
    /// and `day` is not one of them. The day closed is out of the open days
    /// whether its close holds or not, so `day` can open either way.
    fn room(&mut self, day: Date) -> Result<()> {
        if self.open.contains_key(&day) || self.open.len() < MAX_OPEN_DAYS {
            return Ok(());
        }
        let Some(oldest) = self
            .open
            .iter()
            .min_by_key(|(_, o)| o.last_write)
            .map(|(d, _)| *d)
        else {
            return Ok(());
        };
        self.close(oldest)
            .with_context(|| format!("close the trace day {oldest}"))
    }

    /// The writer of `day`, opened when it is not.
    fn writer(&mut self, day: Date) -> Result<&mut OpenDay> {
        if !self.open.contains_key(&day) {
            self.room(day)?;
            // A span for a day turning cold keeps it hot, and one for a day
            // a failure left half cold goes into a new hot day.
            self.unseal(day)?;
            let index = open_day(&self.root, day, schema().0)?;
            let writer = index.writer_with_num_threads(1, WRITER_HEAP)?;
            let open = OpenDay {
                writer,
                last_write: Instant::now(),
                dirty: false,
                pipeline: Pipeline::default(),
                pending: HashMap::new(),
            };
            self.open.insert(day, open);
        }
        Ok(self.open.get_mut(&day).expect("inserted above"))
    }

    /// Adds `spans`, each to the day of its end, day by day: the open days
    /// first, then the others oldest first, so a batch opens each of its
    /// days once, however its ends go round them. A day that fails loses
    /// its own spans, not those of the other days.
    pub(super) fn add(&mut self, spans: Vec<Span>) -> Result<()> {
        let open = &self.open;
        let days = by_day(spans, |s| day_of(s.end), |d| open.contains_key(&d));
        let mut first = None;
        for (day, spans) in days {
            self.add_day(day, spans, &mut first);
        }
        if self.uncommitted >= self.commit_at_spans
            && let Err(e) = self.commit()
        {
            first.get_or_insert(e);
        }
        first.map_or(Ok(()), Err)
    }

    /// Adds the spans of `day`, keeping the first error in `first`.
    fn add_day(&mut self, day: Date, spans: Vec<Span>, first: &mut Option<anyhow::Error>) {
        // A day closed to make room is reported, and `day` opens anyway.
        if let Err(e) = self.room(day) {
            first.get_or_insert(e);
        }
        let fields = self.fields;
        self.written.insert(day);
        for span in spans {
            let waiting: usize = self.open.values().map(|o| o.pipeline.heap()).sum();
            if waiting >= self.commit_at_heap
                && let Err(e) = self.commit()
            {
                first.get_or_insert(e);
            }
            let (weight, project) = (weight(&span), span.project_id);
            let open = match self.writer(day) {
                Ok(open) => open,
                Err(e) => {
                    first.get_or_insert(e);
                    return;
                }
            };
            if let Err(e) = open.writer.add_document(document(&fields, span)) {
                // As after a failed commit, the writer may have lost its
                // indexing thread. The day opens again on its next span.
                self.open.remove(&day);
                first.get_or_insert(e.into());
                return;
            }
            open.last_write = Instant::now();
            open.dirty = true;
            open.pipeline.push(weight);
            let count = crate::usage::Count::new(1, weight);
            open.pending.entry(project).or_default().add(count);
            self.uncommitted += 1;
        }
    }

    /// Whether a day holds spans it has not committed.
    pub(super) fn dirty(&self) -> bool {
        self.open.values().any(|o| o.dirty)
    }

    pub(super) fn commit(&mut self) -> Result<()> {
        let mut failed = Vec::new();
        for (day, open) in self.open.iter_mut().filter(|(_, o)| o.dirty) {
            match open.writer.commit() {
                Ok(_) => {
                    open.dirty = false;
                    open.pipeline.clear();
                    settle(&self.days, *day, &mut open.pending);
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
        settle(&self.days, day, &mut open.pending);
        open.writer.wait_merging_threads()?;
        Ok(())
    }

    pub(super) fn close_idle(&mut self) -> Result<()> {
        let idle: Vec<_> = self
            .open
            .iter()
            .filter(|(_, o)| o.last_write.elapsed() >= self.idle_close)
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

/// Hands what `day` stored since its last commit, which held, to
/// `trace_days`.
fn settle(days: &LogDays, day: Date, pending: &mut HashMap<i64, crate::usage::Count>) {
    if !pending.is_empty() {
        days.add(day, std::mem::take(pending));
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

/// The spans of `trace` in `project` that `day` under `root` holds, hot
/// and cold, by end and then span id. None of them when the day has
/// neither. It collects every match: the query step bounds what it reads.
pub fn read_trace(
    root: &Path,
    day: Date,
    project: i64,
    trace: [u8; 16],
) -> Result<Vec<StoredSpan>> {
    retrying(|| {
        let parts = Parts::of(root, day)?;
        let mut spans = if parts.hot {
            hot_trace(root, day, project, trace)?
        } else {
            Vec::new()
        };
        let (cold, _) = cold::read::trace(root, &parts, project.cast_unsigned(), &trace)?;
        spans.extend(cold);
        parts.unchanged(root)?;
        spans.sort_by_key(|s| (s.end, s.span_id));
        Ok(spans)
    })
}

/// The spans of `trace` in `project` the hot index of `day` holds.
fn hot_trace(root: &Path, day: Date, project: i64, trace: [u8; 16]) -> Result<Vec<StoredSpan>> {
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
    let term = |t| Box::new(TermQuery::new(t, IndexRecordOption::Basic)) as Box<dyn Query>;
    let query = BooleanQuery::intersection(vec![
        term(Term::from_field_text(f.trace_id, &hex(&trace))),
        term(Term::from_field_u64(f.project, project.cast_unsigned())),
    ]);
    searcher
        .search(&query, &DocSetCollector)?
        .into_iter()
        .map(|at| stored(&searcher, &f, at))
        .collect()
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

#[cfg(test)]
#[path = "store_day_tests.rs"]
mod day_tests;
