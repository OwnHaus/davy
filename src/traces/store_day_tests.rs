//! The trace writer takes a batch day by day, weighs what each span's
//! document holds, and keeps an error with the day it belongs to.

use super::{
    COMMIT_AT_SPANS, State, read_trace,
    tests::{MIDNIGHT, ids, span},
    weight,
};
use crate::{
    logs::otlp::Encoding,
    test_support::scratch,
    time::{DAY_NS, day_of},
    traces::{AttrValue, Batch, Span, otlp},
};
use jiff::civil::{Date, date};
use serde_json::json;
use std::{path::Path, time::Duration};
use tantivy::Index;

/// The segments of `day` and the spans they hold.
fn segments(root: &Path, day: Date) -> (usize, u64) {
    let index = Index::open_in_dir(root.join(day.to_string())).unwrap();
    let searcher = index.reader().unwrap().searcher();
    (
        index.searchable_segment_ids().unwrap().len(),
        searcher.num_docs(),
    )
}

fn state(name: &str) -> (State, std::path::PathBuf) {
    let root = scratch(name);
    std::fs::create_dir_all(&root).unwrap();
    (State::new(root.clone()), root)
}

/// `n` parentless spans, each a segment, under one resource of two
/// attributes of 3,000 bytes, as OTLP parses them.
fn under_one_resource(n: usize) -> Vec<Span> {
    let spans: Vec<_> = (0..n)
        .map(|i| {
            json!({
                "traceId": "5b8efff798038103d269b633813fc60c",
                "spanId": format!("{:016x}", i + 1),
                "name": "GET /cart",
                "startTimeUnixNano": "1796342400000000000",
                "endTimeUnixNano": "1796342400250000000",
            })
        })
        .collect();
    let body = json!({"resourceSpans": [{
        "resource": {"attributes": [
            {"key": "a", "value": {"stringValue": "x".repeat(3_000)}},
            {"key": "b", "value": {"stringValue": "y".repeat(3_000)}},
        ]},
        "scopeSpans": [{"spans": spans}],
    }]});
    let body = serde_json::to_vec(&body).unwrap();
    let price = otlp::price(&body, Encoding::Json).unwrap();
    let mut batch = Batch::new();
    otlp::parse(&body, Encoding::Json, price, 1, &mut otlp::keep, &mut batch).unwrap();
    assert_eq!(batch.spans.len(), n);
    batch.spans
}

#[test]
fn a_shared_resource_weighs_in_each_document_that_copies_it() {
    let (mut state, root) = state("trace-shared-weight");
    state.commit_at_heap = 100 * 1024;
    let spans = under_one_resource(30);
    // The batch holds the resource once; each segment's document copies
    // its 6,000 bytes.
    assert_eq!(weight(&spans[0]) - crate::traces::heap(&spans[0]), 6_160);
    let first = state.commit_at_heap / weight(&spans[0]) + 1;
    assert_eq!(first, 16);
    state.add(spans).unwrap();
    state.close_all().unwrap();
    assert_eq!(segments(&root, date(2026, 12, 4)), (2, 30));
}

#[test]
fn a_batch_whose_ends_go_round_three_days_opens_each_day_once() {
    let (mut state, root) = state("trace-by-day");
    let ends = [MIDNIGHT - 2 * DAY_NS, MIDNIGHT - DAY_NS, MIDNIGHT];
    // Taken in order, each span would need the day closed for the one
    // before it, as 2 days are open at most.
    let batch = (0..30u8)
        .map(|i| span(i, ends[usize::from(i) % 3] + i64::from(i)))
        .collect();
    state.add(batch).unwrap();
    state.close_all().unwrap();
    for end in ends {
        assert_eq!(segments(&root, day_of(end)), (1, 10));
    }
}

#[test]
fn a_day_that_fails_to_close_keeps_its_error_and_the_other_days_their_spans() {
    let (mut state, root) = state("trace-close-fails");
    let [a, b, c] = [MIDNIGHT - 2 * DAY_NS, MIDNIGHT - DAY_NS, MIDNIGHT];
    state.add(vec![span(1, a)]).unwrap();
    state.add(vec![span(2, b)]).unwrap();
    // A file where day a was: closing it to make room for day c fails to
    // commit.
    let gone = root.join(day_of(a).to_string());
    std::fs::rename(&gone, root.join("moved")).unwrap();
    std::fs::write(&gone, "").unwrap();
    let error = state
        .add(vec![span(4, c), span(5, c), span(6, b)])
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("close the trace day {}", day_of(a))
    );
    state.close_all().unwrap();
    assert_eq!(ids(&root, day_of(b)), [[2; 8], [6; 8]]);
    assert_eq!(ids(&root, day_of(c)), [[4; 8], [5; 8]]);
}

#[test]
fn a_failed_commit_drops_the_day_which_opens_again_on_its_next_span() {
    let (mut state, root) = state("trace-commit-fails");
    let day = date(2026, 12, 4);
    state.add(vec![span(1, MIDNIGHT)]).unwrap();
    let dir = root.join(day.to_string());
    std::fs::rename(&dir, root.join("moved")).unwrap();
    std::fs::write(&dir, "").unwrap();
    assert!(state.commit().is_err());
    assert_eq!(state.open_days(), []);
    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(root.join("moved"), &dir).unwrap();
    state.add(vec![span(2, MIDNIGHT)]).unwrap();
    state.close_all().unwrap();
    assert_eq!(ids(&root, day), [[2; 8]]);
}

#[test]
fn a_day_idle_for_its_time_is_closed() {
    let (mut state, root) = state("trace-idle");
    let day = date(2026, 12, 4);
    state.add(vec![span(1, MIDNIGHT)]).unwrap();
    state.close_idle().unwrap();
    assert_eq!(state.open_days(), [day]);
    state.idle_close = Duration::ZERO;
    state.close_idle().unwrap();
    assert_eq!(state.open_days(), []);
    assert_eq!(ids(&root, day), [[1; 8]]);
}

#[test]
fn the_writer_commits_once_it_holds_its_count_of_spans() {
    let (mut state, root) = state("trace-commit-count");
    let day = date(2026, 12, 4);
    assert_eq!(COMMIT_AT_SPANS, 100_000);
    state.commit_at_spans = 3;
    state
        .add(vec![span(1, MIDNIGHT), span(2, MIDNIGHT)])
        .unwrap();
    assert_eq!(ids(&root, day), Vec::<[u8; 8]>::new());
    state.add(vec![span(3, MIDNIGHT)]).unwrap();
    assert_eq!(ids(&root, day), [[1; 8], [2; 8], [3; 8]]);
    state.close_all().unwrap();
}

#[test]
fn floats_json_cannot_hold_are_kept_as_otlp_json_writes_them() {
    let (mut state, root) = state("trace-floats");
    let mut s = span(1, MIDNIGHT);
    s.attributes = vec![
        ("nan".into(), AttrValue::Float(f64::NAN)),
        ("up".into(), AttrValue::Float(f64::INFINITY)),
        ("down".into(), AttrValue::Float(f64::NEG_INFINITY)),
        (
            "list".into(),
            AttrValue::Array(vec![AttrValue::Float(f64::NAN), AttrValue::Float(1.5)]),
        ),
    ];
    state.add(vec![s]).unwrap();
    state.close_all().unwrap();
    let stored = read_trace(&root, date(2026, 12, 4), 1, super::tests::TRACE).unwrap();
    assert_eq!(
        serde_json::Value::Object(stored[0].attributes.clone()),
        json!({"nan": "NaN", "up": "Infinity", "down": "-Infinity", "list": ["NaN", 1.5]})
    );
}
