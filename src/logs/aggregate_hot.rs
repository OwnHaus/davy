//! A grouped count over one hot day, one segment at a time.
//!
//! The query marks each matching document of a segment with its bucket,
//! one byte per document. `level` and `project` are then read from their
//! fast fields, `service` and `pattern` from the postings of each term, so
//! neither reads a stored document. An attribute is read from each marked
//! document's stored attributes, the one part a budget can cut.

use super::{
    super::{Day, LogLevel, LogQuery, days::DOC_BLOCKS, pattern_field, schema},
    Acc, Deadline, GroupBy, KeyRef, attribute,
};
use anyhow::Result;
use tantivy::{
    DocId, SegmentReader, TantivyDocument,
    query::{EnableScoring, Query},
    schema::{Field, IndexRecordOption, OwnedValue, Value as _},
};

/// A document the query does not match. Buckets are at most 200, so a
/// bucket index is always below it.
const NONE: u8 = u8::MAX;

/// Adds what `q` matches in day `d` to `acc`, grouped by `by`. Returns
/// false when `deadline` passed before every matching log was read.
pub(super) fn day(
    d: &Day,
    q: &LogQuery,
    by: &GroupBy,
    acc: &mut Acc,
    deadline: Deadline,
) -> Result<bool> {
    let f = schema().1;
    let query = d.matching(&f, q)?;
    let weight = query.weight(EnableScoring::disabled_from_searcher(&d.searcher))?;
    for seg in d.searcher.segment_readers() {
        let marks = marks(seg, weight.as_ref(), acc)?;
        let done = match by {
            GroupBy::Level => fast(seg, "level", &marks, acc, |v| LogLevel::from_code(v) as u64)?,
            GroupBy::Project => fast(seg, "project", &marks, acc, |v| v)?,
            GroupBy::Service => terms(seg, Some(f.service), &marks, acc, Term::Text)?,
            GroupBy::Pattern => terms(seg, pattern_field(&d.index), &marks, acc, Term::Num)?,
            GroupBy::Attribute(path) => stored(seg, f.attributes, path, &marks, acc, deadline)?,
        };
        if !done {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The bucket of each document of `seg` that `weight` matches, [`NONE`]
/// for the others and for deleted ones.
fn marks(seg: &SegmentReader, weight: &dyn tantivy::query::Weight, acc: &Acc) -> Result<Vec<u8>> {
    let mut marks = vec![NONE; seg.max_doc() as usize];
    let ts = seg.fast_fields().i64("ts")?;
    let alive = seg.alive_bitset();
    weight.for_each_no_score(seg, &mut |docs| {
        for &doc in docs {
            if alive.is_some_and(|a| !a.is_alive(doc)) {
                continue;
            }
            let bucket = ts.first(doc).and_then(|t| acc.bucket(t));
            if let Some(b) = bucket.and_then(|b| u8::try_from(b).ok()) {
                marks[doc as usize] = b;
            }
        }
    })?;
    Ok(marks)
}

/// The marked documents with their buckets, in document order.
fn marked(marks: &[u8]) -> impl Iterator<Item = (DocId, usize)> + '_ {
    let docs = (0..).zip(marks.iter());
    docs.filter(|(_, m)| **m != NONE)
        .map(|(doc, m)| (doc, usize::from(*m)))
}

/// Groups by the fast field `name`, its value mapped by `key`.
fn fast(
    seg: &SegmentReader,
    name: &str,
    marks: &[u8],
    acc: &mut Acc,
    key: impl Fn(u64) -> u64,
) -> Result<bool> {
    let column = seg.fast_fields().u64(name)?;
    for (doc, b) in marked(marks) {
        let v = column.first(doc).map(|v| KeyRef::Num(key(v)));
        acc.add(b, v, 1);
    }
    Ok(true)
}

/// How the terms of an indexed field read as values.
#[derive(Clone, Copy)]
enum Term {
    Text,
    /// A u64, big-endian, as tantivy keeps it.
    Num,
}

/// Groups by the indexed field `field` from its terms' postings. A marked
/// document no term names has no value, as has every one without the
/// field.
fn terms(
    seg: &SegmentReader,
    field: Option<Field>,
    marks: &[u8],
    acc: &mut Acc,
    kind: Term,
) -> Result<bool> {
    let mut all = vec![0u64; acc.counts.len()];
    marked(marks).for_each(|(_, b)| all[b] += 1);
    if all.iter().all(|n| *n == 0) {
        return Ok(true);
    }
    let mut found = vec![0u64; acc.counts.len()];
    if let Some(field) = field {
        let index = seg.inverted_index(field)?;
        let mut stream = index.terms().stream()?;
        let mut per = vec![0u64; acc.counts.len()];
        while stream.advance() {
            let mut postings = index
                .read_block_postings_from_terminfo(stream.value(), IndexRecordOption::Basic)?;
            loop {
                let docs = postings.docs();
                if docs.is_empty() {
                    break;
                }
                for &doc in docs {
                    if let Some(&b) = marks.get(doc as usize).filter(|m| **m != NONE) {
                        per[usize::from(b)] += 1;
                    }
                }
                postings.advance();
            }
            let key = match kind {
                Term::Text => std::str::from_utf8(stream.key()).ok().map(KeyRef::Text),
                Term::Num => <[u8; 8]>::try_from(stream.key())
                    .ok()
                    .map(|b| KeyRef::Num(u64::from_be_bytes(b))),
            };
            for (b, n) in per.iter_mut().enumerate().filter(|(_, n)| **n > 0) {
                found[b] += *n;
                acc.add(b, key, std::mem::take(n));
            }
        }
    }
    for (b, n) in all.into_iter().enumerate() {
        let left = n - found[b];
        if left > 0 {
            acc.add(b, None, left);
        }
    }
    Ok(true)
}

/// Groups by the attribute at `path`, reading each marked document's
/// stored attributes. Returns false when `deadline` passed first.
fn stored(
    seg: &SegmentReader,
    attributes: Field,
    path: &str,
    marks: &[u8],
    acc: &mut Acc,
    deadline: Deadline,
) -> Result<bool> {
    let store = seg.get_store_reader(DOC_BLOCKS)?;
    for (doc, b) in marked(marks) {
        if deadline.passed() {
            return Ok(false);
        }
        let stored: TantivyDocument = store.get(doc)?;
        let json = match stored
            .get_first(attributes)
            .map(|v| OwnedValue::from(v.as_value()))
        {
            Some(o @ OwnedValue::Object(_)) => Some(serde_json::to_value(&o)?),
            _ => None,
        };
        let value = json.as_ref().and_then(|j| attribute(j, path));
        acc.add(b, value.as_deref().map(KeyRef::Text), 1);
    }
    Ok(true)
}
