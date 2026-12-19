use super::*;
use crate::logs::{LogRecord, LogSource, store::cold::cold_day};
use crate::test_support::scratch;
use crate::time::{DAY_NS, day_of, midnight, now_ns};

const MINUTE: i64 = 60_000;

/// A log of `project` at `level` saying `message`, at `at` milliseconds.
fn log(project: i64, level: LogLevel, message: &str, at: i64) -> LogRecord {
    LogRecord {
        project_id: project,
        timestamp: at * 1_000_000,
        observed_at: at * 1_000_000,
        source: LogSource::Otlp,
        level,
        level_unknown: false,
        message: message.into(),
        service: None,
        trace_id: None,
        span_id: None,
        attributes: serde_json::Map::new(),
    }
}

/// Noon three days ago: logs are kept for days, so the clock reads which.
fn noon() -> i64 {
    midnight(day_of(now_ns() - 3 * DAY_NS)) / 1_000_000 + 12 * 60 * MINUTE
}

/// The logs of a 5 minute window ending at `now`, and some around it,
/// turned cold, as a cold read is the one a budget cuts.
fn logs(name: &str, now: i64) -> std::path::PathBuf {
    let dir = scratch(name);
    cold_day(
        &dir,
        vec![
            log(
                1,
                LogLevel::Error,
                "payment failed: card_declined",
                now - 6 * MINUTE,
            ),
            log(
                1,
                LogLevel::Error,
                "payment failed: card_declined",
                now - 4 * MINUTE,
            ),
            log(
                1,
                LogLevel::Info,
                "payment failed: retried",
                now - 3 * MINUTE,
            ),
            log(1, LogLevel::Error, "cache refreshed", now - 2 * MINUTE),
            log(1, LogLevel::Fatal, "payment failed: timeout", now),
            log(
                2,
                LogLevel::Error,
                "payment failed: card_declined",
                now - MINUTE,
            ),
        ],
    )
    .unwrap();
    dir
}

fn rule(query: Option<&str>, level: Option<LogLevel>) -> LogCount {
    LogCount {
        window_ms: 5 * MINUTE,
        query: query.map(str::to_owned),
        level,
        pattern: None,
    }
}

#[test]
fn a_count_reads_the_logs_of_its_project_window_query_and_level() {
    let now = noon();
    let dir = logs("rule-log-count", now);
    let all = Duration::from_secs(60);
    let count = |q: &LogCount| read(&dir, 1, q, now, all).unwrap();
    assert_eq!(count(&rule(None, None)), Read::Counted(4));
    assert_eq!(count(&rule(Some("payment"), None)), Read::Counted(3));
    assert_eq!(
        count(&rule(Some("payment"), Some(LogLevel::Error))),
        Read::Counted(2)
    );
    assert_eq!(
        read(&dir, 2, &rule(None, None), now, all).unwrap(),
        Read::Counted(1)
    );
    // A zero budget reads nothing and proves nothing, and one that runs
    // out in the cold files says how far it read.
    assert_eq!(
        read(&dir, 1, &rule(None, None), now, Duration::ZERO).unwrap(),
        Read::Cut {
            partial: 0,
            unscanned_to_ns: None
        }
    );
    let cut = read(&dir, 1, &rule(None, None), now, Duration::from_nanos(1)).unwrap();
    assert!(
        matches!(
            cut,
            Read::Cut {
                unscanned_to_ns: Some(_),
                ..
            }
        ),
        "{cut:?}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_count_of_a_store_without_logs_is_zero() {
    let dir = scratch("rule-log-count-empty");
    std::fs::create_dir_all(&dir).unwrap();
    let read = read(
        &dir,
        1,
        &rule(None, None),
        1_000_000,
        Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(read, Read::Counted(0));
    std::fs::remove_dir_all(&dir).unwrap();
}
