//! How the text of a log search becomes a tantivy query, the same for a
//! day index, a cold block and pattern examples.
//!
//! Tantivy's grammar reads `a AND NOT b` as `+a +(-b)`: a required group
//! that only excludes. Tantivy matches no document with such a group, so
//! the whole query matched nothing, while `a NOT b`, read as `a -b`,
//! worked. Here a group that only excludes means everything but what it
//! excludes, as a reader means it. A required one hands its exclusions to
//! the group around it, so `+a +(-b)` runs as `+a -b`; any other gets `*`
//! beside them. A query of exclusions alone, such as `NOT service:noisy`,
//! gets `*` too: every search bounds it by its time window.

use tantivy::{
    query::{BooleanQuery, Occur, Query, QueryParser, QueryParserError},
    query_grammar::{self, UserInputAst, UserInputLeaf},
};

type Group = Vec<(Option<Occur>, UserInputAst)>;

/// Characters the text of a log search from the web UI or an MCP tool has
/// at most.
pub const MAX_QUERY: usize = 1_000;

/// Opening parentheses and `NOT`s a query holds at most. Each is a level
/// of recursion in tantivy's grammar, in the passes over its tree here
/// and in tantivy's query build, and a thread out of stack aborts the
/// whole server: 300 nested groups did on a 2 MiB thread in a debug build,
/// 1,800 in a release one. They count wherever they stand, in a phrase
/// too. Counting only the open ones would need to read every phrase,
/// regex and escape exactly as tantivy does, and a `)` read wrong would
/// hide a level; the count of all of them bounds the depth whatever the
/// reading.
pub const MAX_NESTING: usize = 64;

/// Why `text` is longer or nests deeper than a search from the web UI or
/// an MCP tool takes, if it is.
pub fn check_limits(text: &str) -> Result<(), String> {
    if text.chars().count() > MAX_QUERY {
        return Err(format!("the query has at most {MAX_QUERY} characters"));
    }
    check_nesting(text)
}

fn check_nesting(text: &str) -> Result<(), String> {
    let groups = text.matches('(').count();
    // The grammar reads `NOT` as an operator when whitespace follows it.
    let nots = text
        .match_indices("NOT")
        .filter(|(at, _)| text[at + 3..].starts_with([' ', '\t', '\r', '\n']))
        .count();
    if groups + nots > MAX_NESTING {
        return Err(format!(
            "the query has at most {MAX_NESTING} opening parentheses and NOTs together"
        ));
    }
    Ok(())
}

/// `text` read by tantivy's grammar, refused before that when it holds
/// more than [`MAX_NESTING`] opening parentheses and `NOT`s. Every query
/// text is parsed here, so a query stored before the limit fails here too.
pub(crate) fn grammar(text: &str) -> Result<UserInputAst, QueryParserError> {
    check_nesting(text).map_err(QueryParserError::UnsupportedQuery)?;
    query_grammar::parse_query(text)
        .map_err(|query_grammar::Error| QueryParserError::SyntaxError(text.to_owned()))
}

/// `text` as `parser` reads it, but with each group that only excludes
/// matching everything else. Refused when a group still only excludes,
/// because tantivy dropped its other terms as they hold no word, such as
/// `(NOT a "!!")`: it would match nothing.
pub(super) fn parse_text(
    parser: &QueryParser,
    text: &str,
) -> Result<Box<dyn Query>, QueryParserError> {
    parse_ast(parser, grammar(text)?)
}

/// As [`parse_text`], from a query already parsed by tantivy's grammar,
/// which a span query rewrites first.
pub(crate) fn parse_ast(
    parser: &QueryParser,
    ast: UserInputAst,
) -> Result<Box<dyn Query>, QueryParserError> {
    let query = parser.build_query_from_user_input_ast(bound(ast))?;
    if excludes_alone(query.as_ref()) {
        return Err(QueryParserError::UnsupportedQuery(
            "a group only excludes once its terms without a word are dropped, so it would match nothing".to_owned(),
        ));
    }
    Ok(query)
}

/// `ast` with no group that only excludes.
fn bound(ast: UserInputAst) -> UserInputAst {
    match ast {
        UserInputAst::Clause(group) => UserInputAst::Clause(bound_group(group)),
        UserInputAst::Boost(inner, boost) => UserInputAst::Boost(Box::new(bound(*inner)), boost),
        leaf @ UserInputAst::Leaf(_) => leaf,
    }
}

fn bound_group(group: Group) -> Group {
    let mut out = Vec::with_capacity(group.len());
    let mut lifted = false;
    for (occur, child) in group {
        match child {
            UserInputAst::Clause(inner) if occur == Some(Occur::Must) && only_excludes(&inner) => {
                lifted = true;
                out.extend(inner.into_iter().map(|(o, c)| (o, bound(c))));
            }
            child => out.push((occur, bound(child))),
        }
    }
    // Without a required term the optional ones would turn required, and
    // a group of exclusions alone matches nothing: `*` stands for the
    // group the exclusions came from.
    let required = out.iter().any(|(o, _)| *o == Some(Occur::Must));
    if !required && (lifted || only_excludes(&out)) {
        let all = UserInputAst::Leaf(Box::new(UserInputLeaf::All));
        out.push((Some(Occur::Must), all));
    }
    out
}

fn only_excludes(group: &[(Option<Occur>, UserInputAst)]) -> bool {
    !group.is_empty() && group.iter().all(|(o, _)| *o == Some(Occur::MustNot))
}

/// Whether a boolean query in `q` holds exclusions alone. A boost hides
/// its query, but [`bound`] left none there that the grammar could see.
fn excludes_alone(q: &dyn Query) -> bool {
    let Some(b) = q.downcast_ref::<BooleanQuery>() else {
        return false;
    };
    let clauses = b.clauses();
    (!clauses.is_empty() && clauses.iter().all(|(o, _)| *o == Occur::MustNot))
        || clauses.iter().any(|(_, c)| excludes_alone(c.as_ref()))
}
