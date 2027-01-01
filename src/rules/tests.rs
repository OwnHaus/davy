use super::*;
use serde_json::json;

fn frequency() -> Condition {
    Condition::parse(
        "issue.frequency",
        serde_json::from_value(json!({"threshold": 100, "window": "10m", "level": "error"}))
            .unwrap(),
    )
    .unwrap()
}

fn rule(targets: Vec<i64>, max_per_hour: Option<i64>, state: State) -> Result<Rule, String> {
    Rule::new(
        Name::parse("checkout flood").unwrap(),
        frequency(),
        Targets::parse(targets).unwrap(),
        Severity::default(),
        max_per_hour,
        state,
    )
}

#[test]
fn a_rule_keeps_what_it_is_given() {
    let made = rule(vec![3, 7], Some(5), State::Live).unwrap();
    assert_eq!(made.name.as_str(), "checkout flood");
    assert_eq!(made.condition, frequency());
    assert_eq!(made.targets.ids(), [3, 7]);
    assert_eq!(made.severity, Severity::Error);
    assert_eq!(made.max_per_hour, 5);
    assert_eq!(made.state, State::Live);
}

#[test]
fn a_rule_given_no_cap_sends_20_an_hour() {
    assert_eq!(rule(vec![3], None, State::Live).unwrap().max_per_hour, 20);
}

#[test]
fn the_cap_takes_1_to_100() {
    for n in [1, 100] {
        assert_eq!(
            rule(vec![3], Some(n), State::Live).unwrap().max_per_hour,
            u32::try_from(n).unwrap()
        );
    }
    for n in [i64::MIN, -1, 0, 101, 4_294_967_297] {
        assert_eq!(
            rule(vec![3], Some(n), State::Live),
            Err(format!("the hourly cap takes 1 to 100, and got {n}"))
        );
    }
}

#[test]
fn a_live_rule_tells_at_least_one_channel() {
    assert_eq!(
        rule(vec![], None, State::Live),
        Err("a live rule tells at least one channel".into())
    );
    assert!(rule(vec![], None, State::Draft).is_ok());
    assert!(rule(vec![], None, State::Paused).is_ok());
}

#[test]
fn a_name_has_1_to_80_characters() {
    let eighty = "ř".repeat(80);
    assert_eq!(Name::parse(&eighty).unwrap().as_str(), eighty);
    assert_eq!(
        Name::parse(&"ř".repeat(81)),
        Err("a rule's name has 1 to 80 characters, and got 81".into())
    );
    assert_eq!(
        Name::parse(""),
        Err("a rule's name has 1 to 80 characters, and got 0".into())
    );
}

#[test]
fn a_name_a_person_cannot_read_is_refused() {
    assert_eq!(
        Name::parse("checkout\u{200B}flood"),
        Err("a rule's name holds U+200B, which a person cannot see or tell from a space: type it without".into())
    );
    assert_eq!(
        Name::parse("checkout\nflood"),
        Err("a rule's name holds U+000A, which a person cannot see or tell from a space: type it without".into())
    );
    assert_eq!(
        Name::parse("   "),
        Err("a rule's name is blank: give it words a person reads in every notice".into())
    );
}

#[test]
fn targets_are_at_most_5_distinct_ids() {
    assert_eq!(
        Targets::parse(vec![1, 2, 3, 4, 5]).unwrap().ids(),
        [1, 2, 3, 4, 5]
    );
    assert_eq!(Targets::parse(vec![]).unwrap().ids(), [] as [i64; 0]);
    assert_eq!(
        Targets::parse(vec![1, 2, 3, 4, 5, 6]),
        Err("a rule tells at most 5 channels, and got 6".into())
    );
    assert_eq!(
        Targets::parse(vec![3, 0]),
        Err("0 is no channel id: an id is 1 or more".into())
    );
    assert_eq!(
        Targets::parse(vec![3, 7, 3]),
        Err("channel 3 is named twice".into())
    );
}

#[test]
fn severity_takes_four_names() {
    for name in ["critical", "error", "warning", "info"] {
        assert_eq!(Severity::parse(name).unwrap().as_str(), name);
    }
    assert_eq!(
        Severity::parse("fatal"),
        Err("severity takes critical, error, warning or info, and got \"fatal\"".into())
    );
}

#[test]
fn severities_are_named_in_json_as_they_are_parsed() {
    for (severity, name) in [
        (Severity::Critical, "critical"),
        (Severity::Error, "error"),
        (Severity::Warning, "warning"),
        (Severity::Info, "info"),
    ] {
        assert_eq!(serde_json::to_value(severity).unwrap(), json!(name));
    }
}

#[test]
fn states_are_named_draft_live_and_paused() {
    for (state, name) in [
        (State::Draft, "draft"),
        (State::Live, "live"),
        (State::Paused, "paused"),
    ] {
        assert_eq!(state.as_str(), name);
        assert_eq!(serde_json::to_value(state).unwrap(), json!(name));
    }
}

#[test]
fn outcomes_are_stored_and_shown_by_one_name() {
    for (outcome, name) in [
        (Outcome::Sent, "sent"),
        (Outcome::Draft, "draft"),
        (Outcome::Suppressed, "suppressed"),
    ] {
        assert_eq!(outcome.as_str(), name);
        assert_eq!(Outcome::parse(name), Ok(outcome));
        assert_eq!(serde_json::to_value(outcome).unwrap(), json!(name));
    }
    assert_eq!(
        Outcome::parse("Sent"),
        Err("an outcome is sent, draft or suppressed, and got \"Sent\"".into())
    );
}

#[test]
fn a_project_holds_50_rules() {
    assert_eq!(room("shop", 49, (0, 0), Kind::IssueNew), Ok(()));
    assert_eq!(
        room("shop", 50, (0, 0), Kind::IssueNew),
        Err("shop has 50 rules, the most a project holds: remove one first".into())
    );
}

#[test]
fn a_project_holds_10_log_count_rules() {
    assert_eq!(room("shop", 10, (9, 0), Kind::LogCount), Ok(()));
    assert_eq!(room("shop", 11, (10, 0), Kind::IssueFrequency), Ok(()));
    assert_eq!(
        room("shop", 11, (10, 0), Kind::LogCount),
        Err("shop has 10 log.count rules, the most a project holds: remove one first".into())
    );
}

#[test]
fn a_project_holds_10_rules_of_the_two_span_kinds_together() {
    assert_eq!(room("shop", 20, (10, 9), Kind::SpanLatency), Ok(()));
    assert_eq!(room("shop", 20, (9, 10), Kind::LogCount), Ok(()));
    for kind in [Kind::SpanLatency, Kind::SpanErrorRate] {
        assert_eq!(
            room("shop", 11, (0, 10), kind),
            Err("shop has 10 span rules, the most a project holds: remove one first".into())
        );
    }
}
