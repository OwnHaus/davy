use super::{Exact, Unread};
use crate::traces::{store::rated_untagged, tags::RELEASE_KEY};
use std::{cell::Cell, collections::BTreeMap, ops::Bound};
use tantivy::{
    DocAddress, DocSet as _, Index, IndexWriter, SeekDangerResult, TERMINATED, TantivyDocument,
    Term,
    collector::DocSetCollector,
    query::{
        AllQuery, BooleanQuery, EnableScoring, Occur, Query, QueryParser, RangeQuery, TermQuery,
    },
    schema::{IndexRecordOption, OwnedValue},
};

thread_local! {
    /// The stored documents an [`Exact`] scorer read on this thread.
    pub(super) static READS: Cell<usize> = const { Cell::new(0) };
}

/// A day without the fields holding spans named `0`, `1`, … ending at
/// `0`, `1`, … with the releases of `releases`, one segment per `per`
/// spans.
fn day(releases: &[Option<&str>], per: usize) -> Index {
    let schema = rated_untagged();
    let field = |n: &str| schema.get_field(n).unwrap();
    let (name, end, attributes) = (field("name"), field("end"), field("attributes"));
    let index = Index::create_in_ram(schema);
    let mut w: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
    for (n, r) in (0_i64..).zip(releases) {
        let mut d = TantivyDocument::default();
        d.add_text(name, n.to_string());
        d.add_i64(end, n);
        let mut attrs = BTreeMap::new();
        if let Some(r) = r {
            attrs.insert(RELEASE_KEY.to_owned(), OwnedValue::Str((*r).to_owned()));
        }
        d.add_object(attributes, attrs);
        w.add_document(d).unwrap();
        if (n + 1) % i64::try_from(per).unwrap() == 0 {
            w.commit().unwrap();
        }
    }
    w.commit().unwrap();
    index
}

/// The names of the spans `q` finds in `index`, and how many stored
/// documents its [`Exact`] leaves read to find them.
fn found_in(index: &Index, q: &dyn Query) -> (Vec<String>, usize) {
    let name = rated_untagged().get_field("name").unwrap();
    let searcher = index.reader().unwrap().searcher();
    READS.set(0);
    let hits = searcher.search(q, &DocSetCollector).unwrap();
    let reads = READS.get();
    let mut names: Vec<String> = (hits.into_iter())
        .map(|at: DocAddress| {
            let d: TantivyDocument = searcher.doc(at).unwrap();
            let v = d.get_first(name).unwrap();
            tantivy::schema::Value::as_str(&v).unwrap().to_owned()
        })
        .collect();
    names.sort_by_key(|n| n.parse::<usize>().unwrap());
    (names, reads)
}

fn found(releases: &[Option<&str>], per: usize, q: &dyn Query) -> Vec<String> {
    found_in(&day(releases, per), q).0
}

fn exact_among(values: &[&str], among: Box<dyn Query>) -> Box<dyn Query> {
    let values = values.iter().map(|v| (*v).to_owned()).collect();
    Box::new(Exact::new(RELEASE_KEY, values, among, Unread::default()))
}

fn exact(value: &str) -> Box<dyn Query> {
    exact_among(&[value], Box::new(AllQuery))
}

fn named(n: &str) -> Box<dyn Query> {
    let field = rated_untagged().get_field("name").unwrap();
    Box::new(TermQuery::new(
        Term::from_field_text(field, n),
        IndexRecordOption::Basic,
    ))
}

/// The spans ending from `low` to `high`, as a read's window is.
fn ending(low: i64, high: i64) -> Box<dyn Query> {
    let end = rated_untagged().get_field("end").unwrap();
    Box::new(RangeQuery::new(
        Bound::Included(Term::from_field_i64(end, low)),
        Bound::Included(Term::from_field_i64(end, high)),
    ))
}

/// The quoted phrase of `words` on the release attribute, as a day
/// without the fields finds a value's candidates.
fn phrase(index: &Index, words: &str) -> Box<dyn Query> {
    let attributes = rated_untagged().get_field("attributes").unwrap();
    let parser = QueryParser::for_index(index, vec![attributes]);
    parser
        .parse_query(&format!("attributes.sentry\\.release:\"{words}\""))
        .unwrap()
}

const RELEASES: [Option<&str>; 6] = [
    Some("1.5.0"),
    Some("1.5"),
    None,
    Some("1.5"),
    Some(""),
    Some("1.5 "),
];

#[test]
fn it_yields_the_spans_whose_value_is_the_whole_value_in_every_segment() {
    for per in [1, 2, 6] {
        assert_eq!(found(&RELEASES, per, exact("1.5").as_ref()), ["1", "3"]);
        assert_eq!(found(&RELEASES, per, exact("").as_ref()), ["4"]);
        assert_eq!(
            found(&RELEASES, per, exact("1.").as_ref()),
            Vec::<String>::new()
        );
        let set = exact_among(&["1.5", "", "1.5"], Box::new(AllQuery));
        assert_eq!(found(&RELEASES, per, set.as_ref()), ["1", "3", "4"]);
    }
}

#[test]
fn a_set_reads_each_candidate_once() {
    let index = day(&RELEASES, 6);
    let set = exact_among(&["1.5", "1.5.0", "--"], Box::new(AllQuery));
    assert_eq!(
        found_in(&index, set.as_ref()),
        (strings(&["0", "1", "3"]), 6)
    );
}

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[test]
fn it_stays_exact_under_not_and_inside_an_intersection() {
    let not = BooleanQuery::new(vec![
        (Occur::Must, Box::new(AllQuery)),
        (Occur::MustNot, exact("1.5")),
    ]);
    assert_eq!(found(&RELEASES, 2, &not), ["0", "2", "4", "5"]);
    // The name leads, so the intersection seeks the scorer to spans that
    // do not hold the value.
    for (n, want) in [("0", vec![]), ("3", vec!["3"]), ("5", vec![])] {
        let both = BooleanQuery::new(vec![(Occur::Must, named(n)), (Occur::Must, exact("1.5"))]);
        assert_eq!(found(&RELEASES, 6, &both), want, "{n}");
    }
    let either = BooleanQuery::new(vec![
        (Occur::Should, exact("")),
        (Occur::Should, named("0")),
    ]);
    assert_eq!(found(&RELEASES, 6, &either), ["0", "4"]);
}

#[test]
fn among_a_phrase_it_stays_exact_under_not_and_inside_an_intersection() {
    for per in [1, 2, 6] {
        let index = day(&RELEASES, per);
        let exact = || exact_among(&["1.5"], phrase(&index, "1.5"));
        assert_eq!(found_in(&index, exact().as_ref()).0, ["1", "3"], "{per}");
        let not = BooleanQuery::new(vec![
            (Occur::Must, Box::new(AllQuery)),
            (Occur::MustNot, exact()),
        ]);
        assert_eq!(found_in(&index, &not).0, ["0", "2", "4", "5"], "{per}");
        for (n, want) in [("0", vec![]), ("3", vec!["3"]), ("5", vec![])] {
            let both = BooleanQuery::new(vec![(Occur::Must, named(n)), (Occur::Must, exact())]);
            assert_eq!(found_in(&index, &both).0, want, "{n} of {per}");
            let neither =
                BooleanQuery::new(vec![(Occur::Must, named(n)), (Occur::MustNot, exact())]);
            let kept: Vec<&str> = if want.is_empty() { vec![n] } else { vec![] };
            assert_eq!(found_in(&index, &neither).0, kept, "NOT {n} of {per}");
        }
    }
}

#[test]
fn among_a_phrase_its_scorer_seeks_and_reads_each_candidate_once() {
    let index = day(&RELEASES, 6);
    let searcher = index.reader().unwrap().searcher();
    let query = exact_among(&["1.5"], phrase(&index, "1.5"));
    let weight = query
        .weight(EnableScoring::disabled_from_searcher(&searcher))
        .unwrap();
    let seg = searcher.segment_reader(0);
    READS.set(0);
    // The phrase finds 0, 1, 3 and 5; 1 and 3 hold the value.
    let mut s = weight.scorer(seg, 1.0).unwrap();
    assert_eq!(READS.get(), 0, "built, it reads nothing");
    assert_eq!((s.seek(2), READS.get()), (3, 1));
    assert_eq!((s.seek(3), s.doc(), READS.get()), (3, 3, 1));
    assert_eq!((s.advance(), READS.get()), (TERMINATED, 2));
    // Asked by seek_danger, as an exclusion asks: only the target is read.
    let mut s = weight.scorer(seg, 1.0).unwrap();
    READS.set(0);
    let lower = SeekDangerResult::SeekLowerBound;
    assert_eq!(s.seek_danger(0), lower(1));
    assert_eq!(s.seek_danger(1), SeekDangerResult::Found);
    assert_eq!(s.seek_danger(2), lower(3));
    assert_eq!(s.seek_danger(4), lower(5));
    assert_eq!(s.seek_danger(5), lower(6));
    assert_eq!(s.seek_danger(TERMINATED), lower(TERMINATED));
    assert_eq!(READS.get(), 3, "0, 1 and 5");
}

#[test]
fn a_window_reads_no_span_outside_it() {
    let index = day(&RELEASES, 6);
    let both = |occur, (low, high), value| {
        BooleanQuery::new(vec![
            (Occur::Must, ending(low, high)),
            (occur, exact(value)),
        ])
    };
    for (q, want, reads) in [
        (both(Occur::Must, (3, 3), "1.5"), vec!["3"], 1),
        (both(Occur::MustNot, (2, 3), "1.5"), vec!["2"], 2),
        (both(Occur::Must, (4, 5), "--"), vec![], 2),
    ] {
        assert_eq!(found_in(&index, &q), (strings(&want), reads), "{q:?}");
    }
}
