use super::*;
use crate::{
    rules::fixture::{HOUR, MINUTE, requests, spans},
    test_support::scratch,
    traces::{Span, store, view::fixture::write},
};
use std::path::PathBuf;

const NOW: i64 = HOUR + 40 * MINUTE;
/// A minute, so a loaded machine cuts no read short.
const AMPLE: Duration = Duration::from_secs(60);

/// The span index of a data directory that holds `spans`.
fn root(name: &str, spans: Vec<Span>) -> PathBuf {
    let data = scratch(name);
    write(&data, spans);
    store::dir(&data)
}

/// The read of a rule of `kind` at 20 spans or more with `query`.
fn rule(kind: &str, query: Option<&str>) -> Spans {
    let mut params = spans(1, 20);
    params.query = query.map(str::to_owned);
    Spans::of(&Condition::parse(kind, params).unwrap()).unwrap()
}

fn whole(spans: u64, value: i64) -> Read {
    Read {
        spans,
        value,
        unscanned_to_ns: None,
    }
}

#[test]
fn the_p95_is_whole_milliseconds_and_the_error_rate_whole_percent() {
    // 2 of 30 failed, 6.67 percent. 2 of 30 take 900 ms, so the p95 is one
    // of them.
    let mut all = requests(1, NOW - MINUTE, 30, 2);
    all[28].duration = 900_000_000;
    let root = root("rule-spans-value", all);
    let latency = rule("span.latency", None);
    let read_latency = read(&root, 1, &latency, NOW, AMPLE).unwrap();
    assert_eq!(
        (read_latency.spans, read_latency.unscanned_to_ns),
        (30, None)
    );
    // The histogram keeps a duration to 1 percent.
    assert!(
        (891..=909).contains(&read_latency.value),
        "{read_latency:?}"
    );
    let errors = rule("span.error_rate", None);
    assert_eq!(read(&root, 1, &errors, NOW, AMPLE).unwrap(), whole(30, 6));
}

/// The p95 a rule at `threshold` ms reads of 28 spans of 10 ms and two of
/// `slow` microseconds, of which the shorter is the p95.
fn at_threshold(name: &str, threshold: i64, slow: [u64; 2]) -> Read {
    let mut all = requests(1, NOW - MINUTE, 30, 0);
    for s in &mut all {
        s.duration = 10_000_000;
    }
    all[28].duration = slow[0] * 1_000;
    all[29].duration = slow[1] * 1_000;
    let mut params = spans(threshold, 20);
    params.query = Some("segment:true".to_owned());
    let rule = Spans::of(&Condition::parse("span.latency", params).unwrap()).unwrap();
    read(&root(name, all), 1, &rule, NOW, AMPLE).unwrap()
}

#[test]
fn a_p95_next_to_the_threshold_is_compared_exactly() {
    // The histogram alone reads 996 for 987.1 to 1,006.7 ms, and 100 for
    // 99.3 to 101.2 ms.
    for (n, threshold, slow, value) in [
        (1, 1_000, [1_000_000, 1_000_000], 1_000),
        (2, 1_000, [1_003_000, 1_006_000], 1_000),
        (3, 1_000, [999_999, 1_003_000], 996),
        (4, 1_000, [997_000, 998_000], 996),
        (5, 100, [99_500, 101_000], 99),
        (6, 100, [100_000, 100_000], 100),
    ] {
        assert_eq!(
            at_threshold(&format!("rule-spans-edge-{n}"), threshold, slow),
            whole(30, value),
            "{threshold} ms, {slow:?}"
        );
    }
}

#[test]
fn a_read_keeps_to_its_project_its_window_and_its_query() {
    let mut all = requests(1, NOW - MINUTE, 20, 2);
    // Another project, and the same project before the window of 10 min and
    // after now.
    all.extend(requests(2, NOW - MINUTE, 40, 40));
    for (n, at) in [(1, NOW - 11 * MINUTE), (2, NOW + MINUTE)] {
        for mut s in requests(1, at, 5, 5) {
            s.trace_id[15] = n;
            all.push(s);
        }
    }
    for mut s in requests(1, NOW - MINUTE, 25, 25) {
        s.trace_id[15] = 3;
        s.segment = false;
        all.push(s);
    }
    let root = root("rule-spans-scope", all);
    let of = |query| read(&root, 1, &rule("span.error_rate", query), NOW, AMPLE).unwrap();
    assert_eq!(of(Some("segment:true")), whole(20, 10));
    assert_eq!(of(None), whole(45, 60));
    assert_eq!(of(Some("segment:true AND service:web")), whole(0, 0));
}

#[test]
fn fewer_spans_than_min_spans_count_as_nothing() {
    let asked = rule("span.error_rate", None);
    assert_eq!(asked.counted(&whole(19, 100)), 0);
    assert_eq!(asked.counted(&whole(20, 100)), 100);
}

#[test]
fn a_read_without_budget_says_it_read_nothing() {
    let root = root("rule-spans-budget", requests(1, NOW - MINUTE, 20, 2));
    let asked = rule("span.latency", None);
    assert_eq!(
        read(&root, 1, &asked, NOW, Duration::ZERO).unwrap(),
        Read {
            spans: 0,
            value: 0,
            unscanned_to_ns: Some(1_795_603_200_000_000_000),
        }
    );
}

#[test]
fn a_store_without_spans_reads_none() {
    let data = scratch("rule-spans-none");
    std::fs::create_dir_all(&data).unwrap();
    let asked = rule("span.latency", None);
    assert_eq!(
        read(&store::dir(&data), 1, &asked, NOW, AMPLE).unwrap(),
        whole(0, 0)
    );
}
