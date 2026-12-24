//! A span query's tree over the fields the day index stores: `duration`
//! becomes `dur` in nanoseconds, the names of statuses, kinds and
//! `segment` values their codes, an attribute's key has its dots
//! escaped, and a path under `release` or `environment` names the
//! attribute. A raw field of the index, a `*` on a field of whole values,
//! and what a field of whole values cannot run, are refused with what to
//! write instead.

use super::{
    super::{ENVIRONMENT, RELEASE},
    place::tag_field,
};
use crate::logs::store::aggregate::MAX_VALUE_CHARS;
use tantivy::query_grammar::{Delimiter, UserInputAst, UserInputBound, UserInputLeaf};

/// `ast` over the fields the day index has: `duration` becomes `dur` in
/// nanoseconds, and the names of statuses, kinds and `segment` values
/// their codes. A boost is dropped: no span read scores, and the built
/// query is walked for the `release:` and `environment:` leaves
/// (`query_place::put`), which a boost would hide.
pub(super) fn rewrite(ast: UserInputAst) -> Result<UserInputAst, String> {
    Ok(match ast {
        UserInputAst::Clause(group) => UserInputAst::Clause(
            group
                .into_iter()
                .map(|(o, a)| Ok((o, rewrite(a)?)))
                .collect::<Result<_, String>>()?,
        ),
        UserInputAst::Boost(inner, _) => rewrite(*inner)?,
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
    refuse_tag(&leaf)?;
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

/// Why `leaf` on `release` or `environment` is not part of the span
/// query, if it is not. Each is a whole value in exact case, as
/// `service` is, so it takes no `*`, and as a day without the fields
/// answers it by reading each candidate's attributes (`tags::Exact`), it
/// takes no range, pattern or slop either. A value past the 200
/// characters the fields keep matches no span, so it is refused naming
/// the limit.
fn refuse_tag(leaf: &UserInputLeaf) -> Result<(), String> {
    let Some(field) = field_of(leaf).and_then(tag_field) else {
        return Ok(());
    };
    let whole = || {
        format!(
            "{field} matches the whole value, exact case, so it takes no *: write the value out, such as {field}:\"shop@1.5.0\", or search its words with attributes.sentry.{field}:; quoted, {field}:\"1.5*\" matches a value with a star in it"
        )
    };
    let long = |v: &str| v.chars().count() > MAX_VALUE_CHARS;
    let too_long = || {
        format!(
            "{field} keeps the first {MAX_VALUE_CHARS} characters of a value, so a longer one matches nothing: write the first {MAX_VALUE_CHARS}"
        )
    };
    match leaf {
        UserInputLeaf::Literal(l)
            if l.prefix || (l.delimiter == Delimiter::None && l.phrase.contains('*')) =>
        {
            Err(whole())
        }
        UserInputLeaf::Literal(l) if long(&l.phrase) => Err(too_long()),
        UserInputLeaf::Literal(l) if l.slop > 0 => Err(format!(
            "{field} matches the whole value, exact case, so it takes no ~: write the value out, such as {field}:\"shop@1.5.0\", or search its words with attributes.sentry.{field}:"
        )),
        UserInputLeaf::Exists { .. } => Err(format!(
            "{field} takes no :*, span_stats with by: {field} counts the spans without one as missing"
        )),
        UserInputLeaf::Range { .. } | UserInputLeaf::Regex { .. } => Err(format!(
            "{field} matches the whole value, exact case, so it takes no range or pattern: name the values, such as {field}: IN [a b]"
        )),
        UserInputLeaf::Set { elements, .. } if elements.is_empty() => {
            Err(format!("{field}: IN [] names no value"))
        }
        UserInputLeaf::Set { elements, .. } if elements.iter().any(|e| long(e)) => Err(too_long()),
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

/// Keeps a path under `release` or `environment`, such as
/// `release.name`, naming a key of the span's attributes, as it did
/// before a day had fields of those names: the parser would read it as a
/// path inside the field `release`, which holds no object. `release` and
/// `environment` alone name the fields. See "Release and environment as
/// span fast fields" in docs/design.md.
fn keep_as_attribute(leaf: &mut UserInputLeaf) {
    let Some(field) = field_mut(leaf) else {
        return;
    };
    let under = [RELEASE, ENVIRONMENT].into_iter().any(|name| {
        field
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('.'))
    });
    if under {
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

#[cfg(test)]
#[path = "query_rewrite_tests.rs"]
mod tests;
