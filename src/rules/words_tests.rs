use super::*;
use crate::rules::Params;
use serde_json::json;

fn words(kind: &str, v: serde_json::Value) -> String {
    let params: Params = serde_json::from_value(v).unwrap();
    of(&Condition::parse(kind, params).unwrap())
}

#[test]
fn each_kind_is_said_in_words() {
    let cases = [
        ("issue.new", json!({}), "a new issue opens"),
        (
            "issue.new",
            json!({"level": "fatal"}),
            "a new issue opens with an event of level fatal",
        ),
        (
            "issue.new",
            json!({"level": "warning", "environment": "production"}),
            "a new issue opens with an event of level warning or above in the environment \"production\"",
        ),
        ("issue.regressed", json!({}), "a resolved issue comes back"),
        (
            "issue.regressed",
            json!({"environment": "staging"}),
            "a resolved issue comes back in the environment \"staging\"",
        ),
        (
            "issue.frequency",
            json!({"threshold": 100, "window": "10m", "level": "error"}),
            "one issue of level error or above has at least 100 events within 10 min",
        ),
        (
            "issue.frequency",
            json!({"threshold": 2, "window": "24h"}),
            "one issue has at least 2 events within 24 h",
        ),
        (
            "log.count",
            json!({"threshold": 50, "window": "5m", "level": "error", "query": "payment AND \"card declined\""}),
            "at least 50 logs of level error or above match \"payment AND \\\"card declined\\\"\" within 5 min",
        ),
        (
            "log.count",
            json!({"threshold": 1, "window": "1h", "level": "fatal", "query": "panic"}),
            "at least 1 log of level fatal matches \"panic\" within 1 h",
        ),
        (
            "log.count",
            json!({"threshold": 1, "window": "45m"}),
            "at least 1 log arrives within 45 min",
        ),
        (
            "issue.frequency",
            json!({"threshold": 10, "window": "90m", "level": "debug"}),
            "one issue of level debug or above has at least 10 events within 90 min",
        ),
        (
            "log.count",
            json!({"threshold": 300, "window": "1m", "pattern": "3f9a1c2e5b7d", "level": "warn"}),
            "at least 300 logs of level warn or above of pattern 3f9a1c2e5b7d arrive within 1 min",
        ),
        (
            "span.latency",
            json!({"threshold": 500, "window": "10m", "query": "service:\"api\""}),
            "the p95 of the spans that match \"service:\\\"api\\\"\" is at least 500 ms within 10 min, with 20 or more spans",
        ),
        (
            "span.error_rate",
            json!({"threshold": 5, "window": "1h", "min_spans": 100}),
            "at least 5% of all spans failed within 1 h, with 100 or more spans",
        ),
    ];
    for (kind, v, said) in cases {
        assert_eq!(words(kind, v), said);
    }
}

#[test]
fn given_text_is_quoted_so_it_reads_as_data() {
    assert_eq!(
        words(
            "issue.new",
            json!({"environment": "prod\" and nothing fires"})
        ),
        "a new issue opens in the environment \"prod\\\" and nothing fires\""
    );
    assert_eq!(
        words(
            "log.count",
            json!({"threshold": 5, "window": "5m", "query": "a\\b\u{200B}c"})
        ),
        "at least 5 logs match \"a\\\\b\\u{200B}c\" within 5 min"
    );
}

#[test]
fn text_in_any_script_stays_readable() {
    assert_eq!(
        words(
            "log.count",
            json!({"threshold": 5, "window": "5m", "query": "भुगतान विफल"})
        ),
        "at least 5 logs match \"भुगतान विफल\" within 5 min"
    );
    assert_eq!(
        words("issue.new", json!({"environment": "pre\u{0301}prod"})),
        "a new issue opens in the environment \"pre\u{0301}prod\""
    );
}

#[test]
fn quoting_escapes_quotes_backslashes_and_what_a_person_cannot_see() {
    assert_eq!(quoted(r#"say "hi" \ bye"#), r#""say \"hi\" \\ bye""#);
    assert_eq!(
        quoted("a\nb\u{3164}c\u{202E}"),
        r#""a\u{000A}b\u{3164}c\u{202E}""#
    );
    assert_eq!(quoted("é"), "\"é\"");
}
