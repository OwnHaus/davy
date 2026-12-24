//! `release:X` and `environment:X` on a day index without the fields: a
//! query that yields a span only when [`super::release`] or
//! [`super::environment`] of its stored attributes is one of its values,
//! as the field of a day with them would. It reads the stored document of
//! each span a cheaper query finds first, the quoted phrases of the
//! values on the attribute, or of every span when a value has no word to
//! find, and reads none before a caller asks for a span. See "Days and
//! blocks without the fields" in docs/design.md.

use super::value;
use crate::traces::store::stored_attributes;
use std::{
    cell::RefCell,
    fmt,
    sync::{Arc, Mutex, PoisonError},
};
use tantivy::{
    DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED, TantivyDocument,
    TantivyError,
    query::{EnableScoring, Explanation, Query, Scorer, Weight},
    schema::Field,
    store::StoreReader,
};

/// Blocks of the doc store a scorer keeps decompressed. The candidates
/// of one phrase are near each other in a day written in time order.
const STORE_CACHE: usize = 16;

/// The spans whose attribute `key`, read as [`super::release`] reads it,
/// is one of `values`, among those `among` matches.
pub(crate) struct Exact {
    key: &'static str,
    /// Sorted, each once.
    values: Arc<[String]>,
    among: Box<dyn Query>,
    unread: Unread,
}

impl Exact {
    /// `among` must match every span whose attribute is one of `values`.
    /// A stored document that cannot be read is told to `unread`.
    pub(crate) fn new(
        key: &'static str,
        mut values: Vec<String>,
        among: Box<dyn Query>,
        unread: Unread,
    ) -> Self {
        values.sort_unstable();
        values.dedup();
        Self {
            key,
            values: values.into(),
            among,
            unread,
        }
    }
}

impl Clone for Exact {
    fn clone(&self) -> Self {
        Self {
            key: self.key,
            values: Arc::clone(&self.values),
            among: self.among.box_clone(),
            unread: self.unread.clone(),
        }
    }
}

impl fmt::Debug for Exact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exact")
            .field("key", &self.key)
            .field("values", &self.values)
            .finish_non_exhaustive()
    }
}

impl Query for Exact {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(ExactWeight {
            key: self.key,
            values: Arc::clone(&self.values),
            among: self.among.weight(scoring)?,
            attributes: scoring.schema().get_field("attributes")?,
            unread: self.unread.clone(),
        }))
    }
}

/// The first stored document the [`Exact`] leaves of one query could not
/// read. A scorer cannot fail, so it counts such a span as holding no
/// value and tells this, and the read that ran the query returns it as
/// its error ([`Unread::check`]).
#[derive(Clone, Debug, Default)]
pub(crate) struct Unread(Arc<Mutex<Option<String>>>);

impl Unread {
    fn tell(&self, doc: DocId, e: &dyn fmt::Display) {
        let mut first = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        first.get_or_insert_with(|| format!("reading the stored span {doc}: {e}"));
    }

    /// An error when a stored document could not be read.
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        let first = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        first
            .as_ref()
            .map_or(Ok(()), |e| Err(anyhow::anyhow!("{e}")))
    }
}

struct ExactWeight {
    key: &'static str,
    values: Arc<[String]>,
    among: Box<dyn Weight>,
    attributes: Field,
    unread: Unread,
}

impl ExactWeight {
    /// A scorer that has read nothing yet, on `among`'s first candidate.
    fn walk(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<ExactScorer> {
        Ok(ExactScorer(RefCell::new(Walk {
            key: self.key,
            values: Arc::clone(&self.values),
            among: self.among.scorer(reader, boost)?,
            store: reader.get_store_reader(STORE_CACHE)?,
            attributes: self.attributes,
            unread: self.unread.clone(),
            read: None,
        })))
    }
}

impl Weight for ExactWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(self.walk(reader, boost)?))
    }

    // tantivy's default asks the new scorer's `doc`, which would read
    // from the segment's first candidate on before the intersection's
    // other clauses narrow it.
    fn scorer_danger(
        &self,
        reader: &SegmentReader,
        target: DocId,
        boost: Score,
    ) -> tantivy::Result<(SeekDangerResult, Box<dyn Scorer>)> {
        let mut scorer = self.walk(reader, boost)?;
        let found = scorer.seek_danger(target);
        Ok((found, Box::new(scorer)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.walk(reader, 1.0)?;
        if scorer.seek_danger(doc) != SeekDangerResult::Found {
            return Err(TantivyError::InvalidArgument(format!(
                "document {doc} does not match"
            )));
        }
        Ok(Explanation::new("Exact", scorer.score()))
    }
}

/// A walk over `among`'s candidates. It reads a candidate's stored
/// document only when asked for a span at or past it, and never asks
/// `among` for one behind its own, as a phrase scorer must not be.
struct Walk {
    key: &'static str,
    values: Arc<[String]>,
    among: Box<dyn Scorer>,
    store: StoreReader,
    attributes: Field,
    unread: Unread,
    /// The last candidate read and whether it holds a value.
    read: Option<(DocId, bool)>,
}

impl Walk {
    /// Whether the span `doc` holds one of the values, read once.
    fn holds(&mut self, doc: DocId) -> bool {
        if let Some((at, holds)) = self.read
            && at == doc
        {
            return holds;
        }
        let holds = self.read_holds(doc);
        self.read = Some((doc, holds));
        holds
    }

    fn read_holds(&self, doc: DocId) -> bool {
        #[cfg(test)]
        tests::READS.set(tests::READS.get() + 1);
        let stored = match self.store.get::<TantivyDocument>(doc) {
            Ok(stored) => stored,
            Err(e) => {
                self.unread.tell(doc, &e);
                return false;
            }
        };
        match stored_attributes(&stored, self.attributes) {
            Ok(attributes) => value(&attributes, self.key).is_some_and(|v| {
                self.values
                    .binary_search_by(|x| x.as_str().cmp(&*v))
                    .is_ok()
            }),
            Err(e) => {
                self.unread.tell(doc, &e);
                false
            }
        }
    }

    /// The first candidate from `among`'s current one on that holds a
    /// value.
    fn settle(&mut self) -> DocId {
        let mut doc = self.among.doc();
        while doc != TERMINATED && !self.holds(doc) {
            doc = self.among.advance();
        }
        doc
    }

    /// Whether `target` holds a value, reading no other candidate: on a
    /// miss, the lower bound is `among`'s next candidate, which no span
    /// between `target` and it can hold, as `among` matches every one
    /// that does.
    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        if target >= TERMINATED {
            return SeekDangerResult::SeekLowerBound(TERMINATED);
        }
        let mut doc = self.among.doc();
        if doc < target {
            doc = self.among.seek(target);
        }
        if doc > target {
            SeekDangerResult::SeekLowerBound(doc)
        } else if self.holds(doc) {
            SeekDangerResult::Found
        } else {
            SeekDangerResult::SeekLowerBound(target + 1)
        }
    }
}

/// The scorer of [`Exact`]. Its `doc` settles the walk on first asking,
/// so a scorer an exclusion only asks by `seek_danger` reads no span
/// before the ones asked for.
struct ExactScorer(RefCell<Walk>);

impl DocSet for ExactScorer {
    fn advance(&mut self) -> DocId {
        let walk = self.0.get_mut();
        walk.among.advance();
        walk.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        let walk = self.0.get_mut();
        if walk.among.doc() < target {
            walk.among.seek(target);
        }
        walk.settle()
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        self.0.get_mut().seek_danger(target)
    }

    fn doc(&self) -> DocId {
        self.0.borrow_mut().settle()
    }

    fn size_hint(&self) -> u32 {
        self.0.borrow().among.size_hint()
    }

    fn cost(&self) -> u64 {
        // Each candidate costs a read of the doc store.
        self.0.borrow().among.cost().saturating_mul(64)
    }
}

impl Scorer for ExactScorer {
    fn score(&mut self) -> Score {
        1.0
    }
}

#[cfg(test)]
#[path = "tags_exact_tests.rs"]
mod tests;
