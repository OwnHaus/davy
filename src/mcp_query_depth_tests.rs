//! Log query text an MCP tool refuses before tantivy's grammar reads it:
//! past 1,000 characters, or nested past the limit.

use super::*;
use crate::test_support::{block_on_serve_stack, nested};

/// Depths of `(a)` and what each is refused with: 499 levels take 999
/// characters.
const CASES: [(usize, &str); 2] = [
    (
        499,
        "the query has at most 64 opening parentheses and NOTs together",
    ),
    (2_000, "the query has at most 1000 characters"),
];

/// A server with one log of a minute ago, so a search has a day to read.
fn with_a_log() -> Server {
    use crate::logs::{LogRecord, LogSource, store::LogWriter};
    let s = server();
    let now = time::now_ns();
    let writer = LogWriter::start(logs::dir(&s.data), 30, logs::store::no_overrides()).unwrap();
    let log = LogRecord {
        project_id: 1,
        timestamp: now - 60_000_000_000,
        observed_at: now,
        source: LogSource::Logtail,
        level: LogLevel::Error,
        level_unknown: false,
        message: "database timeout".into(),
        service: None,
        trace_id: None,
        span_id: None,
        attributes: serde_json::Map::new(),
    };
    assert!(writer.queue.push(vec![log]).is_ok());
    drop(writer.queue);
    writer.thread.join().unwrap();
    s
}

#[test]
fn a_log_query_nested_past_the_limit_is_refused_and_not_recorded() {
    block_on_serve_stack(|| async {
        let s = with_a_log();
        let calls = [
            ("search_logs", json!({})),
            ("count_logs", json!({})),
            ("count_logs", json!({"by": "service"})),
        ];
        for (name, args) in &calls {
            for (depth, error) in CASES {
                let mut args = args.clone();
                args["query"] = json!(nested(depth, "a"));
                let (text, is_error) = tool(&s.app, name, args).await;
                assert_eq!((text.as_str(), is_error), (error, true), "{name} {depth}");
            }
        }
        s.settled().await;
        let searches = s
            .writes
            .try_iter()
            .filter(|w| matches!(w.job, Job::Search { .. }));
        assert_eq!(searches.count(), 0);
    });
}

#[test]
fn a_log_query_at_the_limit_runs() {
    block_on_serve_stack(|| async {
        let s = with_a_log();
        let query = json!({"query": nested(64, "timeout")});
        let (text, is_error) = tool(&s.app, "count_logs", query.clone()).await;
        assert!(!is_error, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["total"], 1);
        let (text, is_error) = tool(&s.app, "search_logs", query).await;
        assert!(!is_error, "{text}");
        assert!(text.contains("database timeout"), "{text}");
    });
}
