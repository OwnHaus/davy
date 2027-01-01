use super::*;
use serde_json::json;

fn params(v: serde_json::Value) -> Params {
    serde_json::from_value(v).unwrap()
}

fn parse(kind: &str, v: serde_json::Value) -> Result<Condition, String> {
    Condition::parse(kind, params(v))
}

fn refusal(kind: &str, v: serde_json::Value) -> String {
    parse(kind, v).unwrap_err()
}

fn window(minutes: u32) -> Window {
    Window { minutes }
}

#[test]
fn each_kind_reads_its_parameters() {
    assert_eq!(
        parse("issue.new", json!({})),
        Ok(Condition::IssueNew(EventFilter::default()))
    );
    assert_eq!(
        parse(
            "issue.regressed",
            json!({"level": "fatal", "environment": "production"})
        ),
        Ok(Condition::IssueRegressed(EventFilter {
            level: Some(Level::Fatal),
            environment: Some("production".into()),
        }))
    );
    assert_eq!(
        parse(
            "issue.frequency",
            json!({"threshold": 100, "window": "10m", "level": "error"})
        ),
        Ok(Condition::IssueFrequency {
            threshold: 100,
            window: window(10),
            level: Some(Level::Error),
        })
    );
    assert_eq!(
        parse(
            "log.count",
            json!({"query": "payment AND \"card declined\"", "level": "error", "pattern": "3f9a1c2e5b7d", "threshold": 50, "window": "5m"})
        ),
        Ok(Condition::LogCount {
            threshold: 50,
            window: window(5),
            query: Some("payment AND \"card declined\"".into()),
            level: Some(LogLevel::Error),
            pattern: Some(0x3f9a_1c2e_5b7d),
        })
    );
}

#[test]
fn an_unknown_kind_is_refused_with_the_six_named() {
    assert_eq!(
        Condition::parse("issue.users", Params::default()),
        Err(
            "a rule's kind is issue.new, issue.regressed, issue.frequency, log.count, span.latency or span.error_rate, and got \"issue.users\""
                .into()
        )
    );
}

#[test]
fn a_parameter_the_kind_does_not_take_is_refused() {
    let cases = [
        (
            "issue.new",
            json!({"threshold": 5}),
            "issue.new takes level and environment, and no threshold",
        ),
        (
            "issue.regressed",
            json!({"window": "5m"}),
            "issue.regressed takes level and environment, and no window",
        ),
        (
            "issue.new",
            json!({"query": "a"}),
            "issue.new takes level and environment, and no query",
        ),
        (
            "issue.new",
            json!({"pattern": "other"}),
            "issue.new takes level and environment, and no pattern",
        ),
        (
            "issue.frequency",
            json!({"threshold": 5, "window": "5m", "environment": "production"}),
            "issue.frequency takes threshold, window and level, and no environment",
        ),
        (
            "issue.frequency",
            json!({"threshold": 5, "window": "5m", "query": "a"}),
            "issue.frequency takes threshold, window and level, and no query",
        ),
        (
            "log.count",
            json!({"threshold": 5, "window": "5m", "environment": "production"}),
            "log.count takes threshold, window, query, level and pattern, and no environment",
        ),
        (
            "log.count",
            json!({"threshold": 5, "window": "5m", "min_spans": 5}),
            "log.count takes threshold, window, query, level and pattern, and no min_spans",
        ),
        (
            "span.latency",
            json!({"threshold": 5, "window": "5m", "level": "error"}),
            "span.latency takes threshold, window, query and min_spans, and no level",
        ),
        (
            "span.error_rate",
            json!({"threshold": 5, "window": "5m", "environment": "production"}),
            "span.error_rate takes threshold, window, query and min_spans, and no environment",
        ),
    ];
    for (kind, v, says) in cases {
        assert_eq!(refusal(kind, v), says);
    }
}

#[test]
fn a_counted_kind_needs_a_threshold_and_a_window() {
    assert_eq!(
        refusal("issue.frequency", json!({"window": "5m"})),
        "issue.frequency needs a threshold"
    );
    assert_eq!(
        refusal("log.count", json!({"threshold": 5})),
        "log.count needs a window"
    );
}

#[test]
fn thresholds_hold_their_limits() {
    let frequency = |n: i64| parse("issue.frequency", json!({"threshold": n, "window": "10m"}));
    let logs = |n: i64| parse("log.count", json!({"threshold": n, "window": "10m"}));
    let frequency_refused =
        |n: i64| format!("issue.frequency takes a threshold of 2 to 10000, and got {n}");
    for n in [i64::MIN, -1, 0, 1, 10_001, 4_294_967_298] {
        assert_eq!(frequency(n), Err(frequency_refused(n)), "{n}");
    }
    assert_eq!(
        frequency(1),
        Err("issue.frequency takes a threshold of 2 to 10000, and got 1".into())
    );
    for n in [2, 10_000] {
        assert!(frequency(n).is_ok(), "{n}");
    }
    for n in [0, 1_000_001] {
        assert_eq!(
            logs(n),
            Err(format!(
                "log.count takes a threshold of 1 to 1000000, and got {n}"
            ))
        );
    }
    for n in [1, 1_000_000] {
        assert!(logs(n).is_ok(), "{n}");
    }
}

#[test]
fn windows_hold_their_limits() {
    let frequency = |w: &str| parse("issue.frequency", json!({"threshold": 5, "window": w}));
    let logs = |w: &str| parse("log.count", json!({"threshold": 5, "window": w}));
    assert_eq!(
        frequency("36h"),
        Err("a window takes 1m to 24h, and got 36h".into())
    );
    assert_eq!(
        frequency("1441m"),
        Err("a window takes 1m to 24h, and got 1441m".into())
    );
    assert_eq!(
        frequency("0m"),
        Err("a window takes 1m to 24h, and got 0m".into())
    );
    assert_eq!(
        logs("2h"),
        Err("a window takes 1m to 1h, and got 2h".into())
    );
    assert_eq!(
        logs("61m"),
        Err("a window takes 1m to 1h, and got 61m".into())
    );
    assert_eq!(
        logs("90s"),
        Err("a window is whole minutes, such as 10m or 2h, and got 90s".into())
    );
    for w in ["10", "ten minutes", "-5m", "5 m", ""] {
        assert_eq!(
            logs(w),
            Err(format!(
                "a window is a span such as 10m or 2h, and got {w:?}"
            ))
        );
    }
    let read = |w: &str| frequency(w).unwrap().window().unwrap();
    assert_eq!(read("1m"), window(1));
    assert_eq!(read("60s"), window(1));
    assert_eq!(read("1d"), window(1440));
    assert_eq!(read("24h"), window(1440));
    assert_eq!(logs("1h").unwrap().window(), Some(window(60)));
    assert_eq!(logs("60m").unwrap().window(), Some(window(60)));
}

#[test]
fn a_window_shows_in_whole_hours_or_minutes() {
    let cases = [
        (1, "1m"),
        (59, "59m"),
        (60, "1h"),
        (90, "90m"),
        (1440, "24h"),
    ];
    for (minutes, shown) in cases {
        assert_eq!(window(minutes).show(), shown);
    }
    assert_eq!(window(10).ms(), 600_000);
}

#[test]
fn levels_are_named_for_issues_and_for_logs() {
    for (name, level) in [
        ("debug", Level::Debug),
        ("info", Level::Info),
        ("warning", Level::Warning),
        ("error", Level::Error),
        ("fatal", Level::Fatal),
    ] {
        assert_eq!(
            parse("issue.new", json!({"level": name})),
            Ok(Condition::IssueNew(EventFilter {
                level: Some(level),
                environment: None,
            }))
        );
    }
    for bad in ["warn", "Error", "critical", ""] {
        assert_eq!(
            refusal("issue.new", json!({"level": bad})),
            format!("level takes debug, info, warning, error or fatal, and got {bad:?}")
        );
    }
    assert_eq!(
        refusal(
            "log.count",
            json!({"threshold": 1, "window": "1m", "level": "loud"})
        ),
        "unknown level \"loud\""
    );
}

#[test]
fn an_environment_has_1_to_64_characters() {
    let sixty_four = "é".repeat(64);
    assert!(parse("issue.new", json!({"environment": sixty_four})).is_ok());
    assert_eq!(
        refusal("issue.new", json!({"environment": "é".repeat(65)})),
        "an environment has 1 to 64 characters, and got 65"
    );
    assert_eq!(
        refusal("issue.regressed", json!({"environment": ""})),
        "an environment has 1 to 64 characters, and got 0"
    );
}

#[test]
fn an_environment_a_person_cannot_read_is_refused() {
    for (environment, code) in [
        ("prod\u{200B}", "200B"),
        ("pro\u{3164}d", "3164"),
        ("prod\nx", "000A"),
        ("pro\u{00A0}d", "00A0"),
    ] {
        assert_eq!(
            refusal("issue.new", json!({ "environment": environment })),
            format!(
                "the environment holds U+{code}, which a person cannot see or tell from a space: type it without"
            )
        );
    }
    for environment in [" prod", "prod ", " "] {
        assert_eq!(
            refusal("issue.regressed", json!({ "environment": environment })),
            format!(
                "the environment \"{environment}\" starts or ends with a space: type it without"
            )
        );
    }
    assert!(parse("issue.new", json!({"environment": "eu west"})).is_ok());
}

#[test]
fn a_log_query_is_refused_with_the_parsers_text() {
    let counted = |q: &str| {
        refusal(
            "log.count",
            json!({"threshold": 1, "window": "1m", "query": q}),
        )
    };
    assert_eq!(
        counted("service:api AND"),
        "invalid query \"service:api AND\": Syntax Error: service:api AND"
    );
    assert_eq!(
        counted("  "),
        "the query is empty: leave it out to count every log"
    );
    assert_eq!(
        counted(&"a".repeat(1_001)),
        "the query has at most 1000 characters"
    );
    assert_eq!(
        counted(&"(".repeat(65)),
        "the query has at most 64 opening parentheses and NOTs together"
    );
}

#[test]
fn a_span_rule_holds_its_limits() {
    let spans = |kind: &str, v: serde_json::Value| {
        let mut all = json!({"threshold": 5, "window": "5m"});
        for (k, v) in v.as_object().unwrap() {
            all[k] = v.clone();
        }
        parse(kind, all)
    };
    for (kind, n, says) in [
        (
            "span.latency",
            0,
            "span.latency takes a threshold of 1 to 600000, and got 0",
        ),
        (
            "span.latency",
            600_001,
            "span.latency takes a threshold of 1 to 600000, and got 600001",
        ),
        (
            "span.error_rate",
            0,
            "span.error_rate takes a threshold of 1 to 100, and got 0",
        ),
        (
            "span.error_rate",
            101,
            "span.error_rate takes a threshold of 1 to 100, and got 101",
        ),
    ] {
        assert_eq!(spans(kind, json!({"threshold": n})), Err(says.into()));
    }
    for (kind, n) in [
        ("span.latency", 1),
        ("span.latency", 600_000),
        ("span.error_rate", 1),
        ("span.error_rate", 100),
    ] {
        assert!(spans(kind, json!({"threshold": n})).is_ok(), "{kind} {n}");
    }
    assert!(spans("span.latency", json!({"window": "1h"})).is_ok());
    for n in [0, 1_000_001] {
        assert_eq!(
            spans("span.latency", json!({"min_spans": n})),
            Err(format!("min_spans takes 1 to 1000000, and got {n}"))
        );
    }
    for (v, says) in [
        (
            json!({"window": "2h"}),
            "a window takes 1m to 1h, and got 2h",
        ),
        (
            json!({"query": " "}),
            "the query is empty: leave it out to read every span",
        ),
        (
            json!({"query": "a".repeat(1_001)}),
            "the query has at most 1000 characters",
        ),
    ] {
        assert_eq!(spans("span.error_rate", v), Err(says.into()));
    }
    assert!(
        spans("span.error_rate", json!({"query": "service:api AND"}))
            .unwrap_err()
            .starts_with("invalid query \"service:api AND\": ")
    );
    assert_eq!(
        spans("span.latency", json!({})),
        Ok(Condition::Spans {
            measure: Measure::Latency,
            threshold: 5,
            window: window(5),
            query: None,
            min_spans: 20,
        })
    );
}

#[test]
fn a_pattern_is_12_hex_digits_or_other() {
    let counted = |p: &str| {
        parse(
            "log.count",
            json!({"threshold": 1, "window": "1m", "pattern": p}),
        )
    };
    assert!(counted("other").is_ok());
    assert_eq!(
        counted("3F9A1C2E5B7D").unwrap().params().pattern.as_deref(),
        Some("3f9a1c2e5b7d")
    );
    assert_eq!(
        counted("3f9a"),
        Err("pattern \"3f9a\" is not 12 hex digits or \"other\"".into())
    );
}

#[test]
fn json_with_a_field_no_kind_takes_is_refused() {
    let read = serde_json::from_value::<Params>(json!({"threshold": 5, "users": 10}));
    assert!(
        read.unwrap_err()
            .to_string()
            .starts_with("unknown field `users`")
    );
}

#[test]
fn a_condition_gives_back_the_parameters_that_make_it() {
    let cases = [
        ("issue.new", json!({})),
        (
            "issue.new",
            json!({"level": "warning", "environment": "staging"}),
        ),
        ("issue.regressed", json!({"level": "fatal"})),
        (
            "issue.frequency",
            json!({"threshold": 100, "window": "10m", "level": "error"}),
        ),
        ("issue.frequency", json!({"threshold": 2, "window": "24h"})),
        (
            "log.count",
            json!({"threshold": 50, "window": "5m", "level": "error", "query": "payment AND \"card declined\"", "pattern": "3f9a1c2e5b7d"}),
        ),
        (
            "log.count",
            json!({"threshold": 1, "window": "1h", "pattern": "other"}),
        ),
        (
            "span.latency",
            json!({"threshold": 500, "window": "10m", "query": "segment:true", "min_spans": 50}),
        ),
        (
            "span.error_rate",
            json!({"threshold": 5, "window": "1h", "min_spans": 20}),
        ),
    ];
    for (kind, v) in cases {
        let condition = parse(kind, v.clone()).unwrap();
        assert_eq!(condition.kind().as_str(), kind);
        assert_eq!(serde_json::to_value(condition.params()).unwrap(), v);
        assert_eq!(Condition::parse(kind, condition.params()), Ok(condition));
    }
    let shown = parse("issue.frequency", json!({"threshold": 3, "window": "1d"})).unwrap();
    assert_eq!(
        serde_json::to_value(shown.params()).unwrap(),
        json!({"threshold": 3, "window": "24h"})
    );
}

#[test]
fn a_log_level_comes_back_by_its_one_name() {
    let warning = parse(
        "log.count",
        json!({"threshold": 5, "window": "5m", "level": "warning"}),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(warning.params()).unwrap(),
        json!({"threshold": 5, "window": "5m", "level": "warn"})
    );
}
