use super::{super::cohort::cohort, super::stats::By, Hints, Matcher, check};
use crate::{
    logs::store::aggregate::Key,
    traces::{SpanKind, SpanStatus},
};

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
        ..Hints::default()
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
        (none.hints.clone(), none.whole, none.query(true).is_none()),
        (Hints::default(), true, true)
    );
}

#[test]
fn a_bound_below_zero_hints_an_empty_range_and_a_star_no_query() {
    let none = Hints {
        duration: (u64::MAX, 0),
        ..Hints::default()
    };
    assert_eq!(hints_of("duration:<0"), (none.clone(), true));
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

#[test]
fn a_day_with_the_fields_gets_the_terms_of_a_cohort_and_one_without_its_candidates() {
    let values = [Key::Text("shop@1.5.0".into()), Key::Text("42".into())];
    let m = Matcher::with(&["name:job"], cohort(&By::Release, &values)).unwrap();
    let tagged = format!("{:?}", m.query(true).unwrap());
    let untagged = format!("{:?}", m.query(false).unwrap());
    assert!(tagged.contains(r#"Str, "shop@1.5.0""#), "{tagged}");
    assert!(!tagged.contains("Exact"), "{tagged}");
    // The tally keeps a cohort's values byte for byte, so a day without
    // the fields finds the candidates by their words and reads each once.
    assert!(!untagged.contains("Exact"), "{untagged}");
    assert!(untagged.contains(r#"Str, "shop""#), "{untagged}");
    assert!(!untagged.contains(r#"Str, "shop@1.5.0""#), "{untagged}");
    // A typed filter beside a cohort stays exact.
    let typed = Matcher::with(&[r#"release:"1.5""#], cohort(&By::Release, &values)).unwrap();
    let untagged = format!("{:?}", typed.query(false).unwrap());
    let leaf = r#"Exact { key: "sentry.release", values: ["1.5"]"#;
    assert_eq!(untagged.matches("Exact").count(), 1, "{untagged}");
    assert!(untagged.contains(leaf), "{untagged}");
    // Without a field of its own in the query, both kinds of day get the
    // same query; with one, a day without it reads the attributes.
    let m = Matcher::new(Some("name:job")).unwrap();
    let both = [true, false].map(|t| format!("{:?}", m.query(t)));
    assert_eq!(both[0], both[1]);
    let m = Matcher::new(Some(r#"name:job AND release:"1.5""#)).unwrap();
    let both = [true, false].map(|t| format!("{:?}", m.query(t)));
    assert!(both[0].contains(r#"Str, "1.5""#), "{}", both[0]);
    assert!(
        both[1].contains(r#"Exact { key: "sentry.release", values: ["1.5"]"#),
        "{}",
        both[1]
    );
}

#[test]
fn a_cohort_of_release_or_environment_is_decided_by_the_columns_of_a_block_with_them() {
    let values = [Key::Text("shop@1.5.0".into()), Key::Text("a b".into())];
    for by in [By::Release, By::Environment] {
        for text in [&[][..], &["segment:true"][..]] {
            let m = Matcher::with(text, cohort(&by, &values)).unwrap();
            assert!(m.decides(true), "{by:?} {text:?} on a block with TAGS");
            assert!(!m.decides(false), "{by:?} {text:?} on a block without");
        }
        let m = Matcher::with(&["name:job"], cohort(&by, &values)).unwrap();
        assert!(!m.decides(true), "{by:?} with a word");
    }
    // An attribute's cohort is a tree of words, which no column decides.
    let m = Matcher::with(
        &[] as &[&str],
        cohort(&By::Attribute("sentry.release".into()), &values),
    );
    assert!(!m.unwrap().decides(true));
}
