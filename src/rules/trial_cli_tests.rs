use crate::rules::{
    State,
    cli::{Args, run},
    fixture::{HOUR, MINUTE, events, fill, frequency, issue, requests, rule},
};
use crate::test_support::scratch;
use clap::Parser;
use std::path::{Path, PathBuf};

const NOW: i64 = HOUR + 40 * MINUTE;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    Rule(Box<Args>),
}

/// A store with the rows of [`fill`], a frequency rule 1 of shop, and
/// issue 1 with 4 events in its window.
fn data(name: &str) -> PathBuf {
    let data = scratch(name);
    let c = crate::store::open(&data).unwrap();
    fill(&c);
    rule(
        &c,
        "issue.frequency",
        frequency(3, "10m"),
        &[1],
        State::Live,
    );
    issue(&c, 1, "error", NOW - 20 * MINUTE);
    events(&c, 1, &[NOW - MINUTE; 4]);
    data
}

/// What `davy rule test WORDS --data DATA` printed, or its error.
fn test(data: &Path, words: &str) -> Result<String, String> {
    let mut argv = vec!["davy".to_owned(), "rule".to_owned(), "test".to_owned()];
    argv.extend(
        words
            .split(' ')
            .filter(|w| !w.is_empty())
            .map(str::to_owned),
    );
    argv.extend(["--data".to_owned(), data.display().to_string()]);
    let Top::Rule(parsed) = Cli::try_parse_from(argv)
        .map_err(|e| e.kind().to_string())?
        .command;
    let mut out = Vec::new();
    run(&mut out, &mut Vec::new(), None, *parsed, NOW)
        .map(|()| String::from_utf8(out).unwrap())
        .map_err(|e| e.to_string())
}

#[test]
fn a_stored_rule_is_tested_by_its_id() {
    let data = data("rule-test-id");
    assert_eq!(
        test(&data, "1").unwrap(),
        "at 2026-11-25T10:40:00Z: one issue has at least 3 events within 10 min\n\
         would fire: yes\n\
         read: 3, threshold 3\n\
         fires for: issue 1 \"TypeError: x is undefined\" 3\n\
         near: no issue\n\
         notice:\n  \
           shop: \"checkout errors\" fired: issue 1 \"TypeError: x is undefined\" had at least 3 events in 10 min\n  \
           severity critical, /ui/issues/1\n"
    );
    assert_eq!(test(&data, "7").unwrap_err(), "no rule 7");
}

#[test]
fn a_rule_given_by_the_flags_of_add_is_tested_as_json() {
    let data = data("rule-test-flags");
    let out = test(
        &data,
        "--project shop --when issue.frequency --threshold 5 --window 10m --name flood --json",
    )
    .unwrap();
    let got: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        got,
        serde_json::json!({
            "in_words": "one issue has at least 5 events within 10 min",
            "now": "2026-11-25T10:40:00Z",
            "would_fire": false,
            "value": 4,
            "threshold": 5,
            "issues": [],
            "near": [{"id": 1, "title": "TypeError: x is undefined", "value": 4}],
            "notice": "shop: \"flood\" fired: issue 1 \"TypeError: x is undefined\" had at least 4 events in 10 min\nseverity error, /ui/issues/1",
        })
    );
    assert_eq!(
        test(&data, "--project nope --when issue.new").unwrap_err(),
        "unknown project \"nope\""
    );
    assert_eq!(
        test(&data, "--project shop --when issue.new --threshold 3").unwrap_err(),
        "issue.new takes level and environment, and no threshold"
    );
}

#[test]
fn a_span_rule_is_tested_in_its_unit() {
    let data = data("rule-test-spans");
    crate::traces::view::fixture::write(&data, requests(1, NOW - MINUTE, 20, 2));
    assert_eq!(
        test(
            &data,
            "--project shop --when span.error_rate --threshold 5 --window 10m --min-spans 20 --query segment:true"
        )
        .unwrap(),
        "at 2026-11-25T10:40:00Z: at least 5% of the spans that match \"segment:true\" failed within 10 min, with 20 or more spans\n\
         would fire: yes\n\
         read: 10% of 20 spans, threshold 5%\n\
         notice:\n  \
           shop: \"rule test\" fired: 10% of spans failed in 10 min, threshold 5%\n  \
           severity error, /ui/rules\n"
    );
}

#[test]
fn an_id_and_the_flags_of_add_are_refused_together_and_one_is_needed() {
    let data = data("rule-test-both");
    assert_eq!(
        test(&data, "1 --project shop --when issue.new").unwrap_err(),
        "an argument cannot be used with one or more of the other specified arguments"
    );
    // A stored rule is tested as stored: no flag of add changes it.
    for flag in [
        "--level error",
        "--environment prod",
        "--threshold 3",
        "--window 10m",
        "--query timeout",
        "--pattern p1",
        "--min-spans 5",
        "--severity critical",
    ] {
        assert_eq!(
            test(&data, &format!("1 {flag}")).unwrap_err(),
            "an argument cannot be used with one or more of the other specified arguments",
            "{flag}"
        );
    }
    assert_eq!(
        test(&data, "").unwrap_err(),
        "one or more required arguments were not provided"
    );
}
