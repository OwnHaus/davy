use super::{duration, field_of, rewrite};
use crate::logs::store::text_query::grammar;
use tantivy::query_grammar::UserInputAst;

#[test]
fn a_duration_reads_its_unit_and_milliseconds_without_one() {
    let read = |t| duration(t).unwrap();
    assert_eq!(read("250ns"), 250);
    assert_eq!(read("3us"), 3_000);
    assert_eq!(read("3µs"), 3_000);
    assert_eq!(read("200"), 200_000_000);
    assert_eq!(read("1.5ms"), 1_500_000);
    assert_eq!(read("2s"), 2_000_000_000);
    assert_eq!(read("1m"), 60_000_000_000);
    assert_eq!(read("1h"), 3_600_000_000_000);
    assert_eq!(read("0"), 0);
    let e = duration("2d").unwrap_err();
    assert_eq!(
        e,
        r#"a duration is a number and ns, us, ms, s, m or h, not "2d""#
    );
    assert_eq!(
        duration("9999999999h").unwrap_err(),
        r#"a duration out of range: "9999999999h""#
    );
}

/// The field of the first leaf of `text` once rewritten.
fn field_after(text: &str) -> String {
    fn first(ast: &UserInputAst) -> String {
        match ast {
            UserInputAst::Leaf(l) => field_of(l).unwrap_or_default().to_owned(),
            UserInputAst::Clause(group) => first(&group[0].1),
            UserInputAst::Boost(inner, _) => first(inner),
        }
    }
    first(&rewrite(grammar(text).unwrap()).unwrap())
}

#[test]
fn an_attribute_key_has_its_dots_escaped_once() {
    assert_eq!(
        field_after(r#"attributes.http.route:"/cart""#),
        r"attributes.http\.route"
    );
    assert_eq!(
        field_after(r"attributes.http\.route:cart"),
        r"attributes.http\.route"
    );
    assert_eq!(
        field_after("attributes.http.response.status_code:[500 TO 599]"),
        r"attributes.http\.response\.status_code"
    );
    assert_eq!(
        field_after("attributes.db.system: IN [postgresql mysql]"),
        r"attributes.db\.system"
    );
    assert_eq!(field_after("attributes.user:alice"), "attributes.user");
    assert_eq!(field_after("name:checkout"), "name");
}
