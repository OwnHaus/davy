//! The two frames of a cold span block, decompressed.
//!
//! ```text
//! columns     end*        varint, zigzag of the delta from the one before, the first from 0
//!             duration*   varint nanoseconds
//!             flags*      a byte: kind (bits 0-2), status (bits 3-4), segment (bit 5), has a parent (bit 6)
//!             ids*        trace id (16 bytes), span id (8 bytes)
//!             parent*     8 bytes, for each row with the parent bit only
//!             service*    varint length + 1, 0 for none, then its bytes
//!             op*         the same
//!             name*       varint length, then its bytes
//!             rate*       f64, the rate the span was kept at, in a block with the bit RATES only
//!             release*    as service, the span's release by `traces::tags`, in a block with the bit TAGS only
//!             environment* the same, its environment
//! attributes  per row: varint length, then a JSON object, length 0 for none
//! ```
//!
//! Each column holds every row of the block in order, so like values lie
//! together and compress well, and stats read the columns frame alone.

use super::super::StoredSpan;
use super::format::{
    BlockKind, COLUMNS, ERROR, Header, MAX_BLOCK_ROWS, MAX_FRAME_BYTES, RATES, SEGMENT, TAGS,
};
use crate::logs::store::cold::format::{Reader, put_varint, unzigzag, zigzag};
use crate::traces::{SpanKind, SpanStatus, tags};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::borrow::Cow;

const PARENT: u8 = 1 << 6;
const SEGMENT_FLAG: u8 = 1 << 5;
/// The most a row's columns take besides its strings: two varints, the
/// flags, three ids, five string lengths and the rate.
const ROW_FIXED: usize = 10 + 10 + 1 + 16 + 8 + 8 + 5 * 10 + 8;

/// The rows of a block of one kind, as they are added.
#[derive(Default)]
pub(crate) struct Builder {
    rows: u32,
    prev: i64,
    min_end: i64,
    max_end: i64,
    max_duration: u64,
    bits: u8,
    ends: Vec<u8>,
    durations: Vec<u8>,
    flags: Vec<u8>,
    ids: Vec<u8>,
    parents: Vec<u8>,
    services: Vec<u8>,
    ops: Vec<u8>,
    names: Vec<u8>,
    rates: Vec<u8>,
    releases: Vec<u8>,
    environments: Vec<u8>,
    attributes: Vec<u8>,
    pub(crate) trace_ids: Vec<[u8; 16]>,
}

impl Builder {
    pub(crate) fn rows(&self) -> u32 {
        self.rows
    }

    fn columns_raw(&self) -> usize {
        [
            &self.ends,
            &self.durations,
            &self.flags,
            &self.ids,
            &self.parents,
            &self.services,
            &self.ops,
            &self.names,
            &self.rates,
            &self.releases,
            &self.environments,
        ]
        .iter()
        .map(|c| c.len())
        .sum()
    }

    /// The size of both frames decompressed.
    pub(crate) fn raw(&self) -> usize {
        self.columns_raw() + self.attributes.len()
    }

    /// Whether a row of `span` with `attributes` of JSON and `tags` fits
    /// beside the rows already in.
    pub(crate) fn fits(&self, span: &StoredSpan, attributes: &[u8], tags: &RowTags<'_>) -> bool {
        let strings = span.name.len()
            + span.op.as_ref().map_or(0, String::len)
            + span.service.as_ref().map_or(0, String::len)
            + tags.len();
        let max = MAX_FRAME_BYTES as usize;
        self.rows < MAX_BLOCK_ROWS
            && self.columns_raw() + ROW_FIXED + strings <= max
            && self.attributes.len() + 10 + attributes.len() <= max
    }

    /// Adds a row; `attributes` is its attributes as JSON, empty for none,
    /// and `tags` its release and environment.
    pub(crate) fn push(&mut self, span: &StoredSpan, attributes: &[u8], tags: &RowTags<'_>) {
        if self.rows == 0 {
            (self.min_end, self.max_end) = (span.end, span.end);
        }
        put_varint(&mut self.ends, zigzag(span.end.wrapping_sub(self.prev)));
        self.prev = span.end;
        self.min_end = self.min_end.min(span.end);
        self.max_end = self.max_end.max(span.end);
        put_varint(&mut self.durations, span.duration);
        self.max_duration = self.max_duration.max(span.duration);
        self.flags.push(flags(span));
        self.bits |= bits(span) | COLUMNS;
        self.ids.extend_from_slice(&span.trace_id);
        self.ids.extend_from_slice(&span.span_id);
        if let Some(p) = span.parent_span_id {
            self.parents.extend_from_slice(&p);
        }
        put_text(&mut self.services, span.service.as_deref());
        put_text(&mut self.ops, span.op.as_deref());
        put_varint(&mut self.names, span.name.len() as u64);
        self.names.extend_from_slice(span.name.as_bytes());
        self.rates.extend_from_slice(&span.kept_at().to_le_bytes());
        put_text(&mut self.releases, tags.release.as_deref());
        put_text(&mut self.environments, tags.environment.as_deref());
        put_varint(&mut self.attributes, attributes.len() as u64);
        self.attributes.extend_from_slice(attributes);
        self.trace_ids.push(span.trace_id);
        self.rows += 1;
    }

    /// The header without its frame sizes, the columns frame and the
    /// attributes frame, and the builder emptied.
    pub(crate) fn take(&mut self, kind: BlockKind) -> (Header, Vec<u8>, Vec<u8>) {
        let b = std::mem::take(self);
        let header = Header {
            kind,
            rows: b.rows,
            columns_raw: 0,
            columns_len: 0,
            attributes_raw: 0,
            min_end: b.min_end,
            max_end: b.max_end,
            max_duration: b.max_duration,
            bits: b.bits,
        };
        let mut columns = Vec::with_capacity(b.columns_raw());
        for c in [
            b.ends,
            b.durations,
            b.flags,
            b.ids,
            b.parents,
            b.services,
            b.ops,
            b.names,
            b.rates,
            b.releases,
            b.environments,
        ] {
            columns.extend_from_slice(&c);
        }
        (header, columns, b.attributes)
    }
}

/// A row's release and environment by [`tags`], read once for
/// [`Builder::fits`] and [`Builder::push`].
pub(crate) struct RowTags<'a> {
    release: Option<Cow<'a, str>>,
    environment: Option<Cow<'a, str>>,
}

impl<'a> RowTags<'a> {
    pub(crate) fn of(span: &'a StoredSpan) -> Self {
        Self {
            release: tags::release(&span.attributes),
            environment: tags::environment(&span.attributes),
        }
    }

    /// The bytes of both values.
    fn len(&self) -> usize {
        [&self.release, &self.environment]
            .iter()
            .map(|t| t.as_ref().map_or(0, |t| t.len()))
            .sum()
    }
}

fn flags(span: &StoredSpan) -> u8 {
    let kind = span.kind as u8;
    let status = (span.status as u8) << 3;
    let segment = if span.segment { SEGMENT_FLAG } else { 0 };
    let parent = if span.parent_span_id.is_some() {
        PARENT
    } else {
        0
    };
    kind | status | segment | parent
}

fn bits(span: &StoredSpan) -> u8 {
    let error = if span.status == SpanStatus::Error {
        ERROR
    } else {
        0
    };
    let segment = if span.segment { SEGMENT } else { 0 };
    error | segment
}

fn put_text(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        None => put_varint(out, 0),
        Some(s) => {
            put_varint(out, s.len() as u64 + 1);
            out.extend_from_slice(s.as_bytes());
        }
    }
}

/// The columns frame of a block, decoded.
#[derive(Debug, PartialEq)]
pub(crate) struct Columns {
    pub(crate) ends: Vec<i64>,
    pub(crate) durations: Vec<u64>,
    pub(crate) flags: Vec<u8>,
    pub(crate) trace_ids: Vec<[u8; 16]>,
    pub(crate) span_ids: Vec<[u8; 8]>,
    pub(crate) parents: Vec<Option<[u8; 8]>>,
    pub(crate) services: Vec<Option<String>>,
    pub(crate) ops: Vec<Option<String>>,
    pub(crate) names: Vec<String>,
    /// The rate each span was kept at, none in a block without [`RATES`].
    pub(crate) rates: Option<Vec<f64>>,
    /// Each span's release by [`tags::release`], none in a block without
    /// [`TAGS`].
    pub(crate) releases: Option<Texts>,
    /// Each span's environment by [`tags::environment`], none in a block
    /// without [`TAGS`].
    pub(crate) environments: Option<Texts>,
}

/// A column of one optional string per row, all of them in one buffer,
/// so a block's read makes two allocations for the column, not one per
/// row, and a read that takes no value of it pays no more.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Texts {
    all: String,
    /// Each row's value as its start and end in `all`.
    rows: Vec<Option<(u32, u32)>>,
}

impl Texts {
    /// Row `i`'s value, none when it has none. Only tests read the
    /// columns until queries do.
    #[cfg(test)]
    pub(crate) fn get(&self, i: usize) -> Option<&str> {
        let (start, end) = self.rows[i]?;
        Some(&self.all[start as usize..end as usize])
    }

    /// Every row's value, owned.
    #[cfg(test)]
    pub(crate) fn owned(&self) -> Vec<Option<String>> {
        (0..self.rows.len())
            .map(|i| self.get(i).map(str::to_owned))
            .collect()
    }

    /// Reads a column of `rows` strings as [`put_text`] writes them.
    fn read(r: &mut Reader<'_>, rows: usize) -> Result<Self> {
        let mut t = Self {
            all: String::new(),
            rows: Vec::with_capacity(rows),
        };
        for _ in 0..rows {
            let len = r.varint()?;
            if len == 0 {
                t.rows.push(None);
                continue;
            }
            let bytes = r.take(usize::try_from(len - 1)?)?;
            let text = std::str::from_utf8(bytes).context("a string not UTF-8")?;
            let start = u32::try_from(t.all.len())?;
            t.all.push_str(text);
            t.rows.push(Some((start, u32::try_from(t.all.len())?)));
        }
        Ok(t)
    }
}

impl Columns {
    /// Decodes `raw`, the columns frame of a block of `header`, and checks
    /// that its rows are what the header says they are.
    pub(crate) fn decode(raw: &[u8], header: &Header) -> Result<Self> {
        let rows = header.rows as usize;
        let mut r = Reader::new(raw);
        let mut ends = Vec::with_capacity(rows);
        let mut end = 0i64;
        for _ in 0..rows {
            end = end.wrapping_add(unzigzag(r.varint()?));
            ends.push(end);
        }
        let durations = (0..rows).map(|_| r.varint()).collect::<Result<Vec<_>>>()?;
        let flags = r.take(rows)?.to_vec();
        ensure!(
            flags
                .iter()
                .all(|&f| f & 0x80 == 0 && f & 7 <= 5 && (f >> 3) & 3 <= 2),
            "a row with unknown flags"
        );
        let (trace_ids, span_ids) = ids(&mut r, rows)?;
        let mut parents = Vec::with_capacity(rows);
        for f in &flags {
            parents.push(match f & PARENT {
                0 => None,
                _ => Some(r.take(8)?.try_into()?),
            });
        }
        let services = texts(&mut r, rows)?;
        let ops = texts(&mut r, rows)?;
        let names = (0..rows)
            .map(|_| text(&mut r, false).map(Option::unwrap_or_default))
            .collect::<Result<Vec<_>>>()?;
        let rates = (header.bits & RATES != 0)
            .then(|| (0..rows).map(|_| rate(&mut r)).collect::<Result<Vec<_>>>())
            .transpose()?;
        let tagged = header.bits & TAGS != 0;
        let releases = tagged.then(|| Texts::read(&mut r, rows)).transpose()?;
        let environments = tagged.then(|| Texts::read(&mut r, rows)).transpose()?;
        ensure!(r.left() == 0, "{} bytes after the columns", r.left());
        let c = Self {
            ends,
            durations,
            flags,
            trace_ids,
            span_ids,
            parents,
            services,
            ops,
            names,
            rates,
            releases,
            environments,
        };
        c.check(header)?;
        Ok(c)
    }

    /// Fails unless the rows lie in the header's ends, its longest
    /// duration is theirs, and they are of its kind and bits: a search
    /// skips a block by its header, then takes a row by its own fields,
    /// and both must say the same.
    fn check(&self, h: &Header) -> Result<()> {
        let span = h.min_end..=h.max_end;
        ensure!(
            self.ends.iter().all(|e| span.contains(e)),
            "a row outside the ends its header gives"
        );
        ensure!(
            self.durations.iter().max() == Some(&h.max_duration),
            "the longest duration differs from the header's"
        );
        let mut bits = 0;
        for i in 0..self.len() {
            let (error, segment) = (self.error(i), self.segment(i));
            ensure!(
                BlockKind::of(error, segment) == h.kind,
                "row {i} is not of a {:?} block",
                h.kind
            );
            bits |= if error { ERROR } else { 0 } | if segment { SEGMENT } else { 0 };
        }
        ensure!(
            bits == h.bits & !COLUMNS,
            "rows of bits {bits:#b}, header {:#b}",
            h.bits
        );
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.ends.len()
    }

    pub(crate) fn kind(&self, i: usize) -> SpanKind {
        SpanKind::from_otlp(i32::from(self.flags[i] & 7))
    }

    pub(crate) fn status(&self, i: usize) -> SpanStatus {
        SpanStatus::from_otlp(i32::from(self.flags[i] >> 3 & 3))
    }

    pub(crate) fn error(&self, i: usize) -> bool {
        self.status(i) == SpanStatus::Error
    }

    pub(crate) fn segment(&self, i: usize) -> bool {
        self.flags[i] & SEGMENT_FLAG != 0
    }

    /// Row `i` as a stored span of `project`, with `attributes`.
    pub(crate) fn span(
        &self,
        i: usize,
        project: u64,
        attributes: Map<String, Value>,
    ) -> StoredSpan {
        StoredSpan {
            project_id: project.cast_signed(),
            trace_id: self.trace_ids[i],
            span_id: self.span_ids[i],
            parent_span_id: self.parents[i],
            end: self.ends[i],
            duration: self.durations[i],
            name: self.names[i].clone(),
            op: self.ops[i].clone(),
            service: self.services[i].clone(),
            kind: self.kind(i),
            status: self.status(i),
            segment: self.segment(i),
            attributes,
        }
    }
}

type Ids = (Vec<[u8; 16]>, Vec<[u8; 8]>);

fn ids(r: &mut Reader<'_>, rows: usize) -> Result<Ids> {
    let mut traces = Vec::with_capacity(rows);
    let mut spans = Vec::with_capacity(rows);
    for _ in 0..rows {
        traces.push(r.take(16)?.try_into()?);
        spans.push(r.take(8)?.try_into()?);
    }
    Ok((traces, spans))
}

/// A rate of the columns: a number in (0, 1], as the writer computed it.
fn rate(r: &mut Reader<'_>) -> Result<f64> {
    let rate = f64::from_le_bytes(r.take(8)?.try_into()?);
    ensure!(rate > 0.0 && rate <= 1.0, "a rate of {rate}");
    Ok(rate)
}

fn texts(r: &mut Reader<'_>, rows: usize) -> Result<Vec<Option<String>>> {
    (0..rows).map(|_| text(r, true)).collect()
}

/// A string of the columns: with `optional`, its length is one more and 0
/// is none.
fn text(r: &mut Reader<'_>, optional: bool) -> Result<Option<String>> {
    let mut len = r.varint()?;
    if optional {
        if len == 0 {
            return Ok(None);
        }
        len -= 1;
    }
    let bytes = r.take(usize::try_from(len)?)?;
    Ok(Some(
        String::from_utf8(bytes.to_vec()).context("a string not UTF-8")?,
    ))
}

/// The attributes frame of a block of `rows` rows: each row's JSON object.
pub(crate) fn attributes(raw: &[u8], rows: u32) -> Result<Vec<Map<String, Value>>> {
    let all = attributes_of(raw, rows, |_, _| true)?;
    Ok(all.into_iter().map(|(_, m)| m).collect())
}

/// The JSON object of each row `keep` takes, given the row and its raw
/// JSON, with its row, from the attributes frame of a block of `rows`
/// rows. The other rows are skipped unparsed, so a trace lookup parses
/// only the rows of its trace and a search only those that hold its words.
pub(crate) fn attributes_of(
    raw: &[u8],
    rows: u32,
    mut keep: impl FnMut(usize, &[u8]) -> bool,
) -> Result<Vec<(usize, Map<String, Value>)>> {
    let mut r = Reader::new(raw);
    let mut out = Vec::new();
    for row in 0..rows as usize {
        let len = usize::try_from(r.varint()?)?;
        let bytes = r.take(len)?;
        if !keep(row, bytes) {
            continue;
        }
        if len == 0 {
            out.push((row, Map::new()));
            continue;
        }
        match serde_json::from_slice(bytes) {
            Ok(Value::Object(m)) => out.push((row, m)),
            Ok(_) => bail!("attributes that are not an object"),
            Err(e) => return Err(e).context("attributes not JSON"),
        }
    }
    ensure!(r.left() == 0, "{} bytes after the attributes", r.left());
    Ok(out)
}

#[cfg(test)]
#[path = "cold_block_tests.rs"]
pub(super) mod tests;
