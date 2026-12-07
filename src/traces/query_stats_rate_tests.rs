//! The rate span stats give: the lowest and highest rate the spans
//! counted were kept at, in every tier and on every path of the read.

use super::{
    super::{
        super::{
            State,
            cold::turn::tests::{as_version_1, nth, retention},
            unrated,
        },
        search_tests::upload,
        stats_tally::{KeyRef, Tally},
    },
    By, Kept, Sort, StatsQuery, stats,
};
use crate::{
    logs::store::open_day,
    test_support::scratch,
    time::{DAY_NS, day_of, now_ns},
    traces::{AttrValue, SAMPLE_RATE, Span, keep::KEEP},
};
use jiff::civil::Date;
use std::path::Path;

fn query(text: Option<&str>, by: By) -> StatsQuery {
    StatsQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: text.map(str::to_owned).into_iter().collect(),
        by,
        sort: Sort::Count,
        top: 10,
        kept: Kept::default(),
    }
}

/// Span `i` of `nth`, of class `k` a, b or c by `i % 3`: a sampled by the
/// SDK at 0.25, b at 0.5 and kept by Davy at 0.2, c neither.
fn rated(day: Date, i: u8) -> Span {
    let mut s = nth(day, i);
    let class = ["a", "b", "c"][usize::from(i % 3)];
    s.attributes = vec![("k".into(), AttrValue::Str(class.into()))];
    match class {
        "a" => s
            .attributes
            .push((SAMPLE_RATE.into(), AttrValue::Float(0.25))),
        "b" => {
            s.attributes
                .push((SAMPLE_RATE.into(), AttrValue::Float(0.5)));
            s.attributes.push((KEEP.into(), AttrValue::Float(0.2)));
        }
        _ => {}
    }
    s
}

/// A state holding 30 rated spans ten days back, once `before` ran.
fn state(name: &str, before: impl FnOnce(&Path, Date)) -> (std::path::PathBuf, State, Date) {
    let root = scratch(name);
    let day = day_of(now_ns() - 10 * DAY_NS);
    before(&root, day);
    let mut state = State::new(root.clone());
    state.add((0..30).map(|i| rated(day, i)).collect()).unwrap();
    state.commit().unwrap();
    (root, state, day)
}

/// The total and rates of each call: by service and project from the
/// fast fields or a block's columns, by name and op under a query a
/// block's hints cannot answer from a hot day's fast fields or a cold
/// block's rows, and by an attribute from the stored attributes.
fn rates(root: &Path) -> Vec<(u64, Option<(f64, f64)>)> {
    [
        query(None, By::Service),
        query(None, By::Project),
        query(Some("attributes.k:a"), By::Name),
        query(Some("attributes.k:b"), By::Op),
        query(None, By::Attribute("k".into())),
        query(Some("name:nothing"), By::Name),
    ]
    .iter()
    .map(|q| {
        let s = stats(root, q).unwrap();
        (s.total, s.sample_rate)
    })
    .collect()
}

#[test]
fn stats_give_the_rates_the_spans_were_kept_at_in_every_tier() {
    let (root, mut state, day) = state("span-stats-rates", |_, _| {});
    let want = vec![
        (30, Some((0.1, 1.0))),
        (30, Some((0.1, 1.0))),
        (10, Some((0.25, 0.25))),
        (10, Some((0.1, 0.1))),
        (30, Some((0.1, 1.0))),
        (0, None),
    ];
    assert_eq!(rates(&root), want);
    let mut r = retention(&root);
    state.turn_cold(day, &mut r).unwrap();
    assert!(!root.join(day.to_string()).exists());
    assert_eq!(rates(&root), want);
    let _fake = upload(&root, &mut state, &r);
    assert_eq!(rates(&root), want);
    state.close_all().unwrap();
}

#[test]
fn a_day_made_before_the_rate_leaves_it_out_until_it_turns_cold() {
    let (root, mut state, day) = state("span-stats-unrated", |root, day| {
        drop(open_day(root, day, unrated()).unwrap());
    });
    let hot = rates(&root);
    // A hot day groups by name, service, op and project from its fast
    // fields, which hold no rate in the old day; its stored attributes do.
    assert_eq!(
        hot,
        vec![
            (30, None),
            (30, None),
            (10, None),
            (10, None),
            (30, Some((0.1, 1.0))),
            (0, None),
        ]
    );
    let mut r = retention(&root);
    state.turn_cold(day, &mut r).unwrap();
    assert_eq!(
        rates(&root),
        vec![
            (30, Some((0.1, 1.0))),
            (30, Some((0.1, 1.0))),
            (10, Some((0.25, 0.25))),
            (10, Some((0.1, 0.1))),
            (30, Some((0.1, 1.0))),
            (0, None),
        ]
    );
    state.close_all().unwrap();
}

#[test]
fn a_cold_file_of_version_1_gives_rates_only_when_read_by_rows() {
    let (root, mut state, day) = state("span-stats-version-1", |_, _| {});
    state.turn_cold(day, &mut retention(&root)).unwrap();
    assert_eq!(as_version_1(&root, day), 2, "a file per project");
    // Grouped from a block's columns the spans have no rate; read by rows
    // they take it from their stored attributes.
    assert_eq!(
        rates(&root),
        vec![
            (30, None),
            (30, None),
            (10, Some((0.25, 0.25))),
            (10, Some((0.1, 0.1))),
            (30, Some((0.1, 1.0))),
            (0, None),
        ]
    );
    state.close_all().unwrap();
}

#[test]
fn a_segment_without_rates_in_a_day_that_has_the_field_leaves_them_out() {
    // As 0.5.3 writes into a day this Davy made: the day's schema has the
    // rate, its documents do not.
    let root = scratch("span-stats-rate-none");
    let day = day_of(now_ns() - 10 * DAY_NS);
    let mut state = State::new(root.clone());
    state.writer(day).unwrap().rate = None;
    state.add((0..30).map(|i| rated(day, i)).collect()).unwrap();
    state.commit().unwrap();
    let got: Vec<_> = [By::Name, By::Service, By::Op, By::Project]
        .into_iter()
        .map(|by| {
            let s = stats(&root, &query(None, by)).unwrap();
            (s.total, s.sample_rate)
        })
        .collect();
    assert_eq!(got, vec![(30, None); 4]);
    state.close_all().unwrap();
}

#[test]
fn a_tally_gives_rates_only_when_it_has_one_for_every_span() {
    let mut t = Tally::new(10);
    assert_eq!(t.rates(), None, "no span");
    t.add(Some(KeyRef::Text("a")), 1, false);
    t.rate(Some(0.5));
    t.add(None, 1, false);
    t.rate(Some(0.01));
    assert_eq!(t.rates(), Some((0.01, 0.5)));
    t.add(Some(KeyRef::Num(3)), 1, true);
    t.rate(None);
    assert_eq!(t.rates(), None, "a span without its rate");
}
