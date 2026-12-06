use super::{LogLevel, LogRecord, LogSource, ORIGINAL_TIMESTAMP, patterns};
use crate::time::{DAY_NS, day_of};
use anyhow::{Context as _, Result, anyhow};
use jiff::civil::Date;
use serde::Serialize;
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    ops::Bound,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tantivy::{
    Index, IndexSettings, IndexWriter, TantivyDocument, Term,
    query::{BooleanQuery, EmptyQuery, Occur, Query, QueryParser, RangeQuery, TermQuery},
    schema::{FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TEXT},
    store::{Compressor, ZstdCompressor},
    tokenizer::TokenizerManager,
};

const MAX_OPEN_DAYS: usize = 3;
const COMMIT_EVERY: Duration = Duration::from_secs(1);
const COMMIT_AT_DOCS: usize = 100_000;
const IDLE_CLOSE: Duration = Duration::from_secs(600);
/// How often the log writer reads the retention settings and deletes what
/// expired, so a new setting holds within a minute.
pub(crate) const RETENTION_EVERY: Duration = Duration::from_secs(60);
/// How soon the log writer tries again after a pass failed, doubled after
/// each failure up to [`RETENTION_EVERY`]. Until the settings are read,
/// logs are timed by the server default.
pub(crate) const RETENTION_RETRY: Duration = Duration::from_secs(5);
/// How long one retention pass may spend deleting before it lets writes in.
pub(crate) const RETENTION_BUDGET: Duration = Duration::from_secs(1);
const WRITER_HEAP: usize = 64_000_000;
/// The heap of the logs that may wait in Tantivy's channels, by
/// [`crate::heap::of_record`], at which the writer commits before the next
/// log: as much as the queue holds. Each open day's `IndexWriter` holds up
/// to [`crate::pipeline::DOCS`] documents before its indexing thread,
/// whatever they weigh, so 3 days of logs of 64 KiB could hold about 1.9 GB
/// there. Logs of a few kilobytes never reach it and commit once a second.
const COMMIT_AT_HEAP: usize = QUEUE_BYTES;
pub const QUEUE_ROWS: usize = 50_000;
pub const QUEUE_BYTES: usize = 128 * 1024 * 1024;
/// 100 years. A longer window would overflow the nanosecond cutoff.
pub const MAX_RETENTION_DAYS: u32 = crate::retention::MAX_DAYS;

#[derive(Clone, Copy)]
struct Fields {
    project: Field,
    ts: Field,
    observed: Field,
    level: Field,
    source: Field,
    service: Field,
    trace_id: Field,
    span_id: Field,
    message: Field,
    attributes: Field,
    /// Every string and number in `attributes`, at any depth, so a bare word
    /// finds a value without naming its path. Not stored. Days written before
    /// it existed lack it.
    values: Field,
}

fn schema() -> (Schema, Fields) {
    variant(true, true)
}

/// The schema of a day index with or without `values` and `pattern`, as
/// older days lack them. Without `values`, [`Fields::values`] names no
/// field of it.
fn variant(values: bool, pattern: bool) -> (Schema, Fields) {
    let mut b = Schema::builder();
    let f = Fields {
        project: b.add_u64_field("project", INDEXED | FAST | STORED),
        ts: b.add_i64_field("ts", INDEXED | FAST | STORED),
        observed: b.add_i64_field("observed", STORED),
        level: b.add_u64_field("level", INDEXED | FAST | STORED),
        source: b.add_u64_field("source", STORED),
        service: b.add_text_field("service", STRING | STORED),
        trace_id: b.add_text_field("trace_id", STRING | STORED),
        span_id: b.add_text_field("span_id", STRING | STORED),
        message: b.add_text_field("message", TEXT | STORED),
        attributes: b.add_json_field("attributes", TEXT | STORED),
        values: if values {
            b.add_text_field("values", TEXT)
        } else {
            Field::from_field_id(10)
        },
    };
    // The id of the record's pattern, [`patterns::OTHER`] past the bound.
    // Days written before it existed lack it, so it is looked up by name in
    // each day: see [`pattern_field`].
    if values && pattern {
        b.add_u64_field("pattern", INDEXED | STORED);
    }
    (b.build(), f)
}

/// Whether a day index has [`Fields::values`].
fn has_values(index: &Index) -> bool {
    index.schema().get_field("values").is_ok()
}

/// The `pattern` field as the day index numbers it, if it has the field.
fn pattern_field(index: &Index) -> Option<Field> {
    index.schema().get_field("pattern").ok()
}

/// The day `name` is the directory of: `YYYY-MM-DD`, the one name of each
/// date. jiff also reads `+002026-01-05`, and prints a year past 9999 or
/// before 0 with six digits, so a day has exactly 10 characters.
pub(crate) fn parse_day(name: &str) -> Option<Date> {
    let day: Date = name.parse().ok()?;
    (name.len() == 10 && day.to_string() == name).then_some(day)
}

/// The index of `day` under `root`, created with `schema` when there is
/// none. The log and trace writers both keep their days this way.
pub(crate) fn open_day(root: &Path, day: Date, schema: Schema) -> Result<Index> {
    let dir = root.join(day.to_string());
    // A stray in the day's place fails the write rather than take its rows.
    if day_dirs::real_dir(&dir)? && dir.join("meta.json").exists() {
        return Ok(Index::open_in_dir(&dir)?);
    }
    std::fs::create_dir_all(&dir)?;
    Ok(Index::builder()
        .schema(schema)
        .settings(IndexSettings {
            docstore_compression: Compressor::Zstd(ZstdCompressor::default()),
            ..Default::default()
        })
        .create_in_dir(&dir)?)
}

fn document(
    f: &Fields,
    r: LogRecord,
    values: bool,
    pattern: Option<(Field, u64)>,
) -> TantivyDocument {
    let mut d = TantivyDocument::default();
    d.add_u64(f.project, r.project_id.cast_unsigned());
    d.add_i64(f.ts, r.timestamp);
    d.add_i64(f.observed, r.observed_at);
    d.add_u64(f.level, r.level as u64);
    d.add_u64(f.source, r.source.code());
    if let Some((field, id)) = pattern {
        d.add_u64(field, id);
    }
    if let Some(s) = r.service {
        d.add_text(f.service, s);
    }
    if let Some(s) = r.trace_id {
        d.add_text(f.trace_id, s);
    }
    if let Some(s) = r.span_id {
        d.add_text(f.span_id, s);
    }
    d.add_text(f.message, r.message);
    if values {
        add_values(&mut d, f.values, &r.attributes);
    }
    d.add_object(
        f.attributes,
        r.attributes
            .into_iter()
            .map(|(k, v)| (k, v.into()))
            .collect(),
    );
    d
}

/// Adds each string and number in `attributes` to `field`. A stack and not
/// recursion, because attributes nest as deep as the ingest allows.
fn add_values(d: &mut TantivyDocument, field: Field, attributes: &Map<String, Value>) {
    let mut stack: Vec<&Value> = attributes.values().collect();
    while let Some(v) = stack.pop() {
        match v {
            Value::String(s) => d.add_text(field, s),
            Value::Number(n) => d.add_text(field, n.to_string()),
            Value::Array(a) => stack.extend(a),
            Value::Object(m) => stack.extend(m.values()),
            Value::Bool(_) | Value::Null => {}
        }
    }
}

struct OpenDay {
    writer: IndexWriter,
    values: bool,
    /// The day's own `pattern` field, `None` in a day written before it.
    pattern: Option<Field>,
    last_write: Instant,
    dirty: bool,
    pipeline: crate::pipeline::Pipeline,
}

pub(super) struct State {
    root: PathBuf,
    fields: Fields,
    policy: retention::Policy,
    overrides: Overrides,
    /// What retention last deleted from each day.
    swept: HashMap<Date, retention::Cut>,
    /// The cut each day was last marked with by this server.
    marked: HashMap<Date, retention::Cut>,
    /// Cuts of counters that failed after the logs they count were
    /// deleted, tried again on every pass until they hold.
    uncut: HashMap<Date, Vec<retention::Cut>>,
    /// The strays retention has reported, so each is reported once.
    strays: HashSet<String>,
    open: HashMap<Date, OpenDay>,
    uncommitted: usize,
    /// [`COMMIT_AT_HEAP`], lower in tests.
    commit_at_heap: usize,
    tallies: Arc<Mutex<tally::Days>>,
    /// Counts of `log_days` per day and project until their commit holds.
    pending: HashMap<Date, HashMap<i64, crate::usage::Count>>,
    log_days: LogDays,
    /// Whether the log directory was listed for [`log_days::Mark::Absent`].
    listed: bool,
    /// Whether a record not of Davy's own was added since the last commit.
    foreign: bool,
    /// The drop rules in force, see src/drops.rs.
    drops: crate::drops::Live,
    judge: crate::drops::Judge,
    cold: cold::Cold,
}

impl State {
    pub(super) fn new(root: PathBuf, retention_days: u32, overrides: Overrides) -> Self {
        let tallies = tally::register(&root);
        let drops = crate::drops::Live::default();
        Self {
            judge: crate::drops::Judge::new(drops.clone()),
            drops,
            root,
            tallies,
            fields: schema().1,
            policy: retention::Policy::new(retention_days, HashMap::new()),
            overrides,
            swept: HashMap::new(),
            marked: HashMap::new(),
            uncut: HashMap::new(),
            strays: HashSet::new(),
            open: HashMap::new(),
            uncommitted: 0,
            commit_at_heap: COMMIT_AT_HEAP,
            pending: HashMap::new(),
            log_days: LogDays::new(crate::time::now_ms()),
            listed: false,
            foreign: false,
            cold: cold::Cold::new(None),
        }
    }

    /// Whether the next commit holds a record not of Davy's own, so its
    /// failure loses more than Davy's own lines.
    pub(super) fn foreign(&self) -> bool {
        self.foreign
    }

    fn settle(&self, r: &mut LogRecord) {
        let days = self.policy.days(r.project_id.cast_unsigned());
        let oldest = r.observed_at - DAY_NS * i64::from(days);
        if r.timestamp < oldest || r.timestamp > r.observed_at + DAY_NS {
            r.attributes
                .insert(ORIGINAL_TIMESTAMP.into(), r.timestamp.into());
            r.timestamp = r.observed_at;
        }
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
            .with_context(|| format!("close the log day {oldest}"))
    }

    fn writer(&mut self, day: Date) -> Result<&mut OpenDay> {
        if !self.open.contains_key(&day) {
            self.room(day)?;
            // A log for a day turning cold keeps it hot, and one for a
            // day a failure left half cold goes into a new hot day.
            self.unseal(day)?;
            let index = open_day(&self.root, day, schema().0)?;
            let values = has_values(&index);
            let pattern = pattern_field(&index);
            let writer = index.writer_with_num_threads(1, WRITER_HEAP)?;
            self.open.insert(
                day,
                OpenDay {
                    writer,
                    values,
                    pattern,
                    last_write: Instant::now(),
                    dirty: false,
                    pipeline: crate::pipeline::Pipeline::default(),
                },
            );
        }
        Ok(self.open.get_mut(&day).expect("inserted above"))
    }

    /// Adds `batch`, judged in the order it came, as the drop rules count
    /// it, and written day by day, so a batch opens each of its days once.
    /// A day that fails loses its own logs, not those of the other days.
    pub(super) fn add(&mut self, batch: Vec<LogRecord>) -> Result<()> {
        self.judge.refresh();
        let mut kept = Vec::with_capacity(batch.len());
        for mut r in batch {
            self.settle(&mut r);
            // A dropped line is counted for its rule and nowhere else: not
            // stored, so not in `log_days` or the pattern counters.
            let mut seen = crate::drops::Seen::default();
            if self.judge.keep(&r, &mut seen) {
                kept.push((r, seen));
            }
        }
        self.log_days.add_drops(self.judge.take());
        let open = &self.open;
        let days = crate::pipeline::by_day(
            kept,
            |(r, _)| day_of(r.timestamp),
            |d| open.contains_key(&d),
        );
        let mut first = None;
        for (day, logs) in days {
            self.add_day(day, logs, &mut first);
        }
        if self.uncommitted >= COMMIT_AT_DOCS
            && let Err(e) = self.commit()
        {
            first.get_or_insert(e);
        }
        first.map_or(Ok(()), Err)
    }

    /// Adds the logs of `day`, keeping the first error in `first`.
    fn add_day(
        &mut self,
        day: Date,
        logs: Vec<(LogRecord, crate::drops::Seen)>,
        first: &mut Option<anyhow::Error>,
    ) {
        // `settle` judges a log by when it was observed, so one that waited
        // in the queue can land in a day retention has gone through
        // already. The next pass checks the day again. A failed cut of its
        // counters is not tried again, as it would take the counts of this
        // log too.
        self.swept.remove(&day);
        self.uncut.remove(&day);
        if let Err(e) = self.room(day) {
            first.get_or_insert(e);
        }
        let fields = self.fields;
        for (r, mut seen) in logs {
            let waiting: usize = self.open.values().map(|o| o.pipeline.heap()).sum();
            if waiting >= self.commit_at_heap
                && let Err(e) = self.commit()
            {
                first.get_or_insert(e);
            }
            // Counted once the day is open, so a day that fails to open,
            // such as a stray in its place, counts nothing. A day index
            // created before patterns has no field to stamp, so its records
            // are not counted by pattern: a report would list ids that find
            // none of them. `log_days` counts them all.
            let stamp = match self.writer(day) {
                Ok(open) => open.pattern,
                Err(e) => {
                    first.get_or_insert(e);
                    return;
                }
            };
            let (bytes, weight) = (seen.bytes(&r), crate::heap::of_record(&r));
            let source = r.source;
            self.count_stored(day, r.project_id, bytes);
            let id = stamp.map(|field| (field, self.tally(day, &r, bytes, seen.take_pattern())));
            let open = self.open.get_mut(&day).expect("opened above");
            if let Err(e) = open
                .writer
                .add_document(document(&fields, r, open.values, id))
            {
                self.discard(day);
                first.get_or_insert(e.into());
                return;
            }
            open.last_write = Instant::now();
            open.dirty = true;
            open.pipeline.push(weight);
            self.uncommitted += 1;
            self.foreign |= source != LogSource::Davy;
        }
    }

    pub(super) fn commit(&mut self) -> Result<()> {
        let (mut committed, mut failed) = (Vec::new(), Vec::new());
        for (day, open) in self.open.iter_mut().filter(|(_, o)| o.dirty) {
            match open.writer.commit() {
                Ok(_) => {
                    open.dirty = false;
                    open.pipeline.clear();
                    committed.push(*day);
                }
                Err(e) => failed.push((*day, e)),
            }
        }
        for day in committed {
            self.settled(day);
        }
        self.uncommitted = 0;
        self.foreign = false;
        let mut first = None;
        for (day, e) in failed {
            self.discard(day);
            first.get_or_insert(e);
        }
        first.map_or(Ok(()), |e| Err(e.into()))
    }

    // A failed commit leaves tantivy's IndexWriter without indexing workers, so the
    // next add_document would block forever. Drop it and reopen on the next write.
    fn discard(&mut self, day: Date) {
        self.open.remove(&day);
        self.lost(day);
    }

    fn close(&mut self, day: Date) -> Result<()> {
        let Some(mut open) = self.open.remove(&day) else {
            self.close_tally(day);
            return Ok(());
        };
        let committed = open.writer.commit();
        if committed.is_ok() {
            self.settled(day);
        } else {
            self.lost(day);
        }
        self.close_tally(day);
        committed?;
        open.writer.wait_merging_threads()?;
        Ok(())
    }

    fn close_idle(&mut self) -> Result<()> {
        let idle: Vec<_> = self
            .open
            .iter()
            .filter(|(_, o)| o.last_write.elapsed() >= IDLE_CLOSE)
            .map(|(d, _)| *d)
            .collect();
        self.close_each(idle)
    }

    /// Closes each of `days`, whatever fails on the way, and returns the
    /// first error.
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

    /// Closes every open day and writes the counters of every day, those
    /// of a day whose writer a failed commit dropped too, whatever fails on
    /// the way.
    pub(super) fn close_all(&mut self) -> Result<()> {
        let stopped = self.stop_cold();
        let days: Vec<_> = self.open.keys().copied().collect();
        let closed = self.close_each(days);
        let held: Vec<Date> = self.tallies.lock().map_or_else(
            |poisoned| poisoned.into_inner().keys().copied().collect(),
            |held| held.keys().copied().collect(),
        );
        for day in held {
            self.write_tally(day);
        }
        closed.and(stopped)
    }
}

#[derive(Debug, Clone)]
pub struct LogQuery {
    pub project: Option<i64>,
    pub since: i64,
    pub until: i64,
    pub min_level: Option<LogLevel>,
    pub text: Option<String>,
    /// Only logs of this pattern, see [`patterns::of`].
    pub pattern: Option<u64>,
    pub limit: usize,
    /// The newest hits at exactly `until` to pass over without reading them,
    /// at most: those an earlier page showed.
    pub skip: usize,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct LogHit {
    pub timestamp: String,
    pub timestamp_ns: i64,
    pub project_id: i64,
    pub source: LogSource,
    pub level: LogLevel,
    pub service: Option<String>,
    pub message: String,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    /// As [`patterns::show`] prints it, `None` in a day written before
    /// patterns.
    pub pattern: Option<String>,
    pub attributes: Map<String, Value>,
}

impl Day {
    /// What `q` matches in this day, the limit aside.
    fn matching(&self, f: &Fields, q: &LogQuery) -> Result<BooleanQuery> {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(
            Occur::Must,
            Box::new(RangeQuery::new(
                Bound::Included(Term::from_field_i64(f.ts, q.since)),
                Bound::Included(Term::from_field_i64(f.ts, q.until)),
            )),
        )];
        if let Some(p) = q.project {
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_u64(f.project, p.cast_unsigned()),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        if let Some(level) = q.min_level {
            clauses.push((
                Occur::Must,
                Box::new(RangeQuery::new(
                    Bound::Included(Term::from_field_u64(f.level, level as u64)),
                    Bound::Unbounded,
                )),
            ));
        }
        if let Some(id) = q.pattern {
            clauses.push(if let Some(field) = pattern_field(&self.index) {
                let term = Term::from_field_u64(field, id);
                (
                    Occur::Must,
                    Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                )
            } else {
                (Occur::Must, Box::new(EmptyQuery))
            });
        }
        if let Some(text) = q.text.as_deref().filter(|t| !t.trim().is_empty()) {
            let words = if has_values(&self.index) {
                f.values
            } else {
                f.attributes
            };
            let parser = QueryParser::for_index(&self.index, vec![f.message, words]);
            let parsed =
                parse_text(&parser, text).map_err(|e| anyhow!("invalid query {text:?}: {e}"))?;
            clauses.push((Occur::Must, parsed));
        }
        Ok(BooleanQuery::new(clauses))
    }
}

/// Why `text` is not a query `search` takes, if it is not.
pub fn check_text(text: &str) -> Result<(), String> {
    let (schema, f) = schema();
    let parser = QueryParser::new(
        schema,
        vec![f.message, f.values],
        TokenizerManager::default(),
    );
    parse_text(&parser, text)
        .map(drop)
        .map_err(|e| e.to_string())
}

#[path = "text_query.rs"]
pub(crate) mod text_query;
pub use text_query::check_limits;
use text_query::parse_text;

#[path = "hit.rs"]
mod hit;

#[path = "search.rs"]
mod search;
use cold::parts::retrying;
#[cfg(test)]
pub use search::search_all;
pub use search::{Found, search, search_for};

#[path = "cold.rs"]
pub mod cold;

#[path = "log_writer.rs"]
mod log_writer;
pub use log_writer::LogWriter;

#[path = "days.rs"]
mod days;

#[path = "day_dirs.rs"]
pub(crate) mod day_dirs;
pub use day_dirs::{Stray, strays};

#[path = "retention.rs"]
pub(crate) mod retention;
use days::Day;
pub use retention::{Overrides, no_overrides};

#[path = "histogram.rs"]
mod histogram;
#[cfg(test)]
pub use histogram::histogram_all;
pub use histogram::{Histogram, LogCounts, MAX_BUCKETS, histogram, histogram_for};

#[path = "aggregate.rs"]
pub mod aggregate;
pub use aggregate::{GroupBy, Grouped, GroupedCounts, Grouping, group};

pub use crate::queue::{Held, QueueError};
/// The queue between log ingest and the log writer.
pub type LogQueue = crate::queue::Queue<Vec<LogRecord>>;
pub type LogInbox = crate::queue::Inbox<Vec<LogRecord>>;

#[path = "tally.rs"]
mod tally;
pub(crate) use tally::raw_bytes;

#[path = "log_days.rs"]
pub mod log_days;
pub use log_days::LogDays;

#[path = "pattern_report.rs"]
mod pattern_report;
pub use pattern_report::{
    Examples, MAX_EXAMPLES, MAX_MERGED, MAX_PATTERN_ROWS, MAX_REPORT_DAYS, PatternQuery,
    PatternReport, PatternRow, top_patterns,
};

#[cfg(test)]
#[path = "values_tests.rs"]
mod values_tests;

#[cfg(test)]
#[path = "text_query_tests.rs"]
mod text_query_tests;

#[cfg(test)]
#[path = "by_day_tests.rs"]
mod by_day_tests;
