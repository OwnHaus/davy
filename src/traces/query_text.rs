//! What a span search or span stats call matches: the log language over
//! `name`, `service`, `op` and `attributes`, plus `status:error`,
//! `kind:server`, `segment:true` and `duration:>200ms`, which become the
//! codes and nanoseconds the day index stores before tantivy builds the
//! query. A hot day runs the query; a cold block is first narrowed by
//! what the query requires (the hints) on its header and columns, and
//! the rows left run the same query in an index in memory, as a log
//! search's cold rows do (`src/logs/cold_query.rs`). A query the hints
//! say whole, such as `status:error AND segment:true`, needs no index.

pub(super) use super::hints::Hints;
use super::{
    super::{
        super::SpanStatus,
        Fields, StoredSpan, Tags,
        cold::{Columns, format::Header},
        hex, schema,
    },
    cohort::Cohort,
    hints::hints,
    place::{Kind, put, take},
    rewrite::rewrite,
};
use crate::logs::store::{
    cold::query::{fold, required, unstored},
    text_query::{grammar, parse_ast},
};
use crate::traces::tags::Unread;
use anyhow::{Result, anyhow};
use memchr::memmem::Finder;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tantivy::{
    DocAddress, Index, SingleSegmentIndexWriter, TantivyDocument,
    collector::DocSetCollector,
    directory::RamDirectory,
    query::{Occur, Query, QueryParser, QueryParserError},
    query_grammar::UserInputAst,
    schema::{OwnedValue, Schema},
};

/// The parts `asts` and the cohort `tree` built by `parser` as one query
/// matching each, with each `release:` and `environment:` leaf put back
/// as `kind` asks; an error names the query `text`.
fn compile(
    (parser, fields, text): (&QueryParser, &Fields, &str),
    (asts, tree): (Vec<UserInputAst>, Option<UserInputAst>),
    kind: &Kind<'_>,
) -> Result<Option<Box<dyn Query>>> {
    let invalid = |e: &dyn std::fmt::Display| anyhow!("invalid query {text:?}: {e}");
    let mut tags = Vec::new();
    let asts = asts.into_iter().map(|a| take(a, &mut tags)).collect();
    let typed = tags.len();
    let tree = tree.map(|t| take(t, &mut tags));
    for tag in &mut tags[typed..] {
        tag.cohort = true;
    }
    let Some(ast) = joined(asts, tree) else {
        return Ok(None);
    };
    let q = parse_ast(parser, ast).map_err(|e| invalid(&e))?;
    if tags.is_empty() {
        return Ok(Some(q));
    }
    put(q.as_ref(), &tags, fields, kind)
        .map(Some)
        .map_err(|e| invalid(&e))
}

/// The words a row matching `query` holds, ignoring case: one of each
/// list, of the fields `words`.
fn needles(query: &dyn Query, words: &[tantivy::schema::Field]) -> Vec<Vec<Finder<'static>>> {
    let mut folded = Vec::new();
    required(query, words)
        .into_iter()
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
}

/// Memory for the index of one block's candidates, tantivy's least.
const BLOCK_HEAP: usize = 15_000_000;

/// A parsed span query, compiled once for a day index without the
/// release and environment fields and once for a day with them, as
/// tantivy panics on a field past a day's last one.
pub(super) struct Matcher {
    /// For a day with the fields, and for a cold block's rows, whose
    /// documents [`stored_document`] gives the fields.
    query: Option<Box<dyn Query>>,
    /// For a day without the fields, where `release:` and `environment:`
    /// are [`crate::traces::tags::Exact`].
    untagged: Option<Box<dyn Query>>,
    /// What [`Self::untagged`] could not read.
    unread: Unread,
    pub(super) hints: Hints,
    /// Whether the hints are all the query asks, so a row that has them
    /// matches, on a block that holds the release and environment columns.
    /// See [`decides`](Self::decides).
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
        if parts.is_empty() && cohort.tree.is_none() {
            return Ok(Self {
                query: None,
                untagged: None,
                unread: Unread::default(),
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
        if tree.is_some() {
            text.push_str(if parts.is_empty() {
                "cohorts"
            } else {
                " AND cohorts"
            });
        }
        let index = Index::create_in_ram(day.clone());
        let words = vec![fields.name, fields.service, fields.op, fields.attributes];
        let parser = QueryParser::for_index(&index, words.clone());
        let (hints, whole) = joined(asts.clone(), tree.clone())
            .as_ref()
            .map_or((Hints::default(), true), hints);
        let unread = Unread::default();
        let built = (&parser, &fields, text.as_str());
        let parts = (asts.clone(), tree.clone());
        let untagged = compile(built, parts, &Kind::Untagged(&parser, &unread))?;
        let query = compile(built, (asts, tree), &Kind::Tagged(&day))?;
        let needles = query
            .as_ref()
            .map_or_else(Vec::new, |q| needles(q.as_ref(), &words));
        Ok(Self {
            query,
            untagged,
            unread,
            hints,
            whole,
            needles,
            unstored,
            fields,
        })
    }

    /// An error when the query for a day without the fields could not
    /// read a span's stored document, for the read that ran it.
    pub(super) fn unread(&self) -> Result<()> {
        self.unread.check()
    }

    /// The query for a day index, none when every span matches. A day
    /// whose release and environment fields a read takes (`tagged`) gets
    /// the query naming them.
    pub(super) fn query(&self, tagged: bool) -> Option<Box<dyn Query>> {
        let query = if tagged { &self.query } else { &self.untagged };
        query.as_ref().map(|q| q.box_clone())
    }

    /// Whether the hints decide a row of a block that holds the release
    /// and environment columns when `tags`, so no row needs the index in
    /// memory. A block without them cannot decide a hint of either.
    pub(super) fn decides(&self, tags: bool) -> bool {
        self.whole && (tags || !self.hints.tagged())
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
        self.hints.has(c, i)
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
        if self.decides(c.releases.is_some()) || self.needles.is_empty() {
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

    /// The `spans` the query matches, in their order, of a block that
    /// holds the release and environment columns when `tags`. Each already
    /// has the hints.
    pub(super) fn matching(&self, spans: Vec<StoredSpan>, tags: bool) -> Result<Vec<StoredSpan>> {
        let Some(query) = self
            .query
            .as_ref()
            .filter(|_| !self.decides(tags) && !spans.is_empty())
        else {
            return Ok(spans);
        };
        let mut writer: SingleSegmentIndexWriter<TantivyDocument> = Index::builder()
            .schema(self.unstored.clone())
            .single_segment_index_writer(RamDirectory::create(), BLOCK_HEAP)?;
        let tags = Tags::of(&self.unstored);
        for s in &spans {
            writer.add_document(stored_document(&self.fields, tags, s))?;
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

/// The document a stored span came from, as the writer made it on a day
/// with the release and environment fields of `tags`.
fn stored_document(f: &Fields, tags: Option<Tags>, s: &StoredSpan) -> TantivyDocument {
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
    let attributes = object(&s.attributes);
    if let Some(tags) = tags {
        tags.add(&mut d, &attributes);
    }
    d.add_object(f.attributes, attributes);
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
