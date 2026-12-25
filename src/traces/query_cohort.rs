//! What span stats read when they keep groups for given values only, as
//! a comparison's cohorts: for an attribute a tree of one quoted term per
//! value, so the index finds the candidate spans, for the release and the
//! environment a set of their whole values, and for projects the
//! projects. The trees are built, never read from text, so
//! no character of a value is syntax. The tally then keeps the values
//! byte for byte. See "Cost bounds" under "Comparing cohorts" and "Days
//! and blocks without the fields" in docs/design.md.

use super::{
    super::{ENVIRONMENT, RELEASE, schema},
    stats::By,
};
use crate::logs::store::aggregate::{Key, MAX_VALUE_CHARS, cut};
use tantivy::{
    Index,
    query::Occur,
    query_grammar::{Delimiter, UserInputAst, UserInputLeaf, UserInputLiteral},
    schema::FieldType,
    tokenizer::{TextAnalyzer, TokenStream as _},
};

/// What a read keeping the groups of `values` only narrows the spans to.
#[derive(Debug, Default)]
pub(super) struct Cohort {
    /// Joined to the query text by `AND`, as a typed filter is.
    pub(super) tree: Option<UserInputAst>,
}

/// The cohort of `values` of `by`: for the release or the environment
/// the set of [`terms`], which the matcher reads as a typed
/// `release: IN [...]`, by term on a day with the fields, by the phrases
/// of its words on one without, where the tally keeps the values byte
/// for byte, and by the column, as a hint, on a cold block
/// with `TAGS`; for an attribute the [`tree`] of its words.
pub(super) fn cohort(by: &By, values: &[Key]) -> Cohort {
    let tree = match by {
        By::Release | By::Environment => terms(by, values),
        _ => tree(by, values),
    };
    Cohort { tree }
}

/// A set of the whole `values` on the field of `by` in a day index, so
/// a value no word finds, such as a commit hash or an array, is found by
/// its term. The field's raw tokenizer makes each value its one term, as
/// the writer did, cut to [`MAX_VALUE_CHARS`] as the writer and the tally
/// cut it. None when `by` has no field of its own or there are no values.
fn terms(by: &By, values: &[Key]) -> Option<UserInputAst> {
    let field = match by {
        By::Release => RELEASE,
        By::Environment => ENVIRONMENT,
        _ => return None,
    };
    let elements = values
        .iter()
        .map(|v| match v {
            Key::Text(v) => Some(cut(v).to_owned()),
            Key::Num(_) => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let leaf = UserInputLeaf::Set {
        field: Some(field.to_owned()),
        elements,
    };
    (!values.is_empty()).then(|| UserInputAst::Leaf(Box::new(leaf)))
}

/// A tree matching every span whose attribute of `by` holds the words of
/// one of `values`, in order: a quoted term matches by words, so `"1.5"`
/// finds `1.5.0` too. None when `by` is no attribute, there are no
/// values, or a value is one no term finds, as its term would match
/// nothing: then every span of the window is read.
fn tree(by: &By, values: &[Key]) -> Option<UserInputAst> {
    let path = by.path()?;
    let mut words = analyzer()?;
    let leaves = values
        .iter()
        .map(|v| {
            let Key::Text(v) = v else {
                return None;
            };
            let leaf = UserInputLeaf::Literal(UserInputLiteral {
                field_name: Some(format!("attributes.{path}")),
                phrase: phrase(v, &mut words)?.to_owned(),
                delimiter: Delimiter::DoubleQuotes,
                slop: 0,
                prefix: false,
            });
            Some((Some(Occur::Should), UserInputAst::Leaf(Box::new(leaf))))
        })
        .collect::<Option<Vec<_>>>()?;
    (!leaves.is_empty()).then_some(UserInputAst::Clause(leaves))
}

/// The projects of `values` when `by` is the project, none else.
pub(super) fn projects(by: &By, values: &[Key]) -> Vec<u64> {
    if *by != By::Project {
        return Vec::new();
    }
    let ids = values.iter().filter_map(|v| match v {
        Key::Num(p) => Some(*p),
        Key::Text(_) => None,
    });
    ids.collect()
}

/// The phrase of `value`'s term, none when no term finds it: when the
/// analyzer `words` keeps no word of it, or it is an array. Span stats
/// show an array as its JSON text, such as `["a","b"]` or `[200]`, but
/// the index keeps each element apart, a number or a bool as a typed
/// term, so no phrase finds the array. Span stats cut a value to
/// [`MAX_VALUE_CHARS`], so one that long may be the start of a longer
/// one, whose last word goes on past the cut: that word is left out of
/// the phrase.
pub(super) fn phrase<'v>(value: &'v str, words: &mut TextAnalyzer) -> Option<&'v str> {
    if value.starts_with('[') {
        return None;
    }
    let value = if value.chars().count() >= MAX_VALUE_CHARS {
        value.trim_end_matches(char::is_alphanumeric)
    } else {
        value
    };
    words.token_stream(value).advance().then_some(value)
}

/// The analyzer of the day index's attributes, from the index's own
/// tokenizers, as the parser of [`super::text::Matcher`] takes them. The
/// default one drops what is not a letter or a digit and words of 40
/// bytes or more, so a full commit hash or a value of punctuation alone
/// keeps no word. Without one no tree is built, so the read takes every
/// span and the tally decides.
pub(super) fn analyzer() -> Option<TextAnalyzer> {
    let (day, f) = schema();
    let name = match day.get_field_entry(f.attributes).field_type() {
        FieldType::JsonObject(o) => o.get_text_indexing_options()?.tokenizer().to_owned(),
        _ => return None,
    };
    Index::create_in_ram(day).tokenizers().get(&name)
}

#[cfg(test)]
#[path = "query_cohort_tests.rs"]
mod tests;
