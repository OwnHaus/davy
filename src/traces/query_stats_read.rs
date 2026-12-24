//! How span stats read one day: the hot index from its fast fields, one
//! segment at a time, or from stored documents for an attribute and for a
//! release or environment on a day made before their fields; cold blocks
//! from their columns frame when the query's hints are the whole query
//! and the block holds the group's column, else from their rows. Each span's
//! rate comes the same way: the day's rate column or the block's, or its
//! stored attributes, so only a day or block made before Davy kept the
//! rate leaves it out.

use super::{
    super::{
        super::SpanStatus,
        ENVIRONMENT, RATE, RELEASE, StoredSpan,
        cold::{
            Columns, SpanFile,
            format::{Header, TAGS},
        },
        has_tags, schema, stored,
    },
    Only,
    cold::{Pass, Read},
    deadline::{Deadline, each},
    search::day_query,
    stats::By,
    stats_tally::{KeyRef, Tally},
    text::Matcher,
};
use crate::logs::store::{aggregate::attribute, cold::parts::Parts, cold::source::Seg};
use anyhow::Result;
use jiff::civil::Date;
use serde_json::Value;
use std::{cmp::Reverse, path::Path};
use tantivy::{
    DocAddress, DocId, Searcher, SegmentReader,
    columnar::Column as Fast,
    query::{EnableScoring, Query as _, Weight},
};

/// The most entries of a segment's slot cache.
const SLOTS: usize = 4_096;

/// The slot cached for a term whose spans the tally leaves out.
const SKIP: usize = usize::MAX;

/// The status code of a failed span, as the day index stores it.
const ERROR: u64 = SpanStatus::Error as u64;

/// The projects and the part of a day a read is of.
pub(super) type Window<'a> = (&'a Only, (i64, i64));

/// Adds what the hot index of `day` matches to `tally`. Returns false when
/// `deadline` passed before every matching document was read.
pub(super) fn hot(
    root: &Path,
    day: Date,
    window: Window,
    (m, by): (&Matcher, &By),
    tally: &mut Tally,
    deadline: Deadline,
) -> Result<bool> {
    let Some(searcher) = super::searcher(root, day)? else {
        return Ok(true);
    };
    let query = day_query(window, m, searcher.schema());
    let weight = query.weight(EnableScoring::disabled_from_searcher(&searcher))?;
    // A day made before the fields reads its spans' attributes, decided
    // by its schema: a segment of a day with them has no column when no
    // span of it has a value.
    let tagged = has_tags(searcher.schema());
    let field = match by {
        By::Name => Some("name"),
        By::Service => Some("service"),
        By::Op => Some("op"),
        By::Release if tagged => Some(RELEASE),
        By::Environment if tagged => Some(ENVIRONMENT),
        By::Release | By::Environment | By::Attribute(_) | By::Project => None,
    };
    for (ord, seg) in (0..).zip(searcher.segment_readers()) {
        let w = (weight.as_ref(), deadline);
        // The project, the one group of neither a text column nor a path.
        let whole = match (field, by.path()) {
            (Some(field), _) => texts(seg, w, field, tally)?,
            (None, Some(path)) => attributes((&searcher, ord, seg), w, path, tally)?,
            (None, None) => projects(seg, w, tally)?,
        };
        m.unread()?;
        if !whole {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A segment's cache from a term's ordinal to its group's slot: one entry
/// per ordinal modulo its length, stamped with the ordinal and the tally's
/// generation, so a tally that drops groups costs it nothing, and its size
/// is at most [`SLOTS`] whatever the terms.
struct Slots(Vec<(u64, u64, usize)>);

impl Slots {
    fn new(terms: usize) -> Self {
        Self(vec![
            (u64::MAX, u64::MAX, 0);
            terms.min(SLOTS).next_power_of_two()
        ])
    }

    fn at(&self, ord: u64) -> usize {
        let len = u64::try_from(self.0.len()).unwrap_or(1);
        usize::try_from(ord % len).unwrap_or(0)
    }

    /// The slot of `ord` in `generation`, if it is cached.
    fn get(&self, ord: u64, generation: u64) -> Option<usize> {
        let (o, g, slot) = self.0[self.at(ord)];
        (o == ord && g == generation).then_some(slot)
    }

    fn set(&mut self, ord: u64, generation: u64, slot: usize) {
        let at = self.at(ord);
        self.0[at] = (ord, generation, slot);
    }
}

/// The duration of `doc` and whether it failed, from its fast fields.
fn timing(dur: &Fast<u64>, status: &Fast<u64>, doc: DocId) -> (u64, bool) {
    (
        dur.first(doc).unwrap_or(0),
        status.first(doc) == Some(ERROR),
    )
}

/// The rate column of `seg`, none in a day made before it.
fn rates(seg: &SegmentReader) -> Result<Option<Fast<f64>>> {
    if seg.schema().get_field(RATE).is_err() {
        return Ok(None);
    }
    Ok(Some(seg.fast_fields().f64(RATE)?))
}

/// Groups by the text fast field `field`, until the deadline. A term's
/// slot is looked up once and cached in [`Slots`], as is a term the tally
/// leaves out. Whether it read all.
fn texts(
    seg: &SegmentReader,
    (weight, deadline): (&dyn Weight, Deadline),
    field: &str,
    tally: &mut Tally,
) -> Result<bool> {
    let fast = seg.fast_fields();
    let (dur, status) = (fast.u64("dur")?, fast.u64("status")?);
    let column = fast.str(field)?;
    let rates = rates(seg)?;
    let mut slots = Slots::new(column.as_ref().map_or(0, |c| c.num_terms()));
    let mut text = String::new();
    each(seg, weight, deadline, |doc| {
        let (d, error) = timing(&dur, &status, doc);
        let rate = rates.as_ref().and_then(|r| r.first(doc));
        let Some((c, ord)) = (column.as_ref()).and_then(|c| Some((c, c.term_ords(doc).next()?)))
        else {
            tally.add(None, d, error, rate);
            return Ok(());
        };
        if let Some(slot) = slots.get(ord, tally.generation) {
            if slot != SKIP {
                tally.add_at(slot, d, error, rate);
            }
            return Ok(());
        }
        text.clear();
        c.ord_to_str(ord, &mut text)?;
        if !tally.keeps(Some(KeyRef::Text(&text))) {
            slots.set(ord, tally.generation, SKIP);
            return Ok(());
        }
        if let Some(slot) = tally.add(Some(KeyRef::Text(&text)), d, error, rate) {
            slots.set(ord, tally.generation, slot);
        }
        Ok(())
    })
}

/// Groups by project, from its fast field, until the deadline. Whether it
/// read all.
fn projects(
    seg: &SegmentReader,
    (weight, deadline): (&dyn Weight, Deadline),
    tally: &mut Tally,
) -> Result<bool> {
    let fast = seg.fast_fields();
    let (dur, status) = (fast.u64("dur")?, fast.u64("status")?);
    let project = fast.u64("project")?;
    let rates = rates(seg)?;
    each(seg, weight, deadline, |doc| {
        let (d, error) = timing(&dur, &status, doc);
        let rate = rates.as_ref().and_then(|r| r.first(doc));
        tally.add(project.first(doc).map(KeyRef::Num), d, error, rate);
        Ok(())
    })
}

/// Groups by an attribute, from each matching document's stored fields,
/// until the deadline. Whether it read all.
fn attributes(
    (searcher, ord, seg): (&Searcher, u32, &SegmentReader),
    (weight, deadline): (&dyn Weight, Deadline),
    path: &str,
    tally: &mut Tally,
) -> Result<bool> {
    let f = schema().1;
    each(seg, weight, deadline, |doc| {
        let s = stored(searcher, &f, DocAddress::new(ord, doc))?;
        let span = (s.duration, s.status == SpanStatus::Error, s.kept_at());
        let attributes = Value::Object(s.attributes);
        add_attribute(tally, &attributes, path, span);
        Ok(())
    })
}

/// Counts `s` in `tally`, grouped by `by`.
fn add_span(tally: &mut Tally, by: &By, mut s: StoredSpan) {
    let (error, rate) = (s.status == SpanStatus::Error, s.kept_at());
    let attributes;
    let value = match (by, by.path()) {
        (_, Some(path)) => {
            attributes = Value::Object(std::mem::take(&mut s.attributes));
            return add_attribute(tally, &attributes, path, (s.duration, error, rate));
        }
        (By::Name, None) => Some(s.name.as_str()),
        (By::Service, None) => s.service.as_deref(),
        (By::Op, None) => s.op.as_deref(),
        // The project, the one group left of neither a field nor a path.
        (_, None) => {
            let key = KeyRef::Num(s.project_id.cast_unsigned());
            tally.add(Some(key), s.duration, error, Some(rate));
            return;
        }
    };
    tally.add(value.map(KeyRef::Text), s.duration, error, Some(rate));
}

/// Counts a span of a duration, whether it failed and its rate, grouped
/// by the attribute at `path`.
fn add_attribute(tally: &mut Tally, attributes: &Value, path: &str, span: (u64, bool, f64)) {
    let (d, error, rate) = span;
    let value = attribute(attributes, path);
    tally.add(value.as_deref().map(KeyRef::Text), d, error, Some(rate));
}

/// A group a cold block's columns frame holds.
#[derive(Clone, Copy)]
enum Column {
    Name,
    Service,
    Op,
    Project,
    Release,
    Environment,
}

impl Column {
    fn of(by: &By) -> Option<Self> {
        match by {
            By::Name => Some(Self::Name),
            By::Service => Some(Self::Service),
            By::Op => Some(Self::Op),
            By::Project => Some(Self::Project),
            By::Release => Some(Self::Release),
            By::Environment => Some(Self::Environment),
            By::Attribute(_) => None,
        }
    }

    /// Whether a block of header `h` holds the column: a release or an
    /// environment only one with [`TAGS`], else its rows are read.
    fn in_block(self, h: &Header) -> bool {
        match self {
            Self::Release | Self::Environment => h.bits & TAGS != 0,
            Self::Name | Self::Service | Self::Op | Self::Project => true,
        }
    }
}

/// Adds what the cold files of `parts` match to `tally`, newest blocks
/// first, so where the budget or the store stops the read every block
/// left ends at or before the block it stopped at.
pub(super) fn cold(
    root: &Path,
    parts: &Parts,
    (only, (low, high)): Window,
    (m, by): (&Matcher, &By),
    pass: &mut Pass,
    tally: &mut Tally,
) -> Result<()> {
    let wants = |f: &SpanFile<Seg>, i: usize| {
        let h = &f.footer.blocks[i].header;
        h.max_end >= low && h.min_end <= high && m.may_match(h)
    };
    let (mut files, mut candidates) = pass.open(root, parts, (only, (low, high)), wants)?;
    candidates.sort_by_key(|c| Reverse(c.header.max_end));
    let column = Column::of(by);
    let mut scratch = Vec::new();
    let keep =
        |cols: &Columns, i: usize| (low..=high).contains(&cols.ends[i]) && m.has_hints(cols, i);
    for c in candidates {
        let project = files[c.file].project;
        let tags = c.header.bits & TAGS != 0;
        if let Some(column) = column.filter(|col| col.in_block(&c.header) && m.decides(tags)) {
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
                for s in m.matching(spans, tags)? {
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
            Column::Release => cols
                .releases
                .as_ref()
                .and_then(|t| t.get(i))
                .map(KeyRef::Text),
            Column::Environment => (cols.environments.as_ref())
                .and_then(|t| t.get(i))
                .map(KeyRef::Text),
        };
        let error = cols.status(i) == SpanStatus::Error;
        let rate = cols.rates.as_ref().map(|r| r[i]);
        tally.add(key, cols.durations[i], error, rate);
    }
}
