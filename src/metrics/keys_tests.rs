use super::*;
use crate::metrics::{AttrValue, Kind, otlp_attributes};
use std::cell::Cell;

fn key(name: &str) -> SeriesKey {
    let attrs = otlp_attributes(vec![], vec![]).expect("attrs");
    SeriesKey::new(name, Kind::Counter, "", attrs).expect("series")
}

fn map(project: usize, total: usize) -> KeyMap {
    KeyMap::with_limits(HashKey::new([5; 32]), project, total)
}

#[test]
fn a_held_key_is_made_once() {
    let keys = map(PROJECT, TOTAL);
    let calls = Cell::new(0);
    let make = || {
        calls.set(calls.get() + 1);
        Ok((key("a.c"), 0))
    };
    let a = keys.series(1, b"raw", make).expect("a");
    let b = keys.series(1, b"raw", make).expect("b");
    assert_eq!(a, b);
    assert_eq!(calls.get(), 1);
    // Another project holds its own.
    keys.series(2, b"raw", make).expect("c");
    assert_eq!(calls.get(), 2);
    assert_eq!(keys.held(1).1, 1);
}

#[test]
fn a_refused_key_is_not_held() {
    let keys = map(PROJECT, TOTAL);
    let refused = keys.series(1, b"raw", || Err(Invalid("no".into())));
    assert_eq!(refused, Err(Invalid("no".into())));
    assert_eq!(keys.held(1), (0, 0));
    assert_eq!(keys.bytes(), 0);
}

#[test]
fn a_project_past_its_bound_drops_its_least_recently_used() {
    let one = weight(&key("a.c"));
    let keys = map(2 * one, TOTAL);
    keys.series(1, b"a", || Ok((key("a.c"), 0))).expect("a");
    keys.series(1, b"b", || Ok((key("b.c"), 0))).expect("b");
    // `a` is used again, so `b` is the oldest.
    keys.series(1, b"a", || Ok((key("x.x"), 0)))
        .expect("a again");
    keys.series(1, b"c", || Ok((key("c.c"), 0))).expect("c");
    assert_eq!(keys.held(1), (2 * one, 2));
    let again = keys
        .series(1, b"a", || Ok((key("x.x"), 0)))
        .expect("a held");
    assert_eq!(again.0.name(), "a.c");
    let made = keys
        .series(1, b"b", || Ok((key("y.y"), 0)))
        .expect("b made");
    assert_eq!(made.0.name(), "y.y", "b was dropped and made again");
}

#[test]
fn a_flood_in_one_project_drops_its_own_keys() {
    let one = weight(&key("a.c"));
    let keys = map(4 * one, 6 * one);
    for raw in [b"x", b"y"] {
        keys.series(2, raw, || Ok((key("a.c"), 0))).expect("other");
    }
    for i in 0..1_000_u32 {
        keys.series(1, &i.to_le_bytes(), || Ok((key("a.c"), 0)))
            .expect("flood");
    }
    assert_eq!(keys.held(2).1, 2, "the other project keeps its keys");
    assert_eq!(keys.held(1).1, 4);
    assert!(keys.bytes() <= 6 * one);
    // Past the total, the project holding the most loses keys.
    for raw in [b"z", b"w"] {
        keys.series(3, raw, || Ok((key("a.c"), 0))).expect("third");
    }
    assert_eq!((keys.held(1).1, keys.held(2).1, keys.held(3).1), (2, 2, 2));
}

#[test]
fn a_key_weighs_its_text() {
    let attrs = otlp_attributes(
        vec![],
        vec![("route".into(), AttrValue::Str("/cart".into()))],
    )
    .expect("attrs");
    let long = SeriesKey::new("a.c", Kind::Counter, "ms", attrs).expect("series");
    assert!(weight(&long) >= weight(&key("a.c")) + "route".len() + "/cart".len() + "ms".len());
}

#[test]
fn a_held_entry_gives_back_its_digest() {
    let keys = map(PROJECT, TOTAL);
    let made = keys
        .series(1, b"raw", || Ok((key("a.c"), 42)))
        .expect("made");
    let held = keys
        .series(1, b"raw", || Ok((key("x.x"), 7)))
        .expect("held");
    assert_eq!((made.1, held.1), (42, 42));
    assert_eq!(held.0.name(), "a.c");
}

#[test]
fn past_the_bound_of_all_the_largest_of_many_projects_loses_keys() {
    let one = weight(&key("a.c"));
    // 5,000 projects of one key each, one of three keys, and room for
    // all of them and one more.
    let keys = map(PROJECT, 5_003 * one);
    for project in 0..5_000_i64 {
        keys.series(project, b"a", || Ok((key("a.c"), 0)))
            .expect("one");
    }
    for raw in [b"x", b"y", b"z"] {
        keys.series(9_000, raw, || Ok((key("a.c"), 0)))
            .expect("three");
    }
    assert_eq!(keys.bytes(), 5_003 * one);
    // Each new key past the bound costs the project holding the most a
    // key, the lowest id of equals first.
    keys.series(7, b"b", || Ok((key("a.c"), 0))).expect("b");
    assert_eq!((keys.held(7).1, keys.held(9_000).1), (2, 2));
    keys.series(8, b"b", || Ok((key("a.c"), 0))).expect("b");
    assert_eq!((keys.held(7).1, keys.held(9_000).1), (1, 2));
    keys.series(9, b"b", || Ok((key("a.c"), 0))).expect("b");
    assert_eq!(
        (keys.held(8).1, keys.held(9).1, keys.held(9_000).1),
        (1, 2, 2)
    );
    assert_eq!(keys.held(4_999).1, 1, "a small project keeps its key");
    assert!(keys.bytes() <= 5_003 * one);
}

#[test]
fn an_emptied_project_gives_its_table_back() {
    let one = weight(&key("a.c"));
    let keys = map(2_000 * one, TOTAL);
    for i in 0..2_000_u32 {
        keys.series(1, &i.to_le_bytes(), || Ok((key("a.c"), 0)))
            .expect("many");
    }
    let capacity = |keys: &KeyMap| keys.lock().projects.get(&1).map(|p| p.entries.capacity());
    let full = capacity(&keys).expect("held");
    assert!(full >= 2_000);
    // A tighter map for the same entries: one bound drops most of them.
    let mut inner = keys.lock();
    inner.bound(1, 10 * one, TOTAL);
    drop(inner);
    let after = capacity(&keys).expect("still held");
    assert!(after <= 4 * 10 + 16, "{after} of {full}");
    let mut inner = keys.lock();
    inner.bound(1, 0, TOTAL);
    assert!(!inner.projects.contains_key(&1), "an empty project goes");
    assert!(inner.sizes.is_empty());
}
