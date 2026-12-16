//! Span stats that keep groups for given values only, as a comparison's
//! cohorts read them.

use super::{
    super::{
        super::{
            State,
            cold::turn::tests::{nth, retention},
        },
        search_tests::upload,
        stats_tally::{KeyRef, Tally},
    },
    By, Group, Kept, Sort, Stats, StatsQuery, stats,
};
use crate::{
    logs::store::aggregate::Key,
    test_support::scratch,
    time::{DAY_NS, day_of, now_ns},
    traces::{AttrValue, Span},
};
use jiff::civil::Date;
use std::path::Path;

const MS: u64 = 1_000_000;

/// The releases of the fixture by `i % 5`: one with no word the index
/// keeps, and none for the fifth.
const RELEASES: [Option<&str>; 5] = [
    Some("1.5"),
    Some("1.5.0"),
    Some("shop 1.5 beta"),
    Some("--"),
    None,
];

/// Span `i` of `nth`, `i * 7 % 30 + 1` milliseconds long, of service api,
/// web or db by `i % 3`, of release by `i % 5` and of build 7 or 8, a
/// number, by `i % 2`.
fn released(day: Date, i: u8) -> Span {
    let mut s = nth(day, i);
    s.duration = (u64::from(i) * 7 % 30 + 1) * MS;
    s.service = Some(["api", "web", "db"][usize::from(i % 3)].into());
    s.attributes = vec![("build".into(), AttrValue::Int(7 + i64::from(i % 2)))];
    if let Some(r) = RELEASES[usize::from(i % 5)] {
        s.attributes
            .push(("sentry.release".into(), AttrValue::Str(r.into())));
    }
    s
}

fn query(text: Option<&str>, by: By, values: Vec<Key>) -> StatsQuery {
    StatsQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: text.map(str::to_owned).into_iter().collect(),
        by,
        sort: Sort::Count,
        top: values.len(),
        values,
        kept: Kept::default(),
    }
}

fn texts(values: &[&str]) -> Vec<Key> {
    values.iter().map(|v| Key::Text((*v).into())).collect()
}

/// A group as one line: value, count, errors, p50, p95, longest and the
/// spans its histogram holds.
fn line(g: &Group) -> String {
    let key = match &g.key {
        Key::Num(n) => n.to_string(),
        Key::Text(t) => t.to_string(),
    };
    format!(
        "{key} {} e{} {} {} {} h{}",
        g.count,
        g.errors,
        g.p50,
        g.p95,
        g.max,
        g.hist.len()
    )
}

/// Total, groups, other, missing and distinct.
fn summary(s: &Stats) -> Summary {
    (
        s.total,
        s.groups.iter().map(line).collect(),
        s.other,
        s.missing,
        s.distinct,
    )
}

type Summary = (u64, Vec<String>, u64, u64, Option<u64>);

/// What a call keeping one group answers: nothing other or missing.
fn one(total: u64, group: &str) -> Summary {
    (total, vec![group.to_owned()], 0, 0, Some(1))
}

fn two(total: u64, a: &str, b: &str) -> Summary {
    (total, vec![a.to_owned(), b.to_owned()], 0, 0, Some(2))
}

fn answers(root: &Path) -> Vec<Summary> {
    let release = || By::Attribute("sentry.release".into());
    let qs = [
        query(None, release(), texts(&["1.5", "1.5.0"])),
        query(Some("segment:true"), release(), texts(&["1.5.0", "1.5"])),
        query(None, release(), texts(&["--", "shop 1.5 beta"])),
        query(None, release(), texts(&["2.0", "1.5"])),
        query(None, By::Service, texts(&["db", "api"])),
        query(None, By::Project, vec![Key::Num(2)]),
        query(None, By::Attribute("build".into()), texts(&["7"])),
    ];
    qs.iter()
        .map(|q| summary(&stats(root, q).unwrap()))
        .collect()
}

#[test]
fn values_keep_their_own_groups_alike_in_hot_cold_and_uploaded_days() {
    let root = scratch("span-stats-values");
    let day = day_of(now_ns() - 10 * DAY_NS);
    let mut state = State::new(root.clone());
    state
        .add((0..60).map(|i| released(day, i)).collect())
        .unwrap();
    state.commit().unwrap();
    let mut r = retention(&root);
    let expected = vec![
        two(
            24,
            "1.5 12 e2 10908892 26000000 26000000 h12",
            "1.5.0 12 e2 13037136 28000000 28000000 h12",
        ),
        two(
            8,
            "1.5 4 e1 1000000 15892196 16000000 h4",
            "1.5.0 4 e1 13037136 28000000 28000000 h4",
        ),
        two(
            24,
            "-- 12 e1 12044299 27000000 27000000 h12",
            "shop 1.5 beta 12 e2 14975571 29949488 30000000 h12",
        ),
        one(12, "1.5 12 e2 10908892 26000000 26000000 h12"),
        two(
            40,
            "api 20 e3 13037136 28000000 28000000 h20",
            "db 20 e3 14975571 29949488 30000000 h20",
        ),
        one(30, "2 30 e4 15892196 29949488 30000000 h30"),
        one(30, "7 30 e5 14975571 28786513 29000000 h30"),
    ];
    assert_eq!(answers(&root), expected);
    state.turn_cold(day, &mut r).unwrap();
    assert!(!root.join(day.to_string()).exists());
    assert_eq!(answers(&root), expected);
    let _fake = upload(&root, &mut state, &r);
    assert_eq!(answers(&root), expected);
    state.close_all().unwrap();
}

#[test]
fn a_tally_of_values_counts_no_other_span_and_no_other_rate() {
    let long = "x".repeat(250);
    let values = [Key::Text(long.clone().into()), Key::Num(3)];
    let mut t = Tally::new(10).keeping(&values);
    // Both sides are cut to 200 characters.
    let at = |t: &mut Tally, key, rate| t.add(key, 1, false, Some(rate));
    assert_eq!(at(&mut t, Some(KeyRef::Text(&long[..220])), 0.5), Some(0));
    assert_eq!(at(&mut t, Some(KeyRef::Text("y")), 0.1), None);
    assert_eq!(at(&mut t, None, 0.1), None);
    assert_eq!(at(&mut t, Some(KeyRef::Num(3)), 0.25), Some(1));
    assert_eq!((t.total, t.missing, t.rates()), (2, 0, Some((0.25, 0.5))));
}

/// A note longer than span stats show, whose 200th character is inside a
/// word: span stats show `ab ab ... ab ta`.
fn note() -> String {
    format!("{}tail end", "ab ".repeat(66))
}

/// Span `i` of `nth` with an array of strings, of numbers and of bools,
/// two elements or one by `i % 2` or `i % 3`, and for every fourth a note.
fn arrayed(day: Date, i: u8) -> Span {
    let mut s = nth(day, i);
    let array = |v: Vec<AttrValue>| AttrValue::Array(v);
    let tags = if i.is_multiple_of(2) {
        &["a", "b"][..]
    } else {
        &["b"]
    };
    let codes = if i.is_multiple_of(3) {
        &[200, 404][..]
    } else {
        &[200]
    };
    s.attributes = vec![
        (
            "tags".into(),
            array(tags.iter().map(|t| (*t).into()).collect()),
        ),
        (
            "codes".into(),
            array(codes.iter().map(|c| AttrValue::Int(*c)).collect()),
        ),
        (
            "flags".into(),
            array(vec![
                AttrValue::Bool(i.is_multiple_of(2)),
                AttrValue::Bool(true),
            ]),
        ),
    ];
    if i.is_multiple_of(4) {
        s.attributes.push(("note".into(), AttrValue::Str(note())));
    }
    s
}

/// Each value span stats group the spans of `path` by, with its count,
/// and the count of the same value asked alone.
fn alone(root: &Path, path: &str) -> Vec<(String, u64, u64)> {
    let by = || By::Attribute(path.into());
    let all = stats(
        root,
        &StatsQuery {
            top: 10,
            ..query(None, by(), Vec::new())
        },
    )
    .unwrap();
    let key = |k: &Key| match k {
        Key::Num(n) => n.to_string(),
        Key::Text(t) => t.to_string(),
    };
    all.groups
        .iter()
        .map(|g| {
            let one = stats(root, &query(None, by(), vec![g.key.clone()])).unwrap();
            let counts: Vec<u64> = one.groups.iter().map(|o| o.count).collect();
            assert_eq!(counts.len(), 1, "{path} {:?}", g.key);
            (key(&g.key), g.count, counts[0])
        })
        .collect()
}

#[test]
fn arrays_and_long_values_count_alone_as_span_stats_show_them() {
    let root = scratch("span-stats-arrays");
    let day = day_of(now_ns() - 10 * DAY_NS);
    let mut state = State::new(root.clone());
    state
        .add((0..60).map(|i| arrayed(day, i)).collect())
        .unwrap();
    state.commit().unwrap();
    let shown = format!("{}ta", "ab ".repeat(66));
    let answers = |root: &Path| {
        let paths = ["tags", "codes", "flags", "note"];
        paths.map(|p| alone(root, p))
    };
    let expected = [
        vec![(r#"["a","b"]"#.into(), 30, 30), (r#"["b"]"#.into(), 30, 30)],
        vec![("[200]".into(), 40, 40), ("[200,404]".into(), 20, 20)],
        vec![
            ("[false,true]".into(), 30, 30),
            ("[true,true]".into(), 30, 30),
        ],
        vec![(shown, 15, 15)],
    ];
    assert_eq!(answers(&root), expected);
    let mut r = retention(&root);
    state.turn_cold(day, &mut r).unwrap();
    assert!(!root.join(day.to_string()).exists());
    assert_eq!(answers(&root), expected);
    state.close_all().unwrap();
}
