//! Span stats by a span's release or environment give the same answer,
//! byte for byte, on a day with the fields, a day made before them, a
//! capped day, a cold block with the columns and one without, for every
//! spelling.

use super::{
    super::{
        super::{
            State,
            cap::{MAX_TAG_VALUES, capped},
            cold::turn::tests::as_version,
            rated_untagged,
            tags_tests::{DAY, spans},
            tests::{MIDNIGHT, span},
            write_cold,
        },
        Stats,
    },
    By, Kept, MAX_GROUPS, Sort, StatsQuery, stats,
};
use crate::{
    logs::store::{aggregate::Key, open_day},
    test_support::scratch,
    traces::{AttrValue, Span, tags},
};
use std::path::{Path, PathBuf};

/// The kinds of day, each holding `spans`: made after the upgrade, made
/// before it, capped at its second release or environment, turned cold
/// in a file of version 3 and in one of version 2.
pub(in crate::traces::store) fn days(
    name: &str,
    spans: &dyn Fn() -> Vec<Span>,
) -> [(&'static str, PathBuf); 5] {
    let hot = |kind: &str, max: usize, before: &dyn Fn(&Path)| {
        let root = scratch(&format!("{name}-{kind}"));
        std::fs::create_dir_all(&root).unwrap();
        before(&root);
        let mut state = State::new(root.clone());
        state.max_tags = max;
        state.add(spans()).unwrap();
        state.close_all().unwrap();
        // Capped when the spans hold a second release.
        let releases: std::collections::HashSet<String> = (spans().iter())
            .flat_map(|s| s.attributes.iter().filter(|(k, _)| k == tags::RELEASE_KEY))
            .map(|(_, v)| format!("{v:?}"))
            .collect();
        let index = tantivy::Index::open_in_dir(root.join(DAY.to_string())).unwrap();
        let want = max == 1 && releases.len() > 1;
        assert_eq!(capped(&index.load_metas().unwrap()), want, "{kind}");
        root
    };
    let cold = |kind: &str, version: Option<u32>| {
        let root = scratch(&format!("{name}-{kind}"));
        write_cold(&root, spans(), DAY);
        if let Some(v) = version {
            assert!(as_version(&root, DAY, v) > 0);
        }
        root
    };
    [
        ("a day with the fields", hot("new", MAX_TAG_VALUES, &|_| {})),
        (
            "a day made before the fields",
            hot("old", MAX_TAG_VALUES, &|root| {
                drop(open_day(root, DAY, rated_untagged()).unwrap());
            }),
        ),
        ("a capped day", hot("capped", 1, &|_| {})),
        ("a cold file of version 3", cold("v3", None)),
        ("a cold file of version 2", cold("v2", Some(2))),
    ]
}

fn query(by: By, text: Option<&str>) -> StatsQuery {
    StatsQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: text.map(str::to_owned).into_iter().collect(),
        by,
        sort: Sort::Count,
        top: 100,
        values: Vec::new(),
        kept: Kept::default(),
    }
}

/// What a call answers, but what it read of the cold tier.
fn answer(root: &Path, q: &StatsQuery) -> Stats {
    Stats {
        cold: None,
        ..stats(root, q).unwrap()
    }
}

/// The value and count of each group, and the spans without a value.
fn groups(s: &Stats) -> (Vec<(String, u64)>, u64) {
    let mut g: Vec<(String, u64)> = (s.groups.iter())
        .map(|g| match &g.key {
            Key::Text(t) => (t.to_string(), g.count),
            Key::Num(n) => (n.to_string(), g.count),
        })
        .collect();
    g.sort();
    (g, s.missing)
}

fn texts(values: &[&str]) -> Vec<(String, u64)> {
    values.iter().map(|v| ((*v).to_owned(), 1)).collect()
}

#[test]
fn every_spelling_of_the_release_and_environment_groups_by_them() {
    for (spelling, by) in [
        ("release", By::Release),
        ("attributes.sentry.release", By::Release),
        ("attributes.sentry\\.release", By::Release),
        ("environment", By::Environment),
        ("attributes.sentry.environment", By::Environment),
        ("attributes.sentry\\.environment", By::Environment),
        ("attributes.sentry", By::Attribute("sentry".into())),
    ] {
        assert_eq!(By::parse(spelling), Ok(by), "{spelling}");
    }
    let e = By::parse("nope").unwrap_err();
    assert!(e.contains("release, environment"), "{e}");
}

#[test]
fn every_kind_of_day_groups_the_same_by_release_and_environment() {
    let release = texts(&["", "42", r#"["a",1]"#, "shop@1.5.0", "true"]);
    let environment = texts(&["", "1.5", "production"]);
    let cases = [
        (By::Release, (release, 1)),
        (By::Environment, (environment, 3)),
    ];
    let days = days("span-stats-tags", &spans);
    for (by, want) in cases {
        let path = by.path().unwrap().to_owned();
        // A text of hints alone reads a v3 block's columns, a word its
        // rows.
        for text in [None, Some("segment:true"), Some("name:job")] {
            let q = query(by.clone(), text);
            let first = answer(&days[0].1, &q);
            assert_eq!(groups(&first), want, "{by:?} {text:?}");
            assert_eq!(
                (first.total, first.distinct),
                (6, Some(want.0.len() as u64))
            );
            for (kind, root) in &days {
                assert_eq!(answer(root, &q), first, "{by:?} {text:?} on {kind}");
                // As the attribute's path read it before the fields.
                let old = query(By::Attribute(path.clone()), text);
                assert_eq!(answer(root, &old), first, "{path} {text:?} on {kind}");
            }
        }
    }
}

/// [`spans`] and one of a release of 214 two-byte characters.
fn long() -> Vec<Span> {
    let mut s = span(7, MIDNIGHT + 7);
    let release = AttrValue::from("é".repeat(214).as_str());
    s.attributes = vec![(tags::RELEASE_KEY.to_owned(), release)];
    spans().into_iter().chain([s]).collect()
}

#[test]
fn every_kind_of_day_groups_a_long_release_cut_to_200_characters() {
    let cut = "é".repeat(200);
    let days = days("span-stats-tags-long", &long);
    for text in [None, Some("segment:true"), Some("name:job")] {
        let q = query(By::Release, text);
        let first = answer(&days[0].1, &q);
        let group = (first.groups.iter()).find(|g| g.key == Key::Text(cut.as_str().into()));
        assert_eq!(group.map(|g| g.count), Some(1), "{text:?}");
        assert_eq!((first.total, first.groups.len()), (7, 6), "{text:?}");
        for (kind, root) in &days {
            assert_eq!(answer(root, &q), first, "{text:?} on {kind}");
            let old = query(By::Attribute(tags::RELEASE_KEY.into()), text);
            assert_eq!(answer(root, &old), first, "attribute {text:?} on {kind}");
        }
    }
}

/// A release per span of [`MAX_GROUPS`] and one spans.
fn many() -> Vec<Span> {
    (0..=MAX_GROUPS)
        .map(|i| {
            let n = u64::try_from(i).unwrap() + 1;
            let mut s = span(1, MIDNIGHT + i64::try_from(i).unwrap());
            s.span_id = n.to_be_bytes();
            let release = AttrValue::from(format!("shop@{i}").as_str());
            s.attributes = vec![(tags::RELEASE_KEY.to_owned(), release)];
            s
        })
        .collect()
}

#[test]
fn every_kind_of_day_caps_past_a_thousand_releases() {
    // Which groups a capped tally keeps depends on the order it reads
    // the spans in, which differs between the tiers, so only the cap is
    // compared.
    let q = query(By::Release, None);
    for (kind, root) in days("span-stats-tags-many", &many) {
        let s = answer(&root, &q);
        let shape = (s.total, s.capped, s.distinct, s.missing);
        assert_eq!(shape, (1_001, Some(1_000), None, 0), "{kind}");
    }
}

/// Spans of no release or environment, so a day with the fields has
/// segments without their columns.
fn untagged() -> Vec<Span> {
    (1..=3).map(|n| span(n, MIDNIGHT + i64::from(n))).collect()
}

#[test]
fn a_day_where_no_span_has_a_release_counts_every_span_missing() {
    for by in [By::Release, By::Environment] {
        let q = query(by.clone(), None);
        for (kind, root) in days(&format!("span-stats-tags-none-{by:?}"), &untagged) {
            let s = answer(&root, &q);
            let shape = (s.total, s.missing, s.groups.len());
            assert_eq!(shape, (3, 3, 0), "{by:?} on {kind}");
        }
    }
}

/// [`spans`] moved `back` days before [`DAY`], with ids of their own.
fn before(back: u8) -> Vec<Span> {
    const NANOS_A_DAY: i64 = 86_400_000_000_000;
    let mut spans = spans();
    for s in &mut spans {
        s.end -= i64::from(back) * NANOS_A_DAY;
        s.span_id = s.span_id.map(|b| b + 10 * back);
    }
    spans
}

#[test]
fn a_window_of_every_kind_of_day_keeps_the_same_cohorts_on_each() {
    // A cohort of release or environment is a set of terms on the field
    // for the days with it, which tantivy would look up past the last
    // field of the day made before it and panic, so each day takes the
    // query of its own schema; a capped day takes the one without.
    let root = scratch("span-stats-tags-window");
    std::fs::create_dir_all(&root).unwrap();
    let day = |back: i8| DAY.checked_sub(jiff::Span::new().days(back)).unwrap();
    let mut capped_day = State::new(root.clone());
    capped_day.max_tags = 1;
    capped_day.add(before(4)).unwrap();
    capped_day.close_all().unwrap();
    let index = tantivy::Index::open_in_dir(root.join(day(4).to_string())).unwrap();
    assert!(capped(&index.load_metas().unwrap()));
    write_cold(&root, before(3), day(3));
    assert!(as_version(&root, day(3), 2) > 0);
    write_cold(&root, before(2), day(2));
    drop(open_day(&root, day(1), rated_untagged()).unwrap());
    let mut state = State::new(root.clone());
    state
        .add(before(1).into_iter().chain(spans()).collect())
        .unwrap();
    state.close_all().unwrap();
    // The array and the empty value have no word, so the days without
    // the fields read every span for them.
    let cohorts = [
        (By::Release, vec!["shop@1.5.0", "42"]),
        (By::Release, vec!["shop@1.5.0", r#"["a",1]"#, ""]),
        (By::Environment, vec!["production", "1.5", ""]),
    ];
    for (by, values) in cohorts {
        for text in [None, Some("name:job")] {
            let q = StatsQuery {
                values: values.iter().map(|v| Key::Text((*v).into())).collect(),
                ..query(by.clone(), text)
            };
            let s = answer(&root, &q);
            let want: Vec<(String, u64)> = (values.iter()).map(|v| ((*v).to_owned(), 5)).collect();
            let mut want = (want, 0);
            want.0.sort();
            assert_eq!(groups(&s), want, "{by:?} {values:?} {text:?}");
            assert_eq!(s.total, 5 * values.len() as u64, "{by:?} {values:?}");
        }
    }
}

/// A window of the day before [`DAY`] and [`DAY`], the first made before
/// the fields when `old`.
fn two_days(name: &str, old: bool) -> PathBuf {
    let root = scratch(name);
    std::fs::create_dir_all(&root).unwrap();
    if old {
        let yesterday = DAY.checked_sub(jiff::Span::new().days(1)).unwrap();
        drop(open_day(&root, yesterday, rated_untagged()).unwrap());
    }
    let mut state = State::new(root.clone());
    state
        .add(before(1).into_iter().chain(spans()).collect())
        .unwrap();
    state.close_all().unwrap();
    root
}

#[test]
fn a_window_of_a_day_without_the_fields_and_one_with_them_answers_as_two_with_them() {
    let mixed = two_days("span-stats-tags-two-mixed", true);
    let new = two_days("span-stats-tags-two-new", false);
    let cohorts = [
        (By::Release, vec!["shop@1.5.0", "42"]),
        (By::Release, vec!["shop@1.5.0", r#"["a",1]"#, "", "true"]),
        (By::Environment, vec!["production", "1.5"]),
        (By::Environment, vec!["production", ""]),
    ];
    for (by, values) in cohorts {
        for text in [None, Some("segment:true"), Some("name:job")] {
            let q = StatsQuery {
                values: values.iter().map(|v| Key::Text((*v).into())).collect(),
                ..query(by.clone(), text)
            };
            let want = answer(&new, &q);
            assert_eq!(want.total, 2 * values.len() as u64, "{by:?} {values:?}");
            assert_eq!(answer(&mixed, &q), want, "{by:?} {values:?} {text:?}");
        }
    }
}
