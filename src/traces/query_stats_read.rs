//! How span stats read one day: the hot index from its fast fields, one
//! segment at a time, or from stored documents for an attribute; cold
//! blocks from their columns frame when the query's hints are the whole
//! query and the group is a column, else from their rows.

use super::{
    super::{
        super::SpanStatus,
        StoredSpan,
        cold::{Columns, SpanFile},
        schema, stored,
    },
    cold::{Pass, Read},
    search::day_query,
    stats::By,
    stats_tally::{KeyRef, Tally},
    text::Matcher,
};
use crate::logs::store::{aggregate::attribute, cold::parts::Parts, cold::source::Seg};
use anyhow::Result;
use jiff::civil::Date;
use serde_json::Value;
use std::{cmp::Reverse, path::Path, time::Instant};
use tantivy::{
    DocAddress, DocId, Searcher, SegmentReader,
    query::{EnableScoring, Query as _, Weight},
};

/// A slot a segment has not looked up yet.
const NONE: u32 = u32::MAX;

/// The status code of a failed span, as the day index stores it.
const ERROR: u64 = SpanStatus::Error as u64;

/// A project and the part of a day a read is of.
pub(super) type Window = (Option<i64>, (i64, i64));

/// Adds what the hot index of `day` matches to `tally`. Returns false when
/// `deadline` passed before every stored document asked for was read.
pub(super) fn hot(
    root: &Path,
    day: Date,
    window: Window,
    (m, by): (&Matcher, &By),
    tally: &mut Tally,
    deadline: Option<Instant>,
) -> Result<bool> {
    let Some(searcher) = super::searcher(root, day)? else {
        return Ok(true);
    };
    let query = day_query(window, m);
    let weight = query.weight(EnableScoring::disabled_from_searcher(&searcher))?;
    for (ord, seg) in (0..).zip(searcher.segment_readers()) {
        let w = weight.as_ref();
        match by {
            By::Name => texts(seg, w, "name", tally)?,
            By::Service => texts(seg, w, "service", tally)?,
            By::Op => texts(seg, w, "op", tally)?,
            By::Project => projects(seg, w, tally)?,
            By::Attribute(path) => {
                let at = (&searcher, ord, seg);
                if !attributes(at, w, path, tally, deadline)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Calls `f` with each live document of `seg` that `weight` matches.
fn each(seg: &SegmentReader, weight: &dyn Weight, mut f: impl FnMut(DocId)) -> Result<()> {
    let alive = seg.alive_bitset();
    weight.for_each_no_score(seg, &mut |docs| {
        for &doc in docs {
            if alive.is_none_or(|a| a.is_alive(doc)) {
                f(doc);
            }
        }
    })?;
    Ok(())
}

/// Groups by the text fast field `field`. A segment resolves each term of
/// it to its group's slot once, until the tally drops groups.
fn texts(seg: &SegmentReader, weight: &dyn Weight, field: &str, tally: &mut Tally) -> Result<()> {
    let fast = seg.fast_fields();
    let (dur, status) = (fast.u64("dur")?, fast.u64("status")?);
    let column = fast.str(field)?;
    let mut slots = vec![NONE; column.as_ref().map_or(0, |c| c.num_terms())];
    let (mut generation, mut text, mut failed) = (tally.generation, String::new(), None);
    each(seg, weight, |doc| {
        let (d, error) = (
            dur.first(doc).unwrap_or(0),
            status.first(doc) == Some(ERROR),
        );
        let Some((c, ord)) = (column.as_ref()).and_then(|c| Some((c, c.term_ords(doc).next()?)))
        else {
            tally.add(None, d, error);
            return;
        };
        let i = usize::try_from(ord).unwrap_or(usize::MAX);
        match slots.get(i) {
            Some(&slot) if slot != NONE => tally.add_at(slot as usize, d, error),
            _ => {
                text.clear();
                if let Err(e) = c.ord_to_str(ord, &mut text) {
                    failed.get_or_insert(e);
                    return;
                }
                let slot = tally.add(Some(KeyRef::Text(&text)), d, error);
                if tally.generation != generation {
                    slots.fill(NONE);
                    generation = tally.generation;
                }
                if let (Some(s), Some(cached)) = (slot, slots.get_mut(i)) {
                    *cached = u32::try_from(s).unwrap_or(NONE);
                }
            }
        }
    })?;
    failed.map_or(Ok(()), |e| Err(e.into()))
}

/// Groups by project, from its fast field.
fn projects(seg: &SegmentReader, weight: &dyn Weight, tally: &mut Tally) -> Result<()> {
    let fast = seg.fast_fields();
    let (dur, status) = (fast.u64("dur")?, fast.u64("status")?);
    let project = fast.u64("project")?;
    each(seg, weight, |doc| {
        let (d, error) = (
            dur.first(doc).unwrap_or(0),
            status.first(doc) == Some(ERROR),
        );
        tally.add(project.first(doc).map(KeyRef::Num), d, error);
    })
}

/// Groups by an attribute, from each matching document's stored fields.
/// Returns false when `deadline` passed first.
fn attributes(
    (searcher, ord, seg): (&Searcher, u32, &SegmentReader),
    weight: &dyn Weight,
    path: &str,
    tally: &mut Tally,
    deadline: Option<Instant>,
) -> Result<bool> {
    let f = schema().1;
    let mut docs = Vec::new();
    each(seg, weight, |doc| docs.push(doc))?;
    for doc in docs {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(false);
        }
        let s = stored(searcher, &f, DocAddress::new(ord, doc))?;
        let error = s.status == SpanStatus::Error;
        add_attribute(
            tally,
            &Value::Object(s.attributes),
            path,
            (s.duration, error),
        );
    }
    Ok(true)
}

/// Counts `s` in `tally`, grouped by `by`.
fn add_span(tally: &mut Tally, by: &By, mut s: StoredSpan) {
    let error = s.status == SpanStatus::Error;
    let attributes;
    let value = match by {
        By::Name => Some(s.name.as_str()),
        By::Service => s.service.as_deref(),
        By::Op => s.op.as_deref(),
        By::Project => {
            let key = KeyRef::Num(s.project_id.cast_unsigned());
            tally.add(Some(key), s.duration, error);
            return;
        }
        By::Attribute(path) => {
            attributes = Value::Object(std::mem::take(&mut s.attributes));
            return add_attribute(tally, &attributes, path, (s.duration, error));
        }
    };
    tally.add(value.map(KeyRef::Text), s.duration, error);
}

fn add_attribute(tally: &mut Tally, attributes: &Value, path: &str, (d, error): (u64, bool)) {
    let value = attribute(attributes, path);
    tally.add(value.as_deref().map(KeyRef::Text), d, error);
}

/// A group a cold block's columns frame holds.
#[derive(Clone, Copy)]
enum Column {
    Name,
    Service,
    Op,
    Project,
}

impl Column {
    fn of(by: &By) -> Option<Self> {
        match by {
            By::Name => Some(Self::Name),
            By::Service => Some(Self::Service),
            By::Op => Some(Self::Op),
            By::Project => Some(Self::Project),
            By::Attribute(_) => None,
        }
    }
}

/// Adds what the cold files of `parts` match to `tally`, newest blocks
/// first, so where the budget or the store stops the read every block
/// left ends at or before the block it stopped at.
pub(super) fn cold(
    root: &Path,
    parts: &Parts,
    (project, (low, high)): Window,
    (m, by): (&Matcher, &By),
    pass: &mut Pass,
    tally: &mut Tally,
) -> Result<()> {
    let wants = |f: &SpanFile<Seg>, i: usize| {
        let h = &f.footer.blocks[i].header;
        h.max_end >= low && h.min_end <= high && m.may_match(h)
    };
    let window = (project.map(i64::cast_unsigned), (low, high));
    let (mut files, mut candidates) = pass.open(root, parts, window, wants)?;
    candidates.sort_by_key(|c| Reverse(c.header.max_end));
    let column = Column::of(by).filter(|_| m.whole);
    let mut scratch = Vec::new();
    let keep =
        |cols: &Columns, i: usize| (low..=high).contains(&cols.ends[i]) && m.has_hints(cols, i);
    for c in candidates {
        let project = files[c.file].project;
        if let Some(column) = column {
            match pass.read(&mut files, c, SpanFile::columns)? {
                Read::Stop => break,
                Read::Left => {}
                Read::Got(cols) => add_columns(tally, column, project, &cols, keep),
            }
            continue;
        }
        let by_raw = |cols: &_, i, raw: &[u8]| m.may_hold(cols, i, raw, &mut scratch);
        match pass.read(&mut files, c, |f, i| f.rows(i, keep, by_raw))? {
            Read::Stop => break,
            Read::Left => {}
            Read::Got(spans) => {
                for s in m.matching(spans)? {
                    add_span(tally, by, s);
                }
            }
        }
    }
    Ok(())
}

/// Counts the rows of `cols` that `keep` lets through, in a file of
/// `project`.
fn add_columns(
    tally: &mut Tally,
    column: Column,
    project: u64,
    cols: &Columns,
    keep: impl Fn(&Columns, usize) -> bool,
) {
    for i in (0..cols.ends.len()).filter(|i| keep(cols, *i)) {
        let key = match column {
            Column::Name => Some(KeyRef::Text(&cols.names[i])),
            Column::Service => cols.services[i].as_deref().map(KeyRef::Text),
            Column::Op => cols.ops[i].as_deref().map(KeyRef::Text),
            Column::Project => Some(KeyRef::Num(project)),
        };
        let error = cols.status(i) == SpanStatus::Error;
        tally.add(key, cols.durations[i], error);
    }
}
