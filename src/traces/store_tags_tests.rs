//! A day made after the upgrade holds each span's release and environment
//! as terms and fast columns; a day made before it keeps its schema and
//! its spans read through their stored attributes.

use super::{
    ENVIRONMENT, RATE, RELEASE, State, rated_untagged, schema, stored,
    tests::{MIDNIGHT, span},
};
use crate::{
    logs::store::open_day,
    test_support::scratch,
    traces::{AttrValue, Span, tags},
};
use jiff::civil::{Date, date};
use std::path::Path;
use tantivy::{
    DocAddress, Index, Term, collector::Count, query::TermQuery, schema::IndexRecordOption,
};

/// 2026-12-04, the day of [`MIDNIGHT`].
pub(in crate::traces::store) const DAY: Date = date(2026, 12, 4);

/// A span of id `n` with `attributes`.
fn tagged(n: u8, attributes: &[(&str, AttrValue)]) -> Span {
    let mut s = span(n, MIDNIGHT + i64::from(n));
    s.attributes = (attributes.iter())
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect();
    s
}

/// The spans of the tests: a string, a number, a bool, an array, the empty
/// string, and none.
pub(in crate::traces::store) fn spans() -> Vec<Span> {
    let (r, e) = (tags::RELEASE_KEY, tags::ENVIRONMENT_KEY);
    vec![
        tagged(1, &[(r, "shop@1.5.0".into()), (e, "production".into())]),
        tagged(2, &[(r, AttrValue::Int(42)), (e, AttrValue::Float(1.5))]),
        tagged(3, &[(r, AttrValue::Bool(true))]),
        tagged(
            4,
            &[(r, AttrValue::Array(vec!["a".into(), AttrValue::Int(1)]))],
        ),
        tagged(5, &[(r, "".into()), (e, "".into())]),
        tagged(6, &[]),
    ]
}

/// Writes [`spans`] into `root`, after `before` made the day.
fn write(name: &str, before: impl FnOnce(&Path)) -> std::path::PathBuf {
    let root = scratch(name);
    std::fs::create_dir_all(&root).unwrap();
    before(&root);
    let mut state = State::new(root.clone());
    state.add(spans()).unwrap();
    state.close_all().unwrap();
    root
}

/// Per span by id: the release and environment its columns hold, `None`
/// for a day without them, and those of its stored attributes.
type Read = (u8, Option<[Option<String>; 2]>, [Option<String>; 2]);

fn read(root: &Path) -> Vec<Read> {
    let index = Index::open_in_dir(root.join(DAY.to_string())).unwrap();
    let searcher = index.reader().unwrap().searcher();
    let mut out = Vec::new();
    for (ord, seg) in searcher.segment_readers().iter().enumerate() {
        let column = |name: &str| seg.fast_fields().str(name).unwrap();
        let columns = (column(RELEASE).zip(column(ENVIRONMENT))).map(|(r, e)| [r, e]);
        for doc in 0..seg.max_doc() {
            let at = DocAddress::new(u32::try_from(ord).unwrap(), doc);
            let s = stored(&searcher, &schema().1, at).unwrap();
            let attrs = [
                tags::release(&s.attributes),
                tags::environment(&s.attributes),
            ];
            let held = columns.as_ref().map(|cs| {
                cs.each_ref().map(|c| {
                    let ord = c.term_ords(doc).next()?;
                    let mut text = String::new();
                    c.ord_to_str(ord, &mut text).unwrap();
                    Some(text)
                })
            });
            out.push((s.span_id[0], held, attrs.map(|v| v.map(String::from))));
        }
    }
    out.sort_by_key(|r| r.0);
    out
}

/// The spans of `root`'s day whose `field` holds the term `text`.
fn count(root: &Path, field: &str, text: &str) -> usize {
    let index = Index::open_in_dir(root.join(DAY.to_string())).unwrap();
    let field = index.schema().get_field(field).unwrap();
    let query = TermQuery::new(Term::from_field_text(field, text), IndexRecordOption::Basic);
    index
        .reader()
        .unwrap()
        .searcher()
        .search(&query, &Count)
        .unwrap()
}

fn some(release: Option<&str>, environment: Option<&str>) -> [Option<String>; 2] {
    [release.map(String::from), environment.map(String::from)]
}

/// What the spans of [`spans`] hold, by their stored attributes.
pub(in crate::traces::store) fn want() -> [(u8, [Option<String>; 2]); 6] {
    [
        (1, some(Some("shop@1.5.0"), Some("production"))),
        (2, some(Some("42"), Some("1.5"))),
        (3, some(Some("true"), None)),
        (4, some(Some(r#"["a",1]"#), None)),
        (5, some(Some(""), Some(""))),
        (6, some(None, None)),
    ]
}

#[test]
fn a_new_day_holds_the_release_and_environment_as_terms_and_columns() {
    let root = write("span-tags-new-day", |_| {});
    let read = read(&root);
    let want: Vec<Read> = (want().into_iter())
        .map(|(n, v)| (n, Some(v.clone()), v))
        .collect();
    assert_eq!(read, want);
    assert_eq!(count(&root, RELEASE, "shop@1.5.0"), 1);
    assert_eq!(count(&root, RELEASE, "shop@1.5"), 0);
    assert_eq!(count(&root, RELEASE, "42"), 1);
    assert_eq!(count(&root, RELEASE, ""), 1);
    assert_eq!(count(&root, ENVIRONMENT, "production"), 1);
    assert_eq!(count(&root, ENVIRONMENT, ""), 1);
}

#[test]
fn a_day_made_before_the_fields_takes_spans_without_them_after_the_upgrade() {
    let root = write("span-tags-old-day", |root| {
        drop(open_day(root, DAY, rated_untagged()).unwrap());
    });
    let index = Index::open_in_dir(root.join(DAY.to_string())).unwrap();
    assert!(index.schema().get_field(RELEASE).is_err());
    assert!(index.schema().get_field(ENVIRONMENT).is_err());
    assert!(index.schema().get_field(RATE).is_ok());
    let read = read(&root);
    let want: Vec<Read> = (want().into_iter()).map(|(n, v)| (n, None, v)).collect();
    assert_eq!(read, want, "read through the stored attributes");
}

#[test]
fn the_field_ids_up_to_the_rate_are_unchanged() {
    let names = [
        "project",
        "end",
        "dur",
        "trace_id",
        "span_id",
        "parent",
        "service",
        "name",
        "op",
        "kind",
        "status",
        "segment",
        "attributes",
        RATE,
        RELEASE,
        ENVIRONMENT,
    ];
    let new = schema().0;
    let ids: Vec<u32> = (names.iter())
        .map(|n| new.get_field(n).unwrap().field_id())
        .collect();
    assert_eq!(ids, (0..16).collect::<Vec<_>>());
    let old = rated_untagged();
    let old_ids: Vec<u32> = (names[..14].iter())
        .map(|n| old.get_field(n).unwrap().field_id())
        .collect();
    assert_eq!(old_ids, (0..14).collect::<Vec<_>>());
    assert_eq!(old.fields().count(), 14);
    assert_eq!(new.fields().count(), 16);
}
