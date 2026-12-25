//! `release:` and `environment:` leaves held apart while tantivy builds a
//! span query, then put back per kind of day: a term on the field for a
//! day or a cold row with the fields, and [`Exact`] for a day without
//! them. tantivy's parser builds a query only from a tree, and a leaf of
//! a field it cannot run on a day, so each leaf is first a placeholder
//! term on `trace_id`, which no typed query names (`query_rewrite::RAW`),
//! and the built query is walked to swap each one. See "Days and blocks
//! without the fields" in docs/design.md.

use super::{
    super::{ENVIRONMENT, Fields, RELEASE},
    cohort::{analyzer, phrase},
};
use crate::{
    logs::store::text_query::parse_ast,
    traces::tags::{ENVIRONMENT_KEY, Exact, RELEASE_KEY, Unread},
};
use anyhow::{Result, anyhow};
use tantivy::{
    Term,
    query::{AllQuery, BooleanQuery, Query, QueryParser, TermQuery},
    query_grammar::{Delimiter, UserInputAst, UserInputLeaf, UserInputLiteral},
    schema::{IndexRecordOption, Schema},
};

/// A leaf taken out: its field, `release` or `environment`, and the
/// values it takes, one, or each of a set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Tag {
    pub(super) field: &'static str,
    pub(super) values: Vec<String>,
    /// A cohort's set, whose tally keeps its values byte for byte, so on
    /// a day without the fields its candidates need no [`Exact`]: reading
    /// each stored document there and again for the group cost twice.
    pub(super) cohort: bool,
}

impl Tag {
    /// The attribute the value is in on a day without the field.
    fn key(&self) -> &'static str {
        if self.field == RELEASE {
            RELEASE_KEY
        } else {
            ENVIRONMENT_KEY
        }
    }
}

/// The field of the day index `field` names when it is one of the two.
pub(super) fn tag_field(field: &str) -> Option<&'static str> {
    [RELEASE, ENVIRONMENT].into_iter().find(|f| *f == field)
}

/// `ast` with each `release:` and `environment:` leaf a placeholder, and
/// the leaves taken, in the order of their placeholders. A set of values
/// is one leaf, so a day without the fields reads each candidate once.
pub(super) fn take(ast: UserInputAst, tags: &mut Vec<Tag>) -> UserInputAst {
    match ast {
        UserInputAst::Clause(group) => {
            UserInputAst::Clause(group.into_iter().map(|(o, a)| (o, take(a, tags))).collect())
        }
        UserInputAst::Boost(inner, b) => UserInputAst::Boost(Box::new(take(*inner, tags)), b),
        UserInputAst::Leaf(leaf) => match *leaf {
            UserInputLeaf::Literal(l) => match l.field_name.as_deref().and_then(tag_field) {
                Some(field) => placeholder(field, vec![l.phrase], tags),
                None => UserInputAst::Leaf(Box::new(UserInputLeaf::Literal(l))),
            },
            UserInputLeaf::Set {
                field: Some(name),
                elements,
            } if tag_field(&name).is_some() => {
                let field = tag_field(&name).expect("checked by the guard");
                placeholder(field, elements, tags)
            }
            other => UserInputAst::Leaf(Box::new(other)),
        },
    }
}

/// The placeholder of the next leaf, `field` of `values`, which it takes.
fn placeholder(field: &'static str, values: Vec<String>, tags: &mut Vec<Tag>) -> UserInputAst {
    let at = tags.len();
    tags.push(Tag {
        field,
        values,
        cohort: false,
    });
    UserInputAst::Leaf(Box::new(UserInputLeaf::Literal(UserInputLiteral {
        field_name: Some("trace_id".to_owned()),
        phrase: at.to_string(),
        delimiter: Delimiter::DoubleQuotes,
        slop: 0,
        prefix: false,
    })))
}

/// What a placeholder becomes on one kind of day.
pub(super) enum Kind<'s> {
    /// A day with the fields, or a cold row's document: the term.
    Tagged(&'s Schema),
    /// A day without them: [`Exact`] among what the values' phrases
    /// find, built by the parser, telling `unread` what it cannot read;
    /// for a cohort's set, the phrases alone.
    Untagged(&'s QueryParser, &'s Unread),
}

/// `query` with each placeholder of `tags` put back as `kind` asks.
/// An error when one was not found, as it would match nothing.
pub(super) fn put(
    query: &dyn Query,
    tags: &[Tag],
    fields: &Fields,
    kind: &Kind<'_>,
) -> Result<Box<dyn Query>> {
    let leaves = tags
        .iter()
        .map(|t| leaf(t, kind))
        .collect::<Result<Vec<_>>>()?;
    let mut put = 0;
    let out = swap(query, fields, &leaves, &mut put);
    if put != tags.len() {
        return Err(anyhow!(
            "a release or environment filter was lost building the query"
        ));
    }
    Ok(out)
}

/// The query `tag` is on a day of `kind`.
fn leaf(tag: &Tag, kind: &Kind<'_>) -> Result<Box<dyn Query>> {
    Ok(match kind {
        Kind::Tagged(schema) => {
            let field = schema.get_field(tag.field)?;
            let term = |v: &String| -> Box<dyn Query> {
                Box::new(TermQuery::new(
                    Term::from_field_text(field, v),
                    IndexRecordOption::Basic,
                ))
            };
            match tag.values.as_slice() {
                [one] => term(one),
                many => Box::new(BooleanQuery::union(many.iter().map(term).collect())),
            }
        }
        Kind::Untagged(parser, _) if tag.cohort => among(tag, parser)?,
        Kind::Untagged(parser, unread) => Box::new(Exact::new(
            tag.key(),
            tag.values.clone(),
            among(tag, parser)?,
            (*unread).clone(),
        )),
    })
}

/// What finds every span whose attribute holds one of `tag`'s values:
/// the quoted phrases of their words on the attribute, any of them, or
/// every span when one has none.
fn among(tag: &Tag, parser: &QueryParser) -> Result<Box<dyn Query>> {
    let Some(mut words) = analyzer() else {
        return Ok(Box::new(AllQuery));
    };
    let mut phrases = Vec::with_capacity(tag.values.len());
    for value in &tag.values {
        let Some(text) = phrase(value, &mut words) else {
            return Ok(Box::new(AllQuery));
        };
        let leaf = UserInputLeaf::Literal(UserInputLiteral {
            field_name: Some(format!("attributes.{}", tag.key().replace('.', "\\."))),
            phrase: text.to_owned(),
            delimiter: Delimiter::DoubleQuotes,
            slop: 0,
            prefix: false,
        });
        phrases.push(
            parse_ast(parser, UserInputAst::Leaf(Box::new(leaf)))
                .map_err(|e| anyhow!("a release or environment filter: {e}"))?,
        );
    }
    Ok(match phrases.len() {
        1 => phrases.remove(0),
        _ => Box::new(BooleanQuery::union(phrases)),
    })
}

fn swap(
    query: &dyn Query,
    fields: &Fields,
    leaves: &[Box<dyn Query>],
    put: &mut usize,
) -> Box<dyn Query> {
    if let Some(t) = query.downcast_ref::<TermQuery>()
        && t.term().field() == fields.trace_id
        && let Some(at) = t
            .term()
            .value()
            .as_str()
            .and_then(|s| s.parse::<usize>().ok())
        && let Some(leaf) = leaves.get(at)
    {
        *put += 1;
        return leaf.box_clone();
    }
    let Some(b) = query.downcast_ref::<BooleanQuery>() else {
        return query.box_clone();
    };
    let clauses = b
        .clauses()
        .iter()
        .map(|(o, q)| (*o, swap(q.as_ref(), fields, leaves, put)))
        .collect();
    let mut out = BooleanQuery::new(clauses);
    out.set_minimum_number_should_match(b.get_minimum_number_should_match());
    Box::new(out)
}
