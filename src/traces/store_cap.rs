//! The per-day cap on distinct releases and environments. Past
//! [`MAX_TAG_VALUES`] of either a day stops adding their terms, and every
//! commit of the day says so in its payload, which merges keep, so a read
//! of the day takes both from the stored attributes, as on a day made
//! before the fields. See "Cardinality" in "Release and environment as
//! span fast fields" in docs/design.md.

use super::{ENVIRONMENT, RELEASE, Tags};
use anyhow::Result;
use jiff::civil::Date;
use std::collections::{BTreeMap, HashSet};
use tantivy::{
    Index, IndexReader, IndexWriter, Opstamp, ReloadPolicy, TantivyDocument,
    index::IndexMeta,
    schema::{Field, OwnedValue},
};

/// The distinct releases, or environments, a day takes terms for. A
/// release is expected to hold tens to thousands of values a day.
pub(super) const MAX_TAG_VALUES: usize = 10_000;
/// The payload of each commit of a capped day.
const CAPPED: &str = "tags capped";

/// The release and environment a day open in the writer adds, and the
/// values it has.
pub(super) struct DayTags {
    day: Date,
    /// None on a day without the fields, and once capped.
    tags: Option<Tags>,
    capped: bool,
    /// The releases and the environments, while not capped: at most
    /// `max` + 1 of each, of at most 200 characters.
    seen: [HashSet<String>; 2],
    max: usize,
}

impl DayTags {
    /// The tags of `index`, the open `day`: capped when its last commit
    /// says so, else with the values its segments hold.
    pub(super) fn open(index: &Index, day: Date, max: usize) -> Result<Self> {
        let capped = capped(&index.load_metas()?);
        let tags = Tags::of(&index.schema()).filter(|_| !capped);
        let mut this = Self {
            day,
            tags,
            capped,
            seen: Default::default(),
            max,
        };
        if let Some(t) = tags {
            this.seen = [
                held(index, t.release, max)?,
                held(index, t.environment, max)?,
            ];
            this.check();
        }
        Ok(this)
    }

    /// Adds the release and environment of the merged `attributes` to
    /// `d`, unless they make one more value than the cap, which caps the
    /// day: this span and those after get no term. Returns the field
    /// whose values capped the day at this span, which it warns of.
    pub(super) fn add(
        &mut self,
        d: &mut TantivyDocument,
        attributes: &BTreeMap<String, OwnedValue>,
    ) -> Option<&'static str> {
        let tags = self.tags?;
        let values = Tags::values(attributes);
        for (seen, text) in self.seen.iter_mut().zip(&values) {
            if let Some(text) = text
                && !seen.contains(&**text)
            {
                seen.insert(text.clone().into_owned());
            }
        }
        match self.check() {
            None => {
                tags.put(d, &values);
                None
            }
            capped => capped,
        }
    }

    /// Caps the day when either field holds more than `max` values, once,
    /// and says so: returns the field that capped it.
    fn check(&mut self) -> Option<&'static str> {
        let at = self.seen.iter().position(|s| s.len() > self.max)?;
        let field = [RELEASE, ENVIRONMENT][at];
        self.tags = None;
        self.capped = true;
        self.seen = Default::default();
        crate::self_report::warn(
            "traces",
            format_args!(
                "the trace day {} holds more than {} distinct values of {field}, so its later spans get no release or environment field, and reads of the day take both from the stored attributes, slower",
                self.day, self.max
            ),
        );
        Some(field)
    }

    /// Commits `writer`, the day's, marked when the day is capped.
    pub(super) fn commit(&self, writer: &mut IndexWriter) -> tantivy::Result<Opstamp> {
        commit(writer, self.capped)
    }
}

/// Commits `writer`, with the payload of a capped day when `capped`, as
/// each commit of it must be: a commit without one ends the mark.
pub(super) fn commit(writer: &mut IndexWriter, capped: bool) -> tantivy::Result<Opstamp> {
    let mut commit = writer.prepare_commit()?;
    if capped {
        commit.set_payload(CAPPED);
    }
    commit.commit()
}

/// Whether the commit of `metas` is of a capped day.
pub(super) fn capped(metas: &IndexMeta) -> bool {
    metas.payload.as_deref() == Some(CAPPED)
}

/// The values the segments of `index` hold in `field`, deleted spans'
/// included, up to one past `max`.
fn held(index: &Index, field: Field, max: usize) -> Result<HashSet<String>> {
    let reader: IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    let mut seen = HashSet::new();
    for seg in reader.searcher().segment_readers() {
        let index = seg.inverted_index(field)?;
        let mut terms = index.terms().stream()?;
        while seen.len() <= max && terms.advance() {
            let text = String::from_utf8_lossy(terms.key());
            if !seen.contains(&*text) {
                seen.insert(text.into_owned());
            }
        }
    }
    Ok(seen)
}

#[cfg(test)]
#[path = "store_cap_tests.rs"]
mod tests;
