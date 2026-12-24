//! What a span search or span stats call matches: the log language over
//! `name`, `service`, `op` and `attributes`, plus `status:error`,
//! `kind:server`, `segment:true` and `duration:>200ms`, which become the
//! codes and nanoseconds the day index stores before tantivy builds the
//! query. A hot day runs the query; a cold block is first narrowed by
//! what the query requires (the hints) on its header and columns, and
//! the rows left run the same query in an index in memory, as a log
//! search's cold rows do (`src/logs/cold_query.rs`). A query the hints
//! say whole, such as `status:error AND segment:true`, needs no index.

use super::{
    super::{
        super::{SpanKind, SpanStatus},
        Fields, StoredSpan,
        cold::{Columns, format::Header},
        has_tags, hex, schema,
    },
    cohort::Cohort,
    rewrite::rewrite,
};
use crate::logs::store::{
    cold::query::{fold, required, unstored},
    text_query::{grammar, parse_ast},
};
use anyhow::{Result, anyhow};
use memchr::memmem::Finder;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tantivy::{
    DocAddress, Index, SingleSegmentIndexWriter, TantivyDocument,
    collector::DocSetCollector,
    directory::RamDirectory,
    query::{Occur, Query, QueryParser, QueryParserError},
    query_grammar::{UserInputAst, UserInputBound, UserInputLeaf},
    schema::{OwnedValue, Schema},
};

/// Memory for the index of one block's candidates, tantivy's least.
const BLOCK_HEAP: usize = 15_000_000;

/// What every match has, from the query's required terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hints {
    pub(super) status: Option<SpanStatus>,
    pub(super) kind: Option<SpanKind>,
    pub(super) segment: Option<bool>,
    /// The least and the most duration, in nanoseconds, both included.
    pub(super) duration: (u64, u64),
}

impl Default for Hints {
    fn default() -> Self {
        Self {
            status: None,
            kind: None,
            segment: None,
            duration: (0, u64::MAX),
        }
    }
}

/// A parsed span query, compiled once for a day index without the
/// release and environment fields and once for a day with them, as
/// tantivy panics on a field past a day's last one.
pub(super) struct Matcher {
    /// For a day without the fields, and for a cold block's rows.
    query: Option<Box<dyn Query>>,
    /// For a day with the fields, when it differs from `query`.
    tagged: Option<Box<dyn Query>>,
    pub(super) hints: Hints,
    /// Whether the hints are all the query asks, so a row that has them
    /// matches.
    pub(super) whole: bool,
    /// Words a matching row holds, ignoring case: one of each list.
    needles: Vec<Vec<Finder<'static>>>,
    unstored: Schema,
    fields: Fields,
}

impl Matcher {
    /// What `text` matches; everything when there is none.
    pub(super) fn new(text: Option<&str>) -> Result<Self> {
        Self::all(text.as_slice())
    }

    /// What matches every one of `parts`; everything when there is none.
    /// Each part is read and limited on its own, so joining a query to the
    /// filters of a call costs it no group of its own and it cannot close
    /// one.
    pub(super) fn all<S: AsRef<str>>(parts: &[S]) -> Result<Self> {
        Self::with(parts, Cohort::default())
    }

    /// As [`all`](Self::all), and `cohort` too: trees built as tantivy's
    /// rather than read from text, so no character of a value in them is
    /// syntax. They are held to no limit of a typed query.
    pub(super) fn with<S: AsRef<str>>(parts: &[S], cohort: Cohort) -> Result<Self> {
        let (day, fields) = schema();
        let unstored = unstored(&day)?;
        let parts: Vec<&str> = parts
            .iter()
            .map(AsRef::as_ref)
            .filter(|t| !t.trim().is_empty())
            .collect();
        if parts.is_empty() && cohort.tree.is_none() && cohort.terms.is_none() {
            return Ok(Self {
                query: None,
                tagged: None,
                hints: Hints::default(),
                whole: true,
                needles: Vec::new(),
                unstored,
                fields,
            });
        }
        let asts = parts.iter().map(|t| read(t)).collect::<Result<Vec<_>>>()?;
        let mut text = parts.join(" AND ");
        let tree = cohort.tree.map(rewrite).transpose();
        let tree = tree.map_err(|e| anyhow!("invalid cohorts: {e}"))?;
        if tree.is_some() || cohort.terms.is_some() {
            text.push_str(if parts.is_empty() {
                "cohorts"
            } else {
                " AND cohorts"
            });
        }
        let invalid = |e: &dyn std::fmt::Display| anyhow!("invalid query {text:?}: {e}");
        let index = Index::create_in_ram(day);
        let words = vec![fields.name, fields.service, fields.op, fields.attributes];
        let parser = QueryParser::for_index(&index, words.clone());
        let parse = |ast| parse_ast(&parser, ast).map_err(|e| invalid(&e));
        let tagged = match cohort.terms {
            Some(terms) => joined(asts.clone(), Some(terms)).map(parse).transpose()?,
            None => None,
        };
        let ast = joined(asts, tree);
        let (hints, whole) = ast.as_ref().map_or((Hints::default(), true), hints);
        let query = ast.map(parse).transpose()?;
        let mut folded = Vec::new();
        let needles = query.as_ref().map_or_else(Vec::new, |q| {
            let lists = required(q.as_ref(), &words).into_iter();
            lists
                .map(|any| {
                    any.into_iter()
                        .map(|w| {
                            folded.clear();
                            fold(w.as_bytes(), &mut folded);
                            Finder::new(&folded).into_owned()
                        })
                        .collect()
                })
                .collect()
        });
        Ok(Self {
            query,
            tagged,
            hints,
            whole,
            needles,
            unstored,
            fields,
        })
    }

    /// The query for a day index of `schema`, none when every span
    /// matches. A day with the release and environment fields gets the
    /// query naming them.
    pub(super) fn query(&self, schema: &Schema) -> Option<Box<dyn Query>> {
        let tagged = self.tagged.as_ref().filter(|_| has_tags(schema));
        tagged.or(self.query.as_ref()).map(|q| q.box_clone())
    }

    /// Whether a block of header `h` may hold a match, by its kind, its
    /// bits and its longest span. Time and project the caller checks.
    pub(super) fn may_match(&self, h: &Header) -> bool {
        use super::super::cold::format::{BlockKind, ERROR, SEGMENT};
        let want = &self.hints;
        // An error block holds failed spans only, a segment block segments
        // that did not fail only.
        let status_ok = match want.status {
            Some(SpanStatus::Error) => h.bits & ERROR != 0,
            Some(_) => h.kind != BlockKind::Errors,
            None => true,
        };
        let segment_ok = match want.segment {
            Some(true) => h.bits & SEGMENT != 0,
            Some(false) => h.kind != BlockKind::Segments,
            None => true,
        };
        status_ok && segment_ok && h.max_duration >= want.duration.0
    }

    /// Whether row `i` of `c` has the hints.
    pub(super) fn has_hints(&self, c: &Columns, i: usize) -> bool {
        let h = &self.hints;
        let d = c.durations[i];
        h.status.is_none_or(|s| c.status(i) == s)
            && h.kind.is_none_or(|k| c.kind(i) == k)
            && h.segment.is_none_or(|s| c.segment(i) == s)
            && (h.duration.0..=h.duration.1).contains(&d)
    }

    /// Whether row `i` of `c`, whose attributes are `raw`, holds a word of
    /// each list the query needs one of. `scratch` is for the folding.
    pub(super) fn may_hold(
        &self,
        c: &Columns,
        i: usize,
        raw: &[u8],
        scratch: &mut Vec<u8>,
    ) -> bool {
        if self.whole || self.needles.is_empty() {
            return true;
        }
        scratch.clear();
        let texts = [
            Some(c.names[i].as_bytes()),
            c.services[i].as_deref().map(str::as_bytes),
            c.ops[i].as_deref().map(str::as_bytes),
            Some(raw),
        ];
        for t in texts.into_iter().flatten() {
            if !fold(t, scratch) {
                return true;
            }
            scratch.push(0);
        }
        self.needles
            .iter()
            .all(|any| any.iter().any(|f| f.find(scratch).is_some()))
    }

    /// The `spans` the query matches, in their order. Each already has the
    /// hints.
    pub(super) fn matching(&self, spans: Vec<StoredSpan>) -> Result<Vec<StoredSpan>> {
        let Some(query) = self
            .query
            .as_ref()
            .filter(|_| !self.whole && !spans.is_empty())
        else {
            return Ok(spans);
        };
        let mut writer: SingleSegmentIndexWriter<TantivyDocument> = Index::builder()
            .schema(self.unstored.clone())
            .single_segment_index_writer(RamDirectory::create(), BLOCK_HEAP)?;
        for s in &spans {
            writer.add_document(stored_document(&self.fields, s))?;
        }
        let index = writer.finalize()?;
        let hits = index
            .reader()?
            .searcher()
            .search(&**query, &DocSetCollector)?;
        let mut keep = vec![false; spans.len()];
        for DocAddress { doc_id, .. } in hits {
            keep[doc_id as usize] = true;
        }
        Ok(spans
            .into_iter()
            .zip(keep)
            .filter(|(_, k)| *k)
            .map(|(s, _)| s)
            .collect())
    }
}

/// The document a stored span came from, as the writer made it.
fn stored_document(f: &Fields, s: &StoredSpan) -> TantivyDocument {
    let mut d = TantivyDocument::default();
    d.add_u64(f.project, s.project_id.cast_unsigned());
    d.add_i64(f.end, s.end);
    d.add_u64(f.dur, s.duration);
    d.add_text(f.trace_id, hex(&s.trace_id));
    d.add_text(f.span_id, hex(&s.span_id));
    if let Some(parent) = s.parent_span_id {
        d.add_text(f.parent, hex(&parent));
    }
    if let Some(service) = &s.service {
        d.add_text(f.service, service);
    }
    d.add_text(f.name, &s.name);
    if let Some(op) = &s.op {
        d.add_text(f.op, op);
    }
    d.add_u64(f.kind, s.kind as u64);
    d.add_u64(f.status, s.status as u64);
    d.add_u64(f.segment, u64::from(s.segment));
    d.add_object(f.attributes, object(&s.attributes));
    d
}

/// `map` as the writer's attributes: tantivy's own conversion from JSON
/// reads a string in RFC 3339 as a date, which the writer never made.
fn object(map: &Map<String, Value>) -> BTreeMap<String, OwnedValue> {
    map.iter().map(|(k, v)| (k.clone(), owned(v))).collect()
}

fn owned(v: &Value) -> OwnedValue {
    match v {
        Value::Null => OwnedValue::Null,
        Value::Bool(b) => OwnedValue::Bool(*b),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => OwnedValue::I64(i),
            (None, Some(u)) => OwnedValue::U64(u),
            _ => OwnedValue::F64(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => OwnedValue::Str(s.clone()),
        Value::Array(items) => OwnedValue::Array(items.iter().map(owned).collect()),
        Value::Object(m) => OwnedValue::Object(object(m).into_iter().collect()),
    }
}

/// The hints of the rewritten `ast`, and whether they are all it asks:
/// the leaves every match has, those of a single term or of `+` (`AND`)
/// at the top. With the log language's `OR` between bare terms, two terms
/// side by side give none.
fn hints(ast: &UserInputAst) -> (Hints, bool) {
    let one;
    let items: &[(Option<Occur>, UserInputAst)] = match ast {
        UserInputAst::Clause(group) => group,
        other => {
            one = [(Some(Occur::Must), other.clone())];
            &one
        }
    };
    let musts = items.iter().any(|(o, _)| *o == Some(Occur::Must));
    let mut h = Hints::default();
    let mut whole = !items.is_empty();
    for (o, a) in items {
        let required = *o == Some(Occur::Must) || (!musts && items.len() == 1 && o.is_none());
        let took = required
            && match a {
                UserInputAst::Leaf(leaf) => hint(&mut h, leaf),
                _ => false,
            };
        whole &= took;
    }
    (h, whole)
}

/// Adds what `leaf` requires to `h`. Whether it is all the leaf asks.
fn hint(h: &mut Hints, leaf: &UserInputLeaf) -> bool {
    let code = |v: &str| v.parse::<u64>().ok();
    match leaf {
        // Every span: no hint, and nothing for the index to decide.
        UserInputLeaf::All => true,
        UserInputLeaf::Literal(l) if !l.prefix => {
            let Some(n) = code(&l.phrase) else {
                return false;
            };
            let n32 = i32::try_from(n).unwrap_or(-1);
            match l.field_name.as_deref() {
                Some("status") => set(&mut h.status, SpanStatus::from_otlp(n32)),
                Some("kind") => set(&mut h.kind, SpanKind::from_otlp(n32)),
                Some("segment") => set(&mut h.segment, n == 1),
                Some("dur") => narrow(h, (n, n)),
                _ => false,
            }
        }
        UserInputLeaf::Range {
            field: Some(f),
            lower,
            upper,
        } if f == "dur" => {
            let low = match lower {
                UserInputBound::Inclusive(v) => code(v),
                UserInputBound::Exclusive(v) => code(v).and_then(|n| n.checked_add(1)),
                UserInputBound::Unbounded => Some(0),
            };
            let high = match upper {
                UserInputBound::Inclusive(v) => code(v),
                // Below zero matches nothing, hot or cold.
                UserInputBound::Exclusive(v) => match code(v) {
                    Some(0) => return narrow(h, (u64::MAX, 0)),
                    n => n.map(|n| n.saturating_sub(1)),
                },
                UserInputBound::Unbounded => Some(u64::MAX),
            };
            low.zip(high).is_some_and(|r| narrow(h, r))
        }
        _ => false,
    }
}

/// Sets `slot` to `v` unless it holds another value, which the index
/// then decides.
fn set<T: PartialEq>(slot: &mut Option<T>, v: T) -> bool {
    if let Some(old) = slot {
        *old == v
    } else {
        *slot = Some(v);
        true
    }
}

fn narrow(h: &mut Hints, (low, high): (u64, u64)) -> bool {
    h.duration = (h.duration.0.max(low), h.duration.1.min(high));
    true
}

/// `text` read by the grammar, its fields rewritten to those the day
/// index stores.
fn read(text: &str) -> Result<UserInputAst> {
    let invalid = |e: &dyn std::fmt::Display| anyhow!("invalid query {text:?}: {e}");
    let ast = grammar(text).map_err(|e| match e {
        QueryParserError::SyntaxError(_) => invalid(&"a syntax error"),
        e => invalid(&e),
    })?;
    rewrite(ast).map_err(|e| invalid(&e))
}

/// `asts` and `tree` as one tree that matches what each does, none when
/// there is none.
fn joined(mut asts: Vec<UserInputAst>, tree: Option<UserInputAst>) -> Option<UserInputAst> {
    asts.extend(tree);
    match asts.len() {
        0 | 1 => asts.pop(),
        _ => Some(UserInputAst::Clause(
            asts.into_iter().map(|a| (Some(Occur::Must), a)).collect(),
        )),
    }
}

/// Why `text` is not a span query, if it is not.
pub fn check(text: &str) -> Result<()> {
    Matcher::new(Some(text)).map(drop)
}

#[cfg(test)]
#[path = "query_text_tests.rs"]
mod tests;
