//! `release:` and `environment:` in a span query match a span's release
//! and environment, a whole value in exact case, the same on a hot day
//! with the fields, one without, a capped one, a cold block of version 3
//! and one of version 2.

use super::{
    super::{
        State, rated_untagged,
        tags_tests::DAY,
        tests::{MIDNIGHT, span},
    },
    By, Kept, Order, Sort, SpanQuery, StatsQuery, bounds,
    deadline::checks_left,
    search, stats,
    stats::tags_tests::days,
    text::{Matcher, check},
};
use crate::{
    logs::store::{aggregate::Key, open_day},
    test_support::scratch,
    traces::{AttrValue, Span, tags},
};
use std::path::Path;

/// A commit hash: one word of 40 bytes, which the attributes' analyzer
/// drops, so a day without the fields reads every span for it.
pub(super) const HASH: &str = "9fceb02d0ae598e95dc970b74767f19372d61af8";

/// Span `n`, named `name`, of `release` and `environment`, `n` ms long.
fn tagged(n: u8, name: &str, release: Option<&str>, environment: Option<&str>) -> Span {
    let mut s = span(n, MIDNIGHT + i64::from(n));
    s.name = name.into();
    s.duration = u64::from(n) * 1_000_000;
    s.attributes = [
        (tags::RELEASE_KEY, release),
        (tags::ENVIRONMENT_KEY, environment),
    ]
    .into_iter()
    .filter_map(|(k, v)| Some((k.to_owned(), AttrValue::from(v?))))
    .collect();
    s
}

/// Releases that share their words, one with no word, a hash, and none
/// but an attribute keyed `release`.
pub(super) fn spans() -> Vec<Span> {
    let mut other = tagged(6, "other", None, None);
    other
        .attributes
        .push(("release".to_owned(), AttrValue::from("blue")));
    vec![
        tagged(1, "job", Some("1.5.0"), Some("production")),
        tagged(2, "job", Some("1.5"), Some("staging")),
        tagged(3, "job", Some("1.5 "), None),
        tagged(4, "job", Some("--"), Some("Production")),
        tagged(5, "job", Some(HASH), None),
        other,
        tagged(7, "job", Some("1.5"), Some("production")),
    ]
}

fn query(text: &str, order: Order, limit: usize) -> SpanQuery {
    SpanQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: vec![text.to_owned()],
        order,
        limit,
        kept: Kept::default(),
    }
}

/// The ids `search_spans` gives for `text`, in its order.
pub(super) fn searched(root: &Path, text: &str, order: Order, limit: usize) -> Vec<u8> {
    let found = search(root, &query(text, order, limit)).unwrap();
    found.spans.iter().map(|s| s.span_id[0]).collect()
}

fn stats_query(text: &str) -> StatsQuery {
    StatsQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: vec![text.to_owned()],
        by: By::Name,
        sort: Sort::Count,
        top: 10,
        values: Vec::new(),
        kept: Kept::default(),
    }
}

/// The spans `span_stats` counts for `text`.
pub(super) fn counted(root: &Path, text: &str) -> u64 {
    stats(root, &stats_query(text)).unwrap().total
}

/// The ids of every span `text` finds, sorted.
pub(super) fn found(root: &Path, text: &str) -> Vec<u8> {
    let mut ids = searched(root, text, Order::Newest, 100);
    ids.sort_unstable();
    ids
}

#[test]
fn release_and_environment_match_a_whole_value_in_exact_case_on_every_kind_of_day() {
    let hash = format!("release:{HASH}");
    let cases: [(&str, &[u8]); 15] = [
        (r#"release:"1.5""#, &[2, 7]),
        (r#"NOT release:"1.5""#, &[1, 3, 4, 5, 6]),
        (r#"name:job AND NOT release:"1.5""#, &[1, 3, 4, 5]),
        (r#"release:"1.5.0" OR name:other"#, &[1, 6]),
        (r#"release:"1.5 ""#, &[3]),
        (r#"release:"--""#, &[4]),
        (&hash, &[5]),
        (r#"release:"1.5.0" OR release:"--""#, &[1, 4]),
        (r#"release: IN ["1.5.0" "--"]"#, &[1, 4]),
        ("environment:production", &[1, 7]),
        ("environment:Production", &[4]),
        (r#"environment:production AND release:"1.5""#, &[7]),
        // The attribute's path searches its words, as before.
        ("attributes.sentry.release:1.5", &[1, 2, 3, 7]),
        ("release:blue", &[]),
        ("attributes.release:blue", &[6]),
    ];
    for (kind, root) in days("span-query-tags", &spans) {
        for (text, want) in cases {
            assert_eq!(found(&root, text), want, "{text} on {kind}");
            assert_eq!(
                counted(&root, text),
                want.len() as u64,
                "{text} counted on {kind}"
            );
        }
    }
}

#[test]
fn search_spans_keeps_its_limit_and_order_on_every_kind_of_day() {
    let text = r#"NOT release:"1.5""#;
    for (kind, root) in days("span-query-tags-order", &spans) {
        assert_eq!(searched(&root, text, Order::Newest, 3), [6, 5, 4], "{kind}");
        assert_eq!(searched(&root, text, Order::Slowest, 2), [6, 5], "{kind}");
        let release = r#"release:"1.5""#;
        assert_eq!(searched(&root, release, Order::Newest, 1), [7], "{kind}");
    }
}

#[test]
fn a_hash_is_a_term_on_a_day_with_the_fields_and_exact_on_one_without() {
    let m = Matcher::new(Some(&format!("release:{HASH}"))).unwrap();
    let with = format!("{:?}", m.query(true).unwrap());
    assert!(with.contains(&format!("Str, \"{HASH}\"")), "{with}");
    assert!(!with.contains("Exact"), "{with}");
    let without = format!("{:?}", m.query(false).unwrap());
    assert!(
        without.contains(&format!(
            "Exact {{ key: \"sentry.release\", values: [\"{HASH}\"]"
        )),
        "{without}"
    );
}

#[test]
fn a_star_a_long_value_and_what_a_whole_value_cannot_run_are_refused() {
    let e = |t: &str| format!("{:#}", check(t).unwrap_err());
    let long = "x".repeat(201);
    for (text, says) in [
        ("release:*", "takes no :*"),
        ("release:1.5*", "takes no *"),
        ("environment:prod*", "takes no *"),
        (&format!("release:{long}") as &str, "first 200 characters"),
        (
            &format!(r#"environment: IN [a "{long}"]"#),
            "first 200 characters",
        ),
        ("release:[a TO c]", "no range or pattern"),
        ("release:/1\\.5.*/", "no range or pattern"),
    ] {
        let e = e(text);
        assert!(e.contains(says), "{text}: {e}");
    }
    assert!(e("release:1.5*").contains(r#"release:"shop@1.5.0""#));
    assert!(e("release:1.5*").contains(r#"release:"1.5*""#));
    for text in [r#"release:"a b"~2"#, r#"environment:"a b"~2"#] {
        assert!(e(text).contains("takes no ~"), "{text}: {}", e(text));
    }
    check(r#"release:"1.5*""#).unwrap();
    check(&format!("release:{}", "x".repeat(200))).unwrap();
    check(r#"release:"1.5" AND NOT environment:production"#).unwrap();
    check("attributes.sentry.release:1.5*").unwrap();
}

/// A release of every kind of value: a number, a float, a bool, an array,
/// the empty string, and one of exactly 200 characters next to a longer
/// one cut to the same 200.
fn values() -> Vec<Span> {
    let long = "ab ".repeat(66) + "ab";
    let value = |n: u8, v: AttrValue| {
        let mut s = tagged(n, "job", None, None);
        s.attributes.push((tags::RELEASE_KEY.to_owned(), v));
        s
    };
    vec![
        value(1, AttrValue::Int(15)),
        value(2, AttrValue::Float(2.0)),
        value(3, AttrValue::Bool(true)),
        value(
            4,
            AttrValue::Array(vec![AttrValue::Int(1), AttrValue::Int(2)]),
        ),
        value(5, AttrValue::from("")),
        value(6, AttrValue::from(long.as_str())),
        value(7, AttrValue::from(format!("{long}cd"))),
        value(8, AttrValue::from("15 ")),
    ]
}

#[test]
fn a_value_not_a_string_empty_or_200_characters_long_matches_on_every_kind_of_day() {
    let long = format!(r#"release:"{}""#, "ab ".repeat(66) + "ab");
    let cases: [(&str, &[u8]); 8] = [
        ("release:15", &[1]),
        (r#"release:"15""#, &[1]),
        ("release:2.0", &[2]),
        ("release:2", &[]),
        ("release:true", &[3]),
        (r#"release:"[1,2]""#, &[4]),
        (r#"release:"""#, &[5]),
        (&long, &[6, 7]),
    ];
    for (kind, root) in days("span-query-tags-values", &values) {
        for (text, want) in cases {
            assert_eq!(found(&root, text), want, "{text} on {kind}");
            assert_eq!(
                counted(&root, text),
                want.len() as u64,
                "{text} counted on {kind}"
            );
        }
    }
}

#[test]
fn a_hash_no_span_holds_stops_at_the_deadline_on_a_day_without_the_fields() {
    let root = scratch("span-query-tags-cut");
    std::fs::create_dir_all(&root).unwrap();
    drop(open_day(&root, DAY, rated_untagged()).unwrap());
    let mut state = State::new(root.clone());
    let mut older = spans();
    let newer = older.split_off(4);
    state.add(older).unwrap();
    state.commit().unwrap();
    state.add(newer).unwrap();
    state.close_all().unwrap();
    let absent = format!("release:{}", "0".repeat(40));
    let read = |looks: Option<usize>| {
        let checks = looks.map(checks_left);
        let s = search(&root, &query(&absent, Order::Newest, 10)).unwrap();
        drop(checks);
        let checks = looks.map(checks_left);
        let c = stats(&root, &stats_query(&absent)).unwrap();
        drop(checks);
        (s.unscanned_to, c.unscanned_to)
    };
    // One look lets the first segment go; the second segment is never
    // read, so the read stops a day short of every span.
    let cut = Some(bounds(DAY).1);
    assert_eq!(read(Some(1)), (cut, cut));
    assert_eq!(read(None), (None, None));
}

/// A day of [`State`] capped past `max` values, its spans the release
/// `a` before the cap and after it, and `b`, which caps it at 1.
fn around_the_cap(name: &str, max: usize) -> std::path::PathBuf {
    let root = scratch(name);
    std::fs::create_dir_all(&root).unwrap();
    let mut state = State::new(root.clone());
    state.max_tags = max;
    let spans = vec![
        tagged(1, "job", Some("a"), Some("production")),
        tagged(2, "job", Some("b"), Some("production")),
        tagged(3, "job", Some("a"), Some("production")),
    ];
    state.add(spans).unwrap();
    state.close_all().unwrap();
    let index = tantivy::Index::open_in_dir(root.join(DAY.to_string())).unwrap();
    let capped = super::super::cap::capped(&index.load_metas().unwrap());
    assert_eq!(capped, max == 1, "{name}");
    root
}

#[test]
fn a_release_on_spans_before_and_after_the_cap_is_found_once_each() {
    let capped = around_the_cap("span-query-tags-around-cap", 1);
    let uncapped = around_the_cap("span-query-tags-around-uncapped", 2);
    for root in [&capped, &uncapped] {
        assert_eq!(found(root, "release:a"), [1, 3]);
        assert_eq!(found(root, "release:b"), [2]);
        assert_eq!(found(root, "NOT release:a"), [2]);
        assert_eq!(counted(root, "release:a"), 2);
        assert_eq!(counted(root, "environment:production"), 3);
    }
    let cohorts = StatsQuery {
        by: By::Release,
        values: ["a", "b"].map(|v| Key::Text(v.into())).to_vec(),
        text: Vec::new(),
        ..stats_query("")
    };
    let groups = |root: &Path| {
        let s = stats(root, &cohorts).unwrap();
        let g: Vec<(String, u64)> = (s.groups.iter())
            .map(|g| (format!("{:?}", g.key), g.count))
            .collect();
        (g, s.total, s.missing)
    };
    let want = groups(&uncapped);
    assert_eq!(want.1, 3);
    assert_eq!(groups(&capped), want);
}
