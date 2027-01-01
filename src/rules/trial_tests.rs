use super::*;
use crate::rules::{
    Params, Severity, State,
    fixture::{HOUR, MINUTE, events, frequency, issue, memory, plan, requests, rule, spans},
};
use crate::test_support::scratch;
use std::time::Duration;

const NOW: i64 = HOUR + 40 * MINUTE;
const HOURS: i64 = 60 * MINUTE;
const BASE: &str = "https://davy.example";

fn ample() -> Budgets {
    Budgets {
        sqlite: Arc::new(|| false),
        logs: Duration::from_secs(60),
        spans: Duration::from_secs(60),
    }
}

/// What testing the rule of `kind` with `params` reads at [`NOW`].
fn test(c: &mut Connection, kind: &str, params: Params) -> Result<Trial> {
    let condition = Condition::parse(kind, params).unwrap();
    let tried = Tried {
        id: None,
        project: (1, "shop"),
        name: "checkout errors",
        severity: Severity::Critical,
        condition: &condition,
    };
    let data = scratch(&format!("rule-trial-{kind}"));
    run(c, &data, &tried, (BASE, NOW), &ample())
}

fn matched(id: i64, value: i64) -> Matched {
    Matched {
        id,
        title: "TypeError: x is undefined".into(),
        value,
    }
}

#[test]
fn a_frequency_test_lists_the_issues_over_and_the_highest_under() {
    let mut c = memory();
    for (id, n) in [(1, 5), (2, 2), (3, 1), (4, 2), (5, 1), (6, 1), (7, 1)] {
        issue(&c, id, "error", NOW - 20 * MINUTE);
        events(&c, id, &vec![NOW - MINUTE; n]);
    }
    let trial = test(&mut c, "issue.frequency", frequency(3, "10m")).unwrap();
    assert_eq!(
        trial,
        Trial {
            in_words: "one issue has at least 3 events within 10 min".into(),
            now: "2026-11-25T10:40:00Z".into(),
            would_fire: true,
            value: Some(3),
            threshold: Some(3),
            spans: None,
            issues: Some(vec![matched(1, 3)]),
            near: Some(vec![matched(2, 2), matched(4, 2), matched(3, 1), matched(5, 1), matched(6, 1)]),
            unscanned_to: None,
            notice: Some(
                "shop: \"checkout errors\" fired: issue 1 \"TypeError: x is undefined\" had at least 3 events in 10 min\n\
                 severity critical, https://davy.example/ui/issues/1"
                    .into()
            ),
        }
    );
}

#[test]
fn a_frequency_test_under_the_threshold_would_not_fire_and_names_the_nearest() {
    let mut c = memory();
    issue(&c, 1, "error", NOW - 20 * MINUTE);
    events(&c, 1, &[NOW - MINUTE, NOW - 2 * MINUTE]);
    let trial = test(&mut c, "issue.frequency", frequency(3, "10m")).unwrap();
    assert!(!trial.would_fire);
    assert_eq!((trial.value, trial.issues), (Some(2), Some(vec![])));
    assert_eq!(trial.near, Some(vec![matched(1, 2)]));
    assert!(
        trial
            .notice
            .unwrap()
            .contains("had at least 2 events in 10 min")
    );
    let mut quiet = memory();
    let trial = test(&mut quiet, "issue.frequency", frequency(3, "10m")).unwrap();
    assert_eq!((trial.value, trial.notice), (None, None));
}

#[test]
fn a_new_issue_test_lists_the_issues_first_seen_in_a_day_that_match() {
    let mut c = memory();
    issue(&c, 1, "error", NOW - HOURS);
    issue(&c, 2, "warning", NOW - HOURS);
    issue(&c, 3, "error", NOW - 2 * MINUTE);
    issue(&c, 4, "fatal", NOW - 30 * HOURS);
    c.execute("UPDATE issues SET last_seen=?1 WHERE id=4", [NOW])
        .unwrap();
    c.execute_batch(
        "INSERT INTO issue_tags(key, value, issue_id) VALUES
           ('environment', 'production', 1), ('environment', 'staging', 3);",
    )
    .unwrap();
    let level = Params {
        level: Some("error".into()),
        ..Params::default()
    };
    let trial = test(&mut c, "issue.new", level.clone()).unwrap();
    assert!(trial.would_fire);
    assert_eq!(trial.issues, Some(vec![matched(3, 1), matched(1, 1)]));
    assert_eq!(trial.value, None);
    assert_eq!(
        trial.notice.unwrap(),
        "shop: \"checkout errors\" fired: new issue 3 \"TypeError: x is undefined\"\n\
         severity critical, https://davy.example/ui/issues/3"
    );
    let production = Params {
        environment: Some("production".into()),
        ..level
    };
    let trial = test(&mut c, "issue.new", production).unwrap();
    assert_eq!(trial.issues, Some(vec![matched(1, 1)]));
    let trial = test(&mut c, "issue.regressed", Params::default()).unwrap();
    assert_eq!(
        (trial.would_fire, trial.issues, trial.notice),
        (false, Some(vec![]), None)
    );
    c.execute(
        "UPDATE issues SET regressed_at=?1 WHERE id=2",
        [NOW - MINUTE],
    )
    .unwrap();
    let trial = test(&mut c, "issue.regressed", Params::default()).unwrap();
    assert_eq!(trial.issues, Some(vec![matched(2, 1)]));
    assert!(
        trial
            .notice
            .unwrap()
            .contains("fired: issue 2 \"TypeError: x is undefined\" regressed")
    );
}

#[test]
fn a_log_count_test_gives_the_count_and_the_log_search() {
    let mut c = memory();
    let params = Params {
        threshold: Some(10),
        window: Some("5m".into()),
        query: Some("payment failed".into()),
        ..Params::default()
    };
    let trial = test(&mut c, "log.count", params).unwrap();
    assert_eq!(
        (trial.would_fire, trial.value, trial.threshold),
        (false, Some(0), Some(10))
    );
    assert_eq!(
        (trial.issues, trial.near, trial.unscanned_to),
        (None, None, None)
    );
    assert_eq!(
        trial.notice.unwrap(),
        "shop: \"checkout errors\" fired: 0 logs matched in 5 min, threshold 10\n\
         severity critical, https://davy.example/ui/logs?project=shop&q=payment+failed\
         &from=1795602900000000000&to=1795603200000000000"
    );
}

/// Tests a stored span rule 4 of `kind` and `params` over 20 requests, 2
/// of them failed, within `budgets`.
fn test_spans(kind: &str, params: Params, budgets: &Budgets) -> Trial {
    let data = scratch(&format!("rule-trial-{kind}-{}", budgets.spans.as_secs()));
    crate::traces::view::fixture::write(&data, requests(1, NOW - MINUTE, 20, 2));
    let condition = Condition::parse(kind, params).unwrap();
    let tried = Tried {
        id: Some(4),
        project: (1, "shop"),
        name: "slow cart",
        severity: Severity::Critical,
        condition: &condition,
    };
    run(&mut memory(), &data, &tried, (BASE, NOW), budgets).unwrap()
}

#[test]
fn a_span_test_gives_the_measure_the_spans_it_read_and_the_link_to_the_rule() {
    let mut params = spans(10, 20);
    params.query = Some("segment:true".into());
    assert_eq!(
        test_spans("span.error_rate", params, &ample()),
        Trial {
            in_words: "at least 10% of the spans that match \"segment:true\" failed within 10 min, with 20 or more spans".into(),
            now: "2026-11-25T10:40:00Z".into(),
            would_fire: true,
            value: Some(10),
            threshold: Some(10),
            spans: Some(20),
            issues: None,
            near: None,
            unscanned_to: None,
            notice: Some(
                "shop: \"slow cart\" fired: 10% of spans failed in 10 min, threshold 10%\n\
                 severity critical, https://davy.example/ui/rules/4"
                    .into()
            ),
        }
    );
    // One span short of what the rule wants: the value shows, and would not
    // fire.
    let short = test_spans("span.latency", spans(100, 21), &ample());
    assert_eq!(
        (short.would_fire, short.value, short.spans),
        (false, Some(100), Some(20))
    );
}

#[test]
fn a_span_test_without_budget_would_not_fire_and_says_what_it_missed() {
    let spent = Budgets {
        spans: Duration::ZERO,
        ..ample()
    };
    let trial = test_spans("span.latency", spans(1, 1), &spent);
    assert_eq!(
        (trial.would_fire, trial.spans, trial.unscanned_to),
        (false, Some(0), Some("2026-11-25T10:40:00Z".into()))
    );
}

#[test]
fn an_issue_read_past_its_budget_is_refused() {
    let mut c = memory();
    rule(
        &c,
        "issue.frequency",
        frequency(3, "10m"),
        &[1],
        State::Live,
    );
    let condition = Condition::parse("issue.frequency", frequency(3, "10m")).unwrap();
    let tried = Tried {
        id: Some(1),
        project: (1, "shop"),
        name: "checkout errors",
        severity: Severity::Critical,
        condition: &condition,
    };
    let spent = Budgets {
        sqlite: Arc::new(|| true),
        logs: Duration::ZERO,
        spans: Duration::ZERO,
    };
    let data = scratch("rule-trial-spent");
    let err = run(&mut c, &data, &tried, (BASE, NOW), &spent).unwrap_err();
    assert_eq!(
        err.to_string(),
        "the read ran out of its budget of 1 s, as the evaluator's would"
    );
}

#[test]
fn the_issue_lists_read_the_project_through_its_index() {
    let c = memory();
    for sql in [NEW, REGRESSED] {
        let steps = plan(&c, sql);
        assert!(
            steps
                .iter()
                .any(|s| s.contains("USING INDEX issues_project_sorts (project_id=?")),
            "{steps:?}"
        );
        assert!(
            steps
                .iter()
                .any(|s| s
                    .contains("issue_tags USING PRIMARY KEY (key=? AND value=? AND issue_id=?)")),
            "{steps:?}"
        );
        assert!(!steps.iter().any(|s| s.starts_with("SCAN")), "{steps:?}");
    }
}
