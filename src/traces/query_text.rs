//! What a span search or span stats call matches: the log language over
//! `name`, `service`, `op` and `attributes`, plus `status:error`,
//! `kind:server`, `segment:true` and `duration:>200ms`, which become the
//! codes and nanoseconds the day index stores before tantivy builds the
//! query. A hot day runs the query; a cold block is first narrowed by
//! what the query requires (the hints) on its header and columns, and
//! the rows left run the same query in an index in memory, as a log
//! search's cold rows do (`src/logs/cold_query.rs`). A query the hints
//! say whole, such as `status:error AND segment:true`, needs no index.

use super::super::{
    super::{SpanKind, SpanStatus},
    ENVIRONMENT, Fields, RELEASE, StoredSpan,
    cold::{Columns, format::Header},
    hex, schema,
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
    query_grammar::{Delimiter, UserInputAst, UserInputBound, UserInputLeaf},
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

/// A parsed span query.
pub(super) struct Matcher {
    query: Option<Box<dyn Query>>,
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
        Self::with(parts, None)
    }

    /// As [`all`](Self::all), and `tree` too when given: a query built as
    /// tantivy's tree rather than read from text, so no character of a
    /// value in it is syntax. It is held to no limit of a typed query.
    pub(super) fn with<S: AsRef<str>>(parts: &[S], tree: Option<UserInputAst>) -> Result<Self> {
        let (day, fields) = schema();
        let unstored = unstored(&day)?;
        let parts: Vec<&str> = parts
            .iter()
            .map(AsRef::as_ref)
            .filter(|t| !t.trim().is_empty())
            .collect();
        if parts.is_empty() && tree.is_none() {
            return Ok(Self {
                query: None,
                hints: Hints::default(),
                whole: true,
                needles: Vec::new(),
                unstored,
                fields,
            });
        }
        let mut asts = parts.iter().map(|t| read(t)).collect::<Result<Vec<_>>>()?;
        let mut text = parts.join(" AND ");
        if let Some(tree) = tree {
            asts.push(rewrite(tree).map_err(|e| anyhow!("invalid cohorts: {e}"))?);
            text.push_str(if parts.is_empty() {
                "cohorts"
            } else {
                " AND cohorts"
            });
        }
        let ast = if asts.len() == 1 {
            asts.remove(0)
        } else {
            UserInputAst::Clause(asts.into_iter().map(|a| (Some(Occur::Must), a)).collect())
        };
        let invalid = |e: &dyn std::fmt::Display| anyhow!("invalid query {text:?}: {e}");
        let (hints, whole) = hints(&ast);
        let index = Index::create_in_ram(day);
        let words = vec![fields.name, fields.service, fields.op, fields.attributes];
        let parser = QueryParser::for_index(&index, words.clone());
        let query = parse_ast(&parser, ast).map_err(|e| invalid(&e))?;
        let mut folded = Vec::new();
        let needles = required(query.as_ref(), &words)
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
            .collect();
        Ok(Self {
            query: Some(query),
            hints,
            whole,
            needles,
            unstored,
            fields,
        })
    }

    /// The query for a day index, none when every span matches.
    pub(super) fn query(&self) -> Option<Box<dyn Query>> {
        self.query.as_ref().map(|q| q.box_clone())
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

/// `ast` over the fields the day index has: `duration` becomes `dur` in
/// nanoseconds, and the names of statuses, kinds and `segment` values
/// their codes.
fn rewrite(ast: UserInputAst) -> Result<UserInputAst, String> {
    Ok(match ast {
        UserInputAst::Clause(group) => UserInputAst::Clause(
            group
                .into_iter()
                .map(|(o, a)| Ok((o, rewrite(a)?)))
                .collect::<Result<_, String>>()?,
        ),
        UserInputAst::Boost(inner, b) => UserInputAst::Boost(Box::new(rewrite(*inner)?), b),
        UserInputAst::Leaf(leaf) => UserInputAst::Leaf(Box::new(rewrite_leaf(*leaf)?)),
    })
}

/// Fields of the day index a query does not name: the call takes the
/// project and the window as arguments, and a trace by its id is a
/// lookup, so a field here could only widen or bypass them. The rate is
/// a fast field a cold block's rows do not hold as a field, so a query
/// on it could not mean the same in both tiers.
const RAW: [&str; 7] = [
    "dur", "end", "trace_id", "span_id", "parent", "project", "rate",
];

/// The field `leaf` names, when it names one.
fn field_of(leaf: &UserInputLeaf) -> Option<&str> {
    match leaf {
        UserInputLeaf::Literal(l) => l.field_name.as_deref(),
        UserInputLeaf::Range { field, .. }
        | UserInputLeaf::Set { field, .. }
        | UserInputLeaf::Regex { field, .. } => field.as_deref(),
        UserInputLeaf::Exists { field } => Some(field),
        UserInputLeaf::All => None,
    }
}

fn rewrite_leaf(mut leaf: UserInputLeaf) -> Result<UserInputLeaf, String> {
    refuse(&leaf)?;
    escape_key(&mut leaf);
    keep_as_attribute(&mut leaf);
    Ok(match leaf {
        UserInputLeaf::Literal(mut l) => {
            if let Some(field) = l.field_name.as_deref().and_then(Coded::of) {
                l.phrase = field.code(&l.phrase)?;
                l.field_name = Some(field.name().to_owned());
            }
            UserInputLeaf::Literal(l)
        }
        UserInputLeaf::Range {
            field: Some(name),
            lower,
            upper,
        } if Coded::of(&name).is_some() => {
            let field = Coded::of(&name).expect("checked by the guard");
            let bound = |b| match b {
                UserInputBound::Inclusive(v) => field.code(&v).map(UserInputBound::Inclusive),
                UserInputBound::Exclusive(v) => field.code(&v).map(UserInputBound::Exclusive),
                UserInputBound::Unbounded => Ok(UserInputBound::Unbounded),
            };
            UserInputLeaf::Range {
                field: Some(field.name().to_owned()),
                lower: bound(lower)?,
                upper: bound(upper)?,
            }
        }
        UserInputLeaf::Set {
            field: Some(name),
            elements,
        } if Coded::of(&name).is_some() => {
            let field = Coded::of(&name).expect("checked by the guard");
            UserInputLeaf::Set {
                field: Some(field.name().to_owned()),
                elements: elements
                    .iter()
                    .map(|e| field.code(e))
                    .collect::<Result<_, _>>()?,
            }
        }
        UserInputLeaf::Exists { field } if field == "duration" => UserInputLeaf::Exists {
            field: "dur".to_owned(),
        },
        other => other,
    })
}

/// Why `leaf` is not part of the span query, if it is not: a raw field,
/// a `*` on a field that holds whole values, or an attribute's `*`.
fn refuse(leaf: &UserInputLeaf) -> Result<(), String> {
    let Some(field) = field_of(leaf) else {
        return Ok(());
    };
    if RAW.contains(&field) {
        return Err(format!(
            "{field} is not a field of the span query: use duration:>200ms for a duration, the project, since and until arguments for those, and get_trace for a trace by id"
        ));
    }
    match leaf {
        // A bare word with a * is one term with the *, which no whole
        // value has; a quoted one with a * after it is a phrase prefix,
        // which a field of whole values cannot run.
        UserInputLeaf::Literal(l)
            if ["name", "service", "op"].contains(&field)
                && (l.prefix || (l.delimiter == Delimiter::None && l.phrase.contains('*'))) =>
        {
            Err(format!(
                "{field} matches the whole value, exact case, so it takes no *: write the value out, such as name:\"POST /checkout\""
            ))
        }
        UserInputLeaf::Exists { .. } if field.split('.').next() == Some("attributes") => Err(
            "an attribute takes no :*, span_stats with by: attributes.<key> counts the spans without the key as missing"
                .to_owned(),
        ),
        _ => Ok(()),
    }
}

/// Escapes the dots of an attribute's key in the field `leaf` names.
/// Span attributes are one flat map, so `attributes.http.route` names the
/// key `http.route`, which the index, without `expand_dots`, reads as
/// `attributes.http\.route`. A dot already escaped stays as it is.
fn escape_key(leaf: &mut UserInputLeaf) {
    let Some(field) = field_mut(leaf) else {
        return;
    };
    let Some(key) = field.strip_prefix("attributes.") else {
        return;
    };
    let mut out = String::with_capacity(field.len() + 8);
    out.push_str("attributes.");
    let mut escaping = false;
    for c in key.chars() {
        if c == '.' && !escaping {
            out.push('\\');
        }
        escaping = c == '\\' && !escaping;
        out.push(c);
    }
    *field = out;
}

/// Keeps `release` and `environment`, and a path under either, naming
/// the span's attributes, as they did before a new day had fields of
/// those names: the parser reads a field the schema lacks as a key of
/// `attributes`, its default JSON field. Without this, `release:blue`
/// would be a term of the new field, which a day made before it lacks,
/// and a cold row's document has not. See "Release and environment as
/// span fast fields" in docs/design.md.
fn keep_as_attribute(leaf: &mut UserInputLeaf) {
    let Some(field) = field_mut(leaf) else {
        return;
    };
    let tag = [RELEASE, ENVIRONMENT].into_iter().any(|name| {
        field
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    });
    if tag {
        field.insert_str(0, "attributes.");
    }
}

/// The field `leaf` names, to change, when it names one.
fn field_mut(leaf: &mut UserInputLeaf) -> Option<&mut String> {
    match leaf {
        UserInputLeaf::Literal(l) => l.field_name.as_mut(),
        UserInputLeaf::Range { field, .. }
        | UserInputLeaf::Set { field, .. }
        | UserInputLeaf::Regex { field, .. } => field.as_mut(),
        UserInputLeaf::Exists { field } => Some(field),
        UserInputLeaf::All => None,
    }
}

/// A field whose values a query names and the index stores as numbers.
#[derive(Clone, Copy)]
enum Coded {
    Status,
    Kind,
    Segment,
    Duration,
}

impl Coded {
    fn of(field: &str) -> Option<Self> {
        Some(match field {
            "status" => Self::Status,
            "kind" => Self::Kind,
            "segment" => Self::Segment,
            "duration" => Self::Duration,
            _ => return None,
        })
    }

    /// The field of the day index.
    fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Kind => "kind",
            Self::Segment => "segment",
            Self::Duration => "dur",
        }
    }

    /// The number the index stores for `value`.
    fn code(self, value: &str) -> Result<String, String> {
        let v = value.to_ascii_lowercase();
        let code = match (self, v.as_str()) {
            (Self::Status, "unset") | (Self::Kind, "unspecified") | (Self::Segment, "false") => 0,
            (Self::Status, "ok") | (Self::Kind, "internal") | (Self::Segment, "true") => 1,
            (Self::Status, "error") | (Self::Kind, "server") => 2,
            (Self::Kind, "client") => 3,
            (Self::Kind, "producer") => 4,
            (Self::Kind, "consumer") => 5,
            (Self::Duration, _) => return duration(&v).map(|ns| ns.to_string()),
            (Self::Status, _) => {
                return Err(format!("status is error, ok or unset, not {value:?}"));
            }
            (Self::Kind, _) => {
                return Err(format!(
                    "kind is unspecified, internal, server, client, producer or consumer, not {value:?}"
                ));
            }
            (Self::Segment, _) => return Err(format!("segment is true or false, not {value:?}")),
        };
        Ok(code.to_string())
    }
}

/// `text` in nanoseconds: a number and a unit of `ns`, `us`, `µs`, `ms`,
/// `s`, `m` or `h`, milliseconds without one.
fn duration(text: &str) -> Result<u64, String> {
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let scale: f64 = match unit {
        "ns" => 1.0,
        "us" | "µs" => 1e3,
        "" | "ms" => 1e6,
        "s" => 1e9,
        "m" => 60e9,
        "h" => 3_600e9,
        _ => {
            return Err(format!(
                "a duration is a number and ns, us, ms, s, m or h, not {text:?}"
            ));
        }
    };
    let n: f64 = number.parse().map_err(|_not_a_number| {
        format!("a duration is a number and ns, us, ms, s, m or h, not {text:?}")
    })?;
    let ns = (n * scale).round();
    if !(0.0..=1.8e19).contains(&ns) {
        return Err(format!("a duration out of range: {text:?}"));
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked to lie in 0..=1.8e19 above, under u64::MAX"
    )]
    Ok(ns as u64)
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

/// Why `text` is not a span query, if it is not.
pub fn check(text: &str) -> Result<()> {
    Matcher::new(Some(text)).map(drop)
}

#[cfg(test)]
#[path = "query_text_tests.rs"]
mod tests;
