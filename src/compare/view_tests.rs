use super::*;
use serde_json::json;

// The other counts are given unlike the one asserted, so a rate that
// reads the wrong count fails.

fn crash_free(started: u64, crashed: u64) -> Option<f64> {
    Sessions::of(started, started, crashed, started).crash_free
}

fn errored_share(started: u64, errored: u64) -> Option<f64> {
    Sessions::of(started, errored, started, started).errored_share
}

fn errors(events: u64, hours: u64, started: Option<u64>) -> (f64, Option<f64>) {
    let e = Errors::of(events, 0, 1, Vec::new(), hours, started);
    (e.per_hour, e.per_1k_sessions)
}

#[test]
fn crash_free_is_floored_to_two_decimals_over_integers() {
    let cases = [
        ((41_980, 120), Some(99.71)),
        ((125, 23), Some(81.6)),
        ((10_000, 29), Some(99.71)),
        ((3, 1), Some(66.66)),
        ((1_000_000, 1), Some(99.99)),
        ((7, 0), Some(100.0)),
        ((7, 7), Some(0.0)),
        ((7, 9), Some(0.0)),
        ((0, 0), None),
    ];
    for ((started, crashed), expected) in cases {
        assert_eq!(
            crash_free(started, crashed),
            expected,
            "{crashed} crashed of {started}"
        );
    }
}

#[test]
fn errored_share_is_floored_to_two_decimals_over_integers() {
    let cases = [
        ((41_980, 655), Some(1.56)),
        ((125, 102), Some(81.6)),
        ((3, 2), Some(66.66)),
        ((1_000_000, 1), Some(0.0)),
        ((1_000_000, 999_999), Some(99.99)),
        ((7, 7), Some(100.0)),
        ((7, 9), Some(100.0)),
        ((0, 0), None),
    ];
    for ((started, errored), expected) in cases {
        assert_eq!(
            errored_share(started, errored),
            expected,
            "{errored} errored of {started}"
        );
    }
}

#[test]
fn per_1k_sessions_is_rounded_to_two_decimals_the_half_up() {
    let cases = [
        ((412, Some(41_980)), Some(9.81)),
        ((1, Some(40_000)), Some(0.03)),
        ((1, Some(40_001)), Some(0.02)),
        ((1, Some(200_001)), Some(0.0)),
        ((3, Some(3)), Some(1_000.0)),
        ((5, Some(0)), None),
        ((5, None), None),
    ];
    for ((events, started), expected) in cases {
        assert_eq!(
            errors(events, 1, started).1,
            expected,
            "{events} over {started:?}"
        );
    }
}

#[test]
fn per_hour_is_rounded_to_two_decimals_the_half_up() {
    let cases = [
        ((412, 169), 2.44),
        ((1, 8), 0.13),
        ((1, 3), 0.33),
        ((2, 3), 0.67),
        ((0, 2_161), 0.0),
        ((50, 1), 50.0),
    ];
    for ((events, hours), expected) in cases {
        assert_eq!(
            errors(events, hours, None).0,
            expected,
            "{events} in {hours} h"
        );
    }
}

#[test]
fn users_are_left_out_without_users_and_crash_free_users_is_floored() {
    assert_eq!(Users::of(0, 0, 0), None);
    assert_eq!(
        Users::of(9_120, 301, 77),
        Some(Users {
            users: 9_120,
            errored_users: 301,
            crashed_users: 77,
            crash_free_users: 99.15,
        })
    );
    assert_eq!(
        Users::of(125, 23, 23).map(|u| u.crash_free_users),
        Some(81.6)
    );
}

#[test]
fn spans_leave_out_p95_under_20_and_p99_under_100() {
    let durations = [84_122_400, 611_904_000, 1_730_500_000, 30_012_700_499];
    let shown = |count: u64| {
        let s = Spans::of(count, 0, durations);
        (s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms)
    };
    assert_eq!(shown(0), (None, None, None, None));
    assert_eq!(shown(19), (Some(84.122), None, None, Some(30_012.7)));
    assert_eq!(
        shown(20),
        (Some(84.122), Some(611.904), None, Some(30_012.7))
    );
    assert_eq!(
        shown(99),
        (Some(84.122), Some(611.904), None, Some(30_012.7))
    );
    assert_eq!(
        shown(100),
        (Some(84.122), Some(611.904), Some(1_730.5), Some(30_012.7))
    );
}

#[test]
fn span_error_rate_is_rounded_to_four_decimals_the_half_up() {
    let cases = [
        ((1_203, 182_044), 0.0066),
        ((1, 20_000), 0.0001),
        ((1, 20_001), 0.0),
        ((2, 3), 0.6667),
        ((0, 0), 0.0),
    ];
    for ((errors, count), expected) in cases {
        assert_eq!(
            Spans::of(count, errors, [0; 4]).error_rate,
            expected,
            "{errors} of {count}"
        );
    }
}

#[test]
fn a_cohort_leaves_out_the_blocks_it_does_not_measure_and_has_no_null() {
    let cohort = Cohort {
        value: "eu-central-1".to_owned(),
        seen: None,
        errors: None,
        sessions: None,
        users: None,
        spans: Some(Spans::of(3, 1, [2_000_000, 0, 0, 5_000_000])),
        bins: None,
    };
    assert_eq!(
        serde_json::to_value(&cohort).unwrap(),
        json!({"value": "eu-central-1",
               "spans": {"count": 3, "errors": 1, "error_rate": 0.3333, "p50_ms": 2.0, "max_ms": 5.0}})
    );
    let quiet = Cohort {
        value: "1.4.2".to_owned(),
        seen: None,
        errors: Some(Errors::of(0, 0, 0, Vec::new(), 169, Some(0))),
        sessions: Some(Sessions::of(0, 0, 0, 0)),
        users: Users::of(0, 0, 0),
        spans: None,
        bins: None,
    };
    assert_eq!(
        serde_json::to_value(&quiet).unwrap(),
        json!({"value": "1.4.2",
               "errors": {"events": 0, "errors": 0, "per_hour": 0.0, "issues": 0, "top_issues": []},
               "sessions": {"started": 0, "errored": 0, "crashed": 0, "abnormal": 0}})
    );
}

fn seen(from: &str, to: &str) -> Seen {
    Seen {
        from: from.to_owned(),
        to: to.to_owned(),
    }
}

fn days(from: &str, to: &str) -> Days {
    Days {
        from: from.to_owned(),
        to: to.to_owned(),
    }
}

/// The two cohorts of the example answer in the design.
fn example_cohorts() -> Vec<Cohort> {
    vec![
        Cohort {
            value: "1.5.0".to_owned(),
            seen: Some(seen("2026-12-14T09:00:00Z", "2026-12-15T10:00:00Z")),
            errors: Some(Errors::of(
                412,
                398,
                17,
                vec![TopIssue {
                    id: 91,
                    title: "TypeError: cart is undefined".to_owned(),
                    events: 260,
                    only_here: Some(true),
                }],
                169,
                Some(41_980),
            )),
            sessions: Some(Sessions::of(41_980, 655, 120, 3)),
            users: Users::of(9_120, 301, 77),
            spans: Some(Spans::of(
                182_044,
                1_203,
                [84_122_400, 611_904_000, 1_730_500_000, 30_012_700_499],
            )),
            bins: None,
        },
        Cohort {
            value: "1.4.2".to_owned(),
            seen: Some(seen("2026-12-08T10:00:00Z", "2026-12-15T10:00:00Z")),
            errors: Some(Errors::of(
                150,
                149,
                9,
                vec![TopIssue {
                    id: 72,
                    title: "Error: timeout".to_owned(),
                    events: 40,
                    only_here: Some(false),
                }],
                169,
                Some(38_000),
            )),
            sessions: Some(Sessions::of(38_000, 590, 101, 2)),
            users: Users::of(0, 0, 0),
            spans: Some(Spans::of(0, 0, [0; 4])),
            bins: None,
        },
    ]
}

#[test]
fn the_example_of_the_design_is_what_a_view_prints() {
    let view = CompareView {
        dimension: "release".to_owned(),
        project: Some("shop".to_owned()),
        since: "2026-12-08T10:00:00Z".to_owned(),
        until: "2026-12-15T11:00:00Z".to_owned(),
        hours: 169,
        users_days: Some(days("2026-12-08", "2026-12-15")),
        cohorts: example_cohorts(),
        gate: None,
        edges_ms: None,
        from: None,
        unscanned_to: None,
        cold: None,
        sample_rate: None,
        notes: vec![
            "Percentiles are within 1% and counts are of the spans stored, never scaled."
                .to_owned(),
        ],
        read: Read::default(),
    };
    assert_eq!(
        serde_json::to_value(&view).unwrap(),
        json!({"dimension": "release", "project": "shop", "since": "2026-12-08T10:00:00Z", "until": "2026-12-15T11:00:00Z", "hours": 169,
               "users_days": {"from": "2026-12-08", "to": "2026-12-15"},
               "cohorts": [
                {"value": "1.5.0", "seen": {"from": "2026-12-14T09:00:00Z", "to": "2026-12-15T10:00:00Z"},
                 "errors": {"events": 412, "errors": 398, "per_hour": 2.44, "per_1k_sessions": 9.81, "issues": 17,
                            "top_issues": [{"id": 91, "title": "TypeError: cart is undefined", "events": 260, "only_here": true}]},
                 "sessions": {"started": 41980, "errored": 655, "crashed": 120, "abnormal": 3, "crash_free": 99.71, "errored_share": 1.56},
                 "users": {"users": 9120, "errored_users": 301, "crashed_users": 77, "crash_free_users": 99.15},
                 "spans": {"count": 182_044, "errors": 1203, "error_rate": 0.0066, "p50_ms": 84.122, "p95_ms": 611.904, "p99_ms": 1730.5, "max_ms": 30012.7}},
                {"value": "1.4.2", "seen": {"from": "2026-12-08T10:00:00Z", "to": "2026-12-15T10:00:00Z"},
                 "errors": {"events": 150, "errors": 149, "per_hour": 0.89, "per_1k_sessions": 3.95, "issues": 9,
                            "top_issues": [{"id": 72, "title": "Error: timeout", "events": 40, "only_here": false}]},
                 "sessions": {"started": 38000, "errored": 590, "crashed": 101, "abnormal": 2, "crash_free": 99.73, "errored_share": 1.55},
                 "spans": {"count": 0, "errors": 0, "error_rate": 0.0}}],
               "notes": ["Percentiles are within 1% and counts are of the spans stored, never scaled."]})
    );
}

#[test]
fn a_view_names_edges_bins_and_sources_and_leaves_out_what_it_has_not() {
    let projects = CompareView {
        dimension: "project".to_owned(),
        project: None,
        since: "2026-12-14T00:00:00Z".to_owned(),
        until: "2026-12-15T00:00:00Z".to_owned(),
        hours: 24,
        users_days: Some(days("2026-12-14", "2026-12-14")),
        gate: None,
        cohorts: vec![Cohort {
            value: "shop".to_owned(),
            seen: None,
            errors: None,
            sessions: None,
            users: None,
            spans: Some(Spans::of(
                2,
                0,
                [1_000_000, 1_000_000, 1_000_000, 4_000_000],
            )),
            bins: Some(vec![0, 1, 1]),
        }],
        edges_ms: Some(vec![0.5, 1.25, 3.0, 6.0]),
        from: Some(PerSource {
            sessions: Some("2026-12-14T06:00:00Z".to_owned()),
            ..PerSource::default()
        }),
        unscanned_to: Some(PerSource {
            errors: Some("2026-12-14T03:00:00Z".to_owned()),
            sessions: None,
            spans: Some("2026-12-14T09:00:00Z".to_owned()),
        }),
        cold: None,
        sample_rate: None,
        notes: Vec::new(),
        // The web UI's fields, never in the answer of the tool or the CLI.
        read: Read {
            users_cut: true,
            none_kept: true,
        },
    };
    assert_eq!(
        serde_json::to_value(&projects).unwrap(),
        json!({"dimension": "project", "since": "2026-12-14T00:00:00Z", "until": "2026-12-15T00:00:00Z", "hours": 24,
               "users_days": {"from": "2026-12-14", "to": "2026-12-14"},
               "cohorts": [{"value": "shop",
                            "spans": {"count": 2, "errors": 0, "error_rate": 0.0, "p50_ms": 1.0, "max_ms": 4.0},
                            "bins": [0, 1, 1]}],
               "edges_ms": [0.5, 1.25, 3.0, 6.0],
               "from": {"sessions": "2026-12-14T06:00:00Z"},
               "unscanned_to": {"errors": "2026-12-14T03:00:00Z", "spans": "2026-12-14T09:00:00Z"},
               "notes": []})
    );
    let services = CompareView {
        dimension: "service".to_owned(),
        project: Some("shop".to_owned()),
        users_days: None,
        gate: None,
        cohorts: Vec::new(),
        edges_ms: None,
        from: None,
        unscanned_to: None,
        ..projects
    };
    assert_eq!(
        serde_json::to_value(&services).unwrap(),
        json!({"dimension": "service", "project": "shop", "since": "2026-12-14T00:00:00Z", "until": "2026-12-15T00:00:00Z",
               "hours": 24, "cohorts": [], "notes": []})
    );
}
