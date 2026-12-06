//! Exclusions in the text of a log search, hot and cold: `a AND NOT b`
//! matches what `a NOT b` matches, and a query of exclusions alone matches
//! what the window holds but them.

use super::{
    Examples, LogQuery, State, check_limits, check_text, histogram_all, no_overrides, search_all,
};
use crate::logs::{LogLevel, LogRecord, LogSource};
use crate::test_support::{nested, on_serve_stack, scratch};
use crate::time::{DAY_NS, day_of, midnight, now_ns};
use std::path::PathBuf;

/// Log `i` of a day: services api, worker and web in turn, and every
/// fourth one timed out. Of 12, api has 0 3 6 9, worker 1 4 7 10, web 2 5
/// 8 11, and 0 4 8 timed out.
fn record(i: i64, day_start: i64) -> LogRecord {
    let message = if i % 4 == 0 {
        format!("request {i} timed out")
    } else {
        format!("request {i} served")
    };
    LogRecord {
        project_id: 1,
        timestamp: day_start + i * 1_000_000,
        observed_at: now_ns(),
        source: LogSource::Otlp,
        level: LogLevel::Info,
        level_unknown: false,
        message,
        service: Some(["api", "worker", "web"][usize::try_from(i % 3).unwrap()].into()),
        trace_id: None,
        span_id: None,
        attributes: serde_json::Map::new(),
    }
}

/// A root with the 12 logs of a day ten days back, turned cold if `cold`.
fn twelve(name: &str, cold: bool) -> (PathBuf, State) {
    let dir = scratch(name);
    let day = day_of(now_ns() - 10 * DAY_NS);
    let mut state = State::new(dir.clone(), 30, no_overrides());
    let logs = (0..12).map(|i| record(i, midnight(day)));
    state.add(logs.collect()).unwrap();
    state.commit().unwrap();
    if cold {
        state.turn_cold(day).unwrap();
        assert!(!dir.join(day.to_string()).exists());
    }
    (dir, state)
}

fn query(text: &str) -> LogQuery {
    LogQuery {
        project: None,
        since: 0,
        until: now_ns() + DAY_NS,
        min_level: None,
        text: Some(text.to_owned()),
        pattern: None,
        limit: 1000,
        skip: 0,
    }
}

const EXCLUSIONS: [(&str, usize); 21] = [
    ("*", 12),
    ("service:api", 4),
    ("timed", 3),
    ("service:api NOT timed", 3),
    ("service:api -timed", 3),
    ("service:api AND -timed", 3),
    ("service:api AND NOT timed", 3),
    ("service:api AND (NOT timed)", 3),
    ("service:api AND NOT timed AND NOT 9", 2),
    ("service:api AND (NOT timed)^2", 3),
    ("service:api AND NOT (service:web OR timed)", 3),
    ("(service:api AND NOT timed) OR service:web", 7),
    ("service:api OR NOT timed", 10),
    ("service:worker AND (timed OR NOT 7)", 3),
    ("service:worker AND NOT (timed AND NOT 4)", 4),
    ("NOT timed", 9),
    ("-timed", 9),
    ("NOT service:api", 8),
    ("NOT timed AND NOT service:api", 6),
    ("-timed -service:api", 6),
    ("NOT (NOT timed)", 3),
];

#[test]
fn exclusions_match_the_same_logs_hot_and_cold() {
    for cold in [false, true] {
        let (dir, mut state) = twelve(if cold { "not-cold" } else { "not-hot" }, cold);
        for (text, want) in EXCLUSIONS {
            let q = query(text);
            let hits = search_all(&dir, &q).unwrap_or_else(|e| panic!("{text} cold={cold}: {e}"));
            assert_eq!(hits.len(), want, "{text} cold={cold}");
            let counted: u64 = histogram_all(&dir, &q).unwrap().counts.iter().sum();
            assert_eq!(counted, want as u64, "{text} cold={cold}");
        }
        state.close_all().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_group_left_with_only_exclusions_is_refused_hot_and_cold() {
    // `"!!"` holds no word, so tantivy drops it and the group only
    // excludes, which would match nothing.
    let text = "service:api AND (NOT timed \"!!\")";
    for cold in [false, true] {
        let (dir, mut state) = twelve(if cold { "lone-cold" } else { "lone-hot" }, cold);
        let e = search_all(&dir, &query(text)).unwrap_err().to_string();
        assert!(e.contains("only excludes"), "cold={cold}: {e}");
        assert!(histogram_all(&dir, &query(text)).is_err(), "cold={cold}");
        state.close_all().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
    assert!(check_text(text).unwrap_err().contains("only excludes"));
}

#[test]
fn the_web_ui_takes_a_query_of_exclusions_alone() {
    assert_eq!(check_text("NOT service:noisy"), Ok(()));
    assert_eq!(check_text("-service:noisy"), Ok(()));
    assert_eq!(check_text("service:api AND NOT timed"), Ok(()));
    assert!(check_text("service:api AND").is_err());
}

#[test]
fn pattern_examples_take_exclusions_as_a_search_does() {
    let examples = Examples::new(["request timed out", "request served", "cache cold"]).unwrap();
    assert_eq!(examples.found("request AND NOT timed"), [1]);
    assert_eq!(examples.found("NOT timed"), [1, 2]);
    assert_eq!(examples.found("-cache -served"), [0]);
}

const TOO_DEEP: &str =
    "Unsupported query: the query has at most 64 opening parentheses and NOTs together";

#[test]
fn a_query_nested_past_the_limit_is_refused_before_the_grammar_reads_it() {
    on_serve_stack(|| {
        let examples = Examples::new(["request timed out"]).unwrap();
        for depth in [65, 499, 2_000] {
            let text = nested(depth, "timed");
            assert_eq!(check_text(&text), Err(TOO_DEEP.to_owned()), "{depth}");
            assert_eq!(examples.found(&text), Vec::<usize>::new(), "{depth}");
        }
        let nots = format!("{}timed", "NOT ".repeat(2_000));
        assert_eq!(check_text(&nots), Err(TOO_DEEP.to_owned()));
        assert_eq!(examples.found(&nested(64, "timed")), [0]);
    });
}

#[test]
fn every_opening_parenthesis_and_not_counts_wherever_it_stands() {
    let at_limit = format!("{}timed", "NOT ".repeat(64));
    assert_eq!(check_text(&at_limit), Ok(()));
    assert_eq!(
        check_text(&format!("({at_limit})")),
        Err(TOO_DEEP.to_owned())
    );
    // A parenthesis inside a phrase counts too: a count that skipped it
    // would have to read phrases exactly as the grammar does.
    let hidden = format!("{}timed{}", "( \")\" ".repeat(65), ")".repeat(65));
    assert_eq!(check_text(&hidden), Err(TOO_DEEP.to_owned()));
    assert_eq!(check_text(&"NOTE ".repeat(100)), Ok(()));
    assert_eq!(
        check_text(&format!("{}timed", "NOT\t".repeat(65))),
        Err(TOO_DEEP.to_owned())
    );
}

#[test]
fn the_web_ui_and_mcp_limits_name_what_they_refuse() {
    assert_eq!(check_limits(&"a".repeat(1_000)), Ok(()));
    assert_eq!(
        check_limits(&"a".repeat(1_001)),
        Err("the query has at most 1000 characters".to_owned())
    );
    assert_eq!(check_limits(&"é".repeat(1_000)), Ok(()));
    assert_eq!(
        check_limits(&nested(65, "a")),
        Err("the query has at most 64 opening parentheses and NOTs together".to_owned())
    );
}

#[test]
fn a_search_at_the_limit_finds_what_it_did_and_one_past_it_is_refused_hot_and_cold() {
    for cold in [false, true] {
        let (dir, mut state) = twelve(if cold { "deep-cold" } else { "deep-hot" }, cold);
        on_serve_stack(|| {
            let hits = search_all(&dir, &query(&nested(64, "timed"))).unwrap();
            assert_eq!(hits.len(), 3, "cold={cold}");
            for depth in [65, 499, 2_000] {
                let text = nested(depth, "timed");
                let e = search_all(&dir, &query(&text)).unwrap_err().to_string();
                assert_eq!(
                    e,
                    format!("invalid query {text:?}: {TOO_DEEP}"),
                    "cold={cold}"
                );
                assert!(histogram_all(&dir, &query(&text)).is_err(), "cold={cold}");
            }
        });
        state.close_all().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
