//! The log writer takes a batch day by day, and commits before the
//! documents waiting in Tantivy's channels weigh more than its cap.

use super::{COMMIT_AT_HEAP, State, no_overrides};
use crate::logs::{LogLevel, LogRecord, LogSource};
use crate::test_support::scratch;
use crate::time::{DAY_NS, day_of, now_ns};
use jiff::civil::Date;
use serde_json::Map;
use std::path::Path;
use tantivy::Index;

fn record(timestamp: i64, message: String) -> LogRecord {
    LogRecord {
        project_id: 1,
        timestamp,
        observed_at: now_ns(),
        source: LogSource::Otlp,
        level: LogLevel::Info,
        level_unknown: false,
        message,
        service: None,
        trace_id: None,
        span_id: None,
        attributes: Map::new(),
    }
}

/// The segments of `day` and the logs they hold.
fn segments(root: &Path, day: Date) -> (usize, u64) {
    let index = Index::open_in_dir(root.join(day.to_string())).unwrap();
    let searcher = index.reader().unwrap().searcher();
    (
        index.searchable_segment_ids().unwrap().len(),
        searcher.num_docs(),
    )
}

#[test]
fn a_batch_over_four_days_opens_each_day_once() {
    let dir = scratch("logs-by-day");
    let mut state = State::new(dir.clone(), 30, no_overrides());
    let noon = now_ns() - now_ns() % DAY_NS + DAY_NS / 2;
    let ends: Vec<i64> = (1..=4).map(|back| noon - back * DAY_NS).collect();
    // Round the four days, so taken in order each log would need a day the
    // writer closed for the one before it.
    let batch = (0..40)
        .map(|i| record(ends[i % 4] + i64::try_from(i).unwrap(), format!("line {i}")))
        .collect();
    state.add(batch).unwrap();
    state.close_all().unwrap();
    for end in &ends {
        assert_eq!(segments(&dir, day_of(*end)), (1, 10));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn heavy_logs_commit_once_their_weight_reaches_the_cap() {
    let dir = scratch("logs-pipeline");
    let mut state = State::new(dir.clone(), 30, no_overrides());
    assert_eq!(COMMIT_AT_HEAP, 128 * 1024 * 1024);
    state.commit_at_heap = 100 * 1024;
    let at = now_ns() - DAY_NS;
    let heavy = || {
        let mut r = record(at, "heavy".into());
        r.attributes.insert("blob".into(), "x".repeat(6_000).into());
        r
    };
    let first = state.commit_at_heap / crate::heap::of_record(&heavy()) + 1;
    assert_eq!(first, 15);
    state.add((0..30).map(|_| heavy()).collect()).unwrap();
    state.close_all().unwrap();
    assert_eq!(segments(&dir, day_of(at)), (2, 30));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_day_that_fails_to_close_keeps_its_error_and_the_other_days_their_logs() {
    let dir = scratch("logs-close-fails");
    let mut state = State::new(dir.clone(), 30, no_overrides());
    let noon = now_ns() - now_ns() % DAY_NS + DAY_NS / 2;
    let [a, b, c, d] = [4, 3, 2, 1].map(|back| noon - back * DAY_NS);
    for at in [a, b, c] {
        state.add(vec![record(at, "first".into())]).unwrap();
    }
    // A file where the day written least recently was: closing it to make
    // room for a fourth day fails to commit.
    let gone = dir.join(day_of(a).to_string());
    std::fs::rename(&gone, dir.join("moved")).unwrap();
    std::fs::write(&gone, "").unwrap();
    let error = state
        .add(vec![
            record(d, "new day".into()),
            record(b, "open day".into()),
        ])
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with(&format!("close the log day {}", day_of(a))),
        "{error:#}"
    );
    state.close_all().unwrap();
    assert_eq!(segments(&dir, day_of(b)), (1, 2));
    assert_eq!(segments(&dir, day_of(d)), (1, 1));
    std::fs::remove_dir_all(&dir).unwrap();
}
