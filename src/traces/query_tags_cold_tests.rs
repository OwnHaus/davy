//! A cold block with `TAGS` decides `release:` and `environment:` by its
//! columns, before any row goes through the index in memory; one without
//! lets every row through to it. A day both hot and cold answers as one.

use super::{
    super::{
        State,
        cold::{SpanFile, format::TAGS, turn::tests::as_version},
        tags_tests::DAY,
        write_cold,
    },
    Order,
    tags_tests::{counted, found, searched, spans},
    text::Matcher,
};
use crate::{
    logs::store::cold::{Kind, layout},
    test_support::scratch,
};
use std::path::Path;

/// For each block of the day's cold files: whether it has `TAGS`, and the
/// ids of the rows the hints of `m` let through.
fn through(root: &Path, m: &Matcher) -> Vec<(bool, Vec<u8>)> {
    let mut out = Vec::new();
    for seq in layout::segments(root, DAY).unwrap() {
        let dir = layout::segment_dir(root, DAY, seq);
        for (_, path) in layout::local_files(Kind::Spans, &dir).unwrap() {
            let mut f = SpanFile::open(&path).unwrap();
            for b in 0..f.footer.blocks.len() {
                let tags = f.footer.blocks[b].header.bits & TAGS != 0;
                let c = f.columns(b).unwrap();
                let ids = (0..c.len())
                    .filter(|&i| m.has_hints(&c, i))
                    .map(|i| c.span_ids[i][0])
                    .collect();
                out.push((tags, ids));
            }
        }
    }
    out
}

#[test]
fn a_block_with_tags_is_narrowed_by_its_columns_before_the_index_in_memory() {
    let root = scratch("span-query-tags-narrow");
    write_cold(&root, spans(), DAY);
    let m = Matcher::new(Some(r#"release:"1.5" AND environment:production"#)).unwrap();
    let blocks = through(&root, &m);
    assert_ne!(blocks, []);
    let ids: Vec<u8> = blocks.iter().flat_map(|(_, ids)| ids.clone()).collect();
    assert_eq!(ids, [7]);
    assert!(blocks.iter().all(|(tags, _)| *tags));
    // The hints are the whole query there, so no row is indexed.
    assert!(m.decides(true));
    // A filter that is no hint still reads the rows.
    assert!(
        !Matcher::new(Some(r#"release:"1.5" OR name:other"#))
            .unwrap()
            .decides(true)
    );
}

#[test]
fn a_v2_block_lets_every_row_through_its_hints_and_answers_by_its_rows() {
    let root = scratch("span-query-tags-v2-hint");
    write_cold(&root, spans(), DAY);
    assert!(as_version(&root, DAY, 2) > 0);
    let m = Matcher::new(Some(r#"release:"1.5""#)).unwrap();
    let blocks = through(&root, &m);
    assert!(blocks.iter().all(|(tags, _)| !tags));
    let mut ids: Vec<u8> = blocks.into_iter().flat_map(|(_, ids)| ids).collect();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7]);
    assert!(!m.decides(false), "a v2 block's rows go through the index");
    assert_eq!(found(&root, r#"release:"1.5""#), [2, 7]);
    assert_eq!(found(&root, r#"release:"1.5" OR release:"--""#), [2, 4, 7]);
}

#[test]
fn a_day_hot_with_the_fields_and_cold_in_a_v2_file_answers_as_one_day() {
    let all = spans();
    let (cold, hot) = all.split_at(4);
    let root = scratch("span-query-tags-unsealed");
    write_cold(&root, cold.to_vec(), DAY);
    assert!(as_version(&root, DAY, 2) > 0);
    let mut state = State::new(root.clone());
    state.add(hot.to_vec()).unwrap();
    state.close_all().unwrap();
    let one = scratch("span-query-tags-one-day");
    write_cold(&one, spans(), DAY);
    for text in [
        r#"release:"1.5""#,
        r#"NOT release:"1.5""#,
        r#"release:"1.5.0" OR name:other"#,
        "environment:production",
    ] {
        assert_eq!(found(&root, text), found(&one, text), "{text}");
        assert_eq!(counted(&root, text), counted(&one, text), "{text}");
        let newest = |r: &Path| searched(r, text, Order::Newest, 2);
        assert_eq!(newest(&root), newest(&one), "{text}");
    }
    assert_eq!(found(&root, r#"release:"1.5""#), [2, 7]);
}
