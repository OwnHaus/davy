//! `release` and `environment` in a span query name the keys of a span's
//! attributes, as they did before a new day had fields of those names:
//! the same on a new day, a day made before the fields and a cold block.

use super::{
    super::{
        State, rated_untagged,
        tags_tests::DAY,
        tests::{MIDNIGHT, span},
        write_cold,
    },
    By, Kept, Order, Sort, SpanQuery, StatsQuery, search, stats,
};
use crate::{
    logs::store::open_day,
    test_support::scratch,
    traces::{AttrValue, Span, tags},
};
use std::path::{Path, PathBuf};

/// Span 1 has the keys `release` and `environment`, span 2 the span's
/// own release and environment, span 3 a key under `release.`, span 4
/// none.
fn spans() -> Vec<Span> {
    let with = |n: u8, attributes: &[(&str, &str)]| {
        let mut s = span(n, MIDNIGHT + i64::from(n));
        s.attributes = (attributes.iter())
            .map(|(k, v)| ((*k).to_owned(), AttrValue::from(*v)))
            .collect();
        s
    };
    vec![
        with(1, &[("release", "blue"), ("environment", "x")]),
        with(
            2,
            &[(tags::RELEASE_KEY, "blue"), (tags::ENVIRONMENT_KEY, "x")],
        ),
        with(3, &[("release.channel", "beta")]),
        with(4, &[]),
    ]
}

/// A day of [`spans`] made after the upgrade, before it, and turned cold.
fn days() -> [(&'static str, PathBuf); 3] {
    let hot = |name: &str, before: &dyn Fn(&Path)| {
        let root = scratch(name);
        std::fs::create_dir_all(&root).unwrap();
        before(&root);
        let mut state = State::new(root.clone());
        state.add(spans()).unwrap();
        state.close_all().unwrap();
        root
    };
    let cold = scratch("span-query-tags-cold");
    write_cold(&cold, spans(), DAY);
    [
        ("a new day", hot("span-query-tags-new", &|_| {})),
        (
            "a day made before the fields",
            hot("span-query-tags-old", &|root| {
                drop(open_day(root, DAY, rated_untagged()).unwrap());
            }),
        ),
        ("a cold day", cold),
    ]
}

/// A search of every span `text` finds.
fn query(text: &str) -> SpanQuery {
    SpanQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: vec![text.to_owned()],
        order: Order::Newest,
        limit: 100,
        kept: Kept::default(),
    }
}

/// The ids of the spans `text` finds, by search and by span stats.
fn found(root: &Path, text: &str) -> (Vec<u8>, u64) {
    let mut ids: Vec<u8> = search(root, &query(text))
        .unwrap()
        .spans
        .iter()
        .map(|s| s.span_id[0])
        .collect();
    ids.sort_unstable();
    let counted = stats(
        root,
        &StatsQuery {
            project: None,
            since: 0,
            until: i64::MAX,
            text: vec![text.to_owned()],
            by: By::Name,
            sort: Sort::Count,
            top: 10,
            values: Vec::new(),
            kept: Kept::default(),
        },
    )
    .unwrap()
    .total;
    (ids, counted)
}

#[test]
fn release_and_environment_in_a_query_name_attribute_keys_in_every_tier() {
    let cases: [(&str, &[u8]); 6] = [
        ("release:blue", &[1]),
        ("environment:x", &[1]),
        ("release:blue AND environment:x", &[1]),
        ("release: IN [blue green]", &[1]),
        ("attributes.sentry.release:blue", &[2]),
        ("release.channel:beta", &[]),
    ];
    for (tier, root) in days() {
        for (text, want) in cases {
            let (ids, counted) = found(&root, text);
            assert_eq!(ids, want, "{text} on {tier}");
            assert_eq!(counted, want.len() as u64, "{text} counted on {tier}");
        }
        // A range over an attribute's text needs a fast field the
        // attributes lack, so it fails as it did, never runs on a field
        // of the new day.
        let e = search(&root, &query("release:[a TO c]")).unwrap_err();
        assert!(format!("{e:#}").contains("fast fields"), "{tier}: {e:#}");
    }
}
