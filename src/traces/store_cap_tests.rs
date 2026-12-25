//! A day past the cap of distinct releases or environments adds no more
//! of their terms, and each of its commits says so, through a reopen.

use super::{
    super::{
        ENVIRONMENT, RELEASE, State,
        tags_tests::DAY,
        tests::{MIDNIGHT, span},
    },
    DayTags, capped,
};
use crate::{
    test_support::scratch,
    traces::{Span, tags},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tantivy::{
    Index, TantivyDocument, Term,
    collector::Count,
    query::TermQuery,
    schema::{IndexRecordOption, OwnedValue},
};

/// Span `n` of `release` and `environment`.
fn of(n: u8, release: &str, environment: &str) -> Span {
    let mut s = span(n, MIDNIGHT + i64::from(n));
    s.attributes = vec![
        (tags::RELEASE_KEY.to_owned(), release.into()),
        (tags::ENVIRONMENT_KEY.to_owned(), environment.into()),
    ];
    s
}

/// A writer on `root` that caps a day past `max` values.
fn writer(root: &Path, max: usize) -> State {
    let mut state = State::new(root.to_owned());
    state.max_tags = max;
    state
}

fn root(name: &str) -> PathBuf {
    let root = scratch(name);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Whether the day's last commit is capped, and the spans the term of
/// each of `values` in `field` finds.
fn on_disk(root: &Path, field: &str, values: &[&str]) -> (bool, Vec<usize>) {
    let index = Index::open_in_dir(root.join(DAY.to_string())).unwrap();
    let field = index.schema().get_field(field).unwrap();
    let searcher = index.reader().unwrap().searcher();
    let found = |v: &&str| {
        let term = TermQuery::new(Term::from_field_text(field, v), IndexRecordOption::Basic);
        searcher.search(&term, &Count).unwrap()
    };
    let counts = values.iter().map(found).collect();
    (capped(&index.load_metas().unwrap()), counts)
}

#[test]
fn a_day_at_the_cap_keeps_every_term_and_no_mark() {
    let root = root("span-cap-under");
    let mut state = writer(&root, 2);
    let spans = vec![of(1, "a", "prod"), of(2, "b", "prod"), of(3, "a", "prod")];
    state.add(spans).unwrap();
    state.commit().unwrap();
    assert_eq!(on_disk(&root, RELEASE, &["a", "b"]), (false, vec![2, 1]));
    state.close_all().unwrap();
    assert_eq!(on_disk(&root, ENVIRONMENT, &["prod"]), (false, vec![3]));
}

#[test]
fn a_release_past_the_cap_caps_the_day_and_later_spans_get_no_term() {
    let root = root("span-cap-release");
    let mut state = writer(&root, 2);
    let spans = vec![
        of(1, "a", "prod"),
        of(2, "b", "prod"),
        of(3, "c", "prod"),
        of(4, "a", "prod"),
    ];
    state.add(spans).unwrap();
    state.commit().unwrap();
    let want = (true, vec![1, 1, 0]);
    assert_eq!(on_disk(&root, RELEASE, &["a", "b", "c"]), want);
    // Neither field gets a term past the cap.
    assert_eq!(on_disk(&root, ENVIRONMENT, &["prod"]), (true, vec![2]));
    // Every later commit says so, the close's too.
    state.add(vec![of(5, "a", "prod")]).unwrap();
    state.commit().unwrap();
    assert_eq!(on_disk(&root, RELEASE, &["a", "b", "c"]), want);
    state.close_all().unwrap();
    assert_eq!(on_disk(&root, RELEASE, &["a", "b", "c"]), want);
}

#[test]
fn an_environment_past_the_cap_caps_the_day_too() {
    let root = root("span-cap-environment");
    let mut state = writer(&root, 1);
    state
        .add(vec![of(1, "a", "prod"), of(2, "a", "stage")])
        .unwrap();
    state.close_all().unwrap();
    assert_eq!(on_disk(&root, RELEASE, &["a"]), (true, vec![1]));
    assert_eq!(
        on_disk(&root, ENVIRONMENT, &["prod", "stage"]),
        (true, vec![1, 0])
    );
}

#[test]
fn a_reopened_day_counts_the_values_it_holds_and_stays_capped() {
    let root = root("span-cap-reopen");
    let mut state = writer(&root, 2);
    state
        .add(vec![of(1, "a", "prod"), of(2, "b", "prod")])
        .unwrap();
    state.close_all().unwrap();
    assert_eq!(on_disk(&root, RELEASE, &["a", "b"]), (false, vec![1, 1]));
    // A value the day holds is no new one; a third is past the cap.
    let mut state = writer(&root, 2);
    state.add(vec![of(3, "b", "prod")]).unwrap();
    state.commit().unwrap();
    assert_eq!(on_disk(&root, RELEASE, &["a", "b"]), (false, vec![1, 2]));
    state.add(vec![of(4, "c", "prod")]).unwrap();
    state.close_all().unwrap();
    let values = ["a", "b", "c"];
    assert_eq!(on_disk(&root, RELEASE, &values), (true, vec![1, 2, 0]));
    // Opened again, the day reads its mark and adds no term.
    let mut state = writer(&root, 2);
    state.add(vec![of(5, "a", "prod")]).unwrap();
    state.close_all().unwrap();
    assert_eq!(on_disk(&root, RELEASE, &values), (true, vec![1, 2, 0]));
}

#[test]
fn the_day_is_reported_capped_once_at_the_span_past_the_cap() {
    let root = root("span-cap-once");
    let index = super::super::open_day(&root, DAY, super::super::schema().0).unwrap();
    let mut day = DayTags::open(&index, DAY, 1).unwrap();
    let mut add = |release: &str, environment: &str| {
        let attributes = BTreeMap::from([
            (
                tags::RELEASE_KEY.to_owned(),
                OwnedValue::Str(release.into()),
            ),
            (
                tags::ENVIRONMENT_KEY.to_owned(),
                OwnedValue::Str(environment.into()),
            ),
        ]);
        let mut d = TantivyDocument::default();
        (day.add(&mut d, &attributes), d.len())
    };
    // Two terms each under the cap, none from the span that caps the day
    // on, and the cap is said once.
    let added = [
        add("a", "prod"),
        add("a", "stage"),
        add("b", "prod"),
        add("c", "prod"),
    ];
    let want = [(None, 2), (Some(ENVIRONMENT), 0), (None, 0), (None, 0)];
    assert_eq!(added, want);
}
