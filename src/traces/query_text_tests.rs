use super::{Hints, Matcher, check, duration};
use crate::traces::{SpanKind, SpanStatus};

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

#[test]
fn a_wrong_status_kind_or_segment_says_what_it_can_be() {
    let e = |t| format!("{:#}", check(t).unwrap_err());
    assert_eq!(
        e("status:broken"),
        r#"invalid query "status:broken": status is error, ok or unset, not "broken""#
    );
    assert_eq!(
        e("kind:worker"),
        r#"invalid query "kind:worker": kind is unspecified, internal, server, client, producer or consumer, not "worker""#
    );
    assert_eq!(
        e("segment:maybe"),
        r#"invalid query "segment:maybe": segment is true or false, not "maybe""#
    );
    assert_eq!(e("name:(x"), r#"invalid query "name:(x": a syntax error"#);
    check("status:ERROR AND kind:Server").unwrap();
    check("duration:[10ms TO 2s]").unwrap();
}

fn hints_of(text: &str) -> (Hints, bool) {
    let m = Matcher::new(Some(text)).unwrap();
    (m.hints, m.whole)
}

#[test]
fn required_codes_and_durations_become_hints_that_may_be_the_whole_query() {
    let (h, whole) = hints_of("status:error AND segment:true AND duration:>200ms");
    let want = Hints {
        status: Some(SpanStatus::Error),
        kind: None,
        segment: Some(true),
        duration: (200_000_001, u64::MAX),
    };
    assert_eq!((h, whole), (want, true));
    let (h, whole) = hints_of("kind:client AND duration:[1ms TO 1s} AND checkout");
    let want = Hints {
        kind: Some(SpanKind::Client),
        duration: (1_000_000, 999_999_999),
        ..Hints::default()
    };
    assert_eq!((h, whole), (want, false));
    assert_eq!(
        hints_of("duration:250"),
        (
            Hints {
                duration: (250_000_000, 250_000_000),
                ..Hints::default()
            },
            true
        )
    );
}

#[test]
fn terms_side_by_side_or_negated_give_no_hints() {
    assert_eq!(
        hints_of("status:error kind:server"),
        (Hints::default(), false)
    );
    assert_eq!(
        hints_of("checkout -status:error"),
        (Hints::default(), false)
    );
    assert_eq!(
        hints_of("status:error OR duration:>1s"),
        (Hints::default(), false)
    );
    let none = Matcher::new(Some("  ")).unwrap();
    assert_eq!(
        (none.hints, none.whole, none.query().is_none()),
        (Hints::default(), true, true)
    );
}

#[test]
fn a_bound_below_zero_hints_an_empty_range_and_a_star_no_query() {
    let none = Hints {
        duration: (u64::MAX, 0),
        ..Hints::default()
    };
    assert_eq!(hints_of("duration:<0"), (none, true));
    assert_eq!(hints_of("duration:{* TO 0}"), (none, true));
    assert_eq!(hints_of("*"), (Hints::default(), true));
    assert_eq!(hints_of("* AND checkout"), (Hints::default(), false));
}

#[test]
fn a_span_query_nested_past_the_limit_is_refused_before_the_grammar_reads_it() {
    use crate::test_support::{nested, on_serve_stack};
    on_serve_stack(|| {
        assert!(check(&nested(64, "name:checkout")).is_ok());
        for depth in [65, 499, 2_000] {
            let text = nested(depth, "name:checkout");
            assert_eq!(
                format!("{:#}", check(&text).unwrap_err()),
                format!(
                    "invalid query {text:?}: Unsupported query: the query has at most 64 opening parentheses and NOTs together"
                )
            );
        }
    });
}

#[test]
fn fields_the_call_takes_as_arguments_are_refused_in_the_text() {
    for text in [
        "dur:>5",
        "end:[0 TO 9]",
        "trace_id:4bf92f3577b34da6a3ce929d0e0e4736",
        "span_id:00f067aa0ba902b7",
        "parent:00f067aa0ba902b7",
        "project:2",
        "name:checkout OR project:IN [2 3]",
        "NOT project:1",
        "rate:<0.5",
    ] {
        let e = format!("{:#}", check(text).unwrap_err());
        assert!(
            e.contains("is not a field of the span query"),
            "{text}: {e}"
        );
    }
    check("duration:>200ms AND attributes.project:x").unwrap();
}

/// The field of the first leaf of `text` once rewritten.
fn field_after(text: &str) -> String {
    use super::{field_of, grammar, rewrite};
    use tantivy::query_grammar::UserInputAst;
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

#[test]
fn a_star_on_a_whole_value_or_an_attribute_is_refused_with_a_reason() {
    let e = |t| format!("{:#}", check(t).unwrap_err());
    assert_eq!(
        e("name:POST*"),
        r#"invalid query "name:POST*": name matches the whole value, exact case, so it takes no *: write the value out, such as name:"POST /checkout""#
    );
    assert_eq!(
        e(r#"service:"ap"*"#),
        r#"invalid query "service:\"ap\"*": service matches the whole value, exact case, so it takes no *: write the value out, such as name:"POST /checkout""#
    );
    assert_eq!(
        e("op:db*"),
        r#"invalid query "op:db*": op matches the whole value, exact case, so it takes no *: write the value out, such as name:"POST /checkout""#
    );
    assert_eq!(
        e("attributes.http.route:*"),
        r#"invalid query "attributes.http.route:*": an attribute takes no :*, span_stats with by: attributes.<key> counts the spans without the key as missing"#
    );
    check("attributes.user:ali*").unwrap();
    check(r#"name:"POST /checkout""#).unwrap();
}
