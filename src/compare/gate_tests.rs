use super::*;
use crate::compare::view::{Errors, Seen, Sessions, Spans};

/// A release with `(started, crashed, events)` of sessions and errors and
/// `(spans, failed, p95_ms)` of spans.
fn release(
    value: &str,
    (started, crashed, events): (u64, u64, u64),
    (spans, failed, p95): (u64, u64, f64),
) -> Cohort {
    let mut s = Spans::of(spans, failed, [1, 2, 3, 4]);
    s.p95_ms = (spans >= 20).then_some(p95);
    Cohort {
        value: value.to_owned(),
        seen: None,
        errors: Some(Errors::of(events, events, 1, Vec::new(), 24, Some(started))),
        sessions: Some(Sessions::of(started, crashed, crashed, 0)),
        users: None,
        spans: Some(s),
        bins: None,
    }
}

fn gate(new: Cohort, old: Cohort) -> Gate {
    of("release", &[new, old], None).unwrap()
}

/// 99.8% crash-free, 10 errors per 1,000 sessions, 1% of spans failed, p95 100 ms.
const BASE: ((u64, u64, u64), (u64, u64, f64)) = ((1_000, 2, 10), (1_000, 10, 100.0));

fn steady(value: &str) -> Cohort {
    release(value, BASE.0, BASE.1)
}

fn statuses(g: &Gate) -> Vec<Status> {
    g.checks.iter().map(|c| c.status).collect()
}

#[test]
fn a_release_as_good_as_the_one_before_looks_fine() {
    let g = gate(steady("1.5.0"), steady("1.4.0"));
    assert_eq!(g.verdict, Verdict::Fine);
    assert_eq!(statuses(&g), vec![Status::Ok; 4]);
    assert_eq!(
        (g.release.as_str(), g.baseline.as_str()),
        ("1.5.0", "1.4.0")
    );
    let limits: Vec<_> = g.checks.iter().map(|c| c.limit).collect();
    assert_eq!(
        limits,
        vec![Some(99.3), Some(15.0), Some(0.02), Some(125.0)]
    );
}

#[test]
fn each_check_goes_over_its_limit_on_its_own() {
    let crashes = release("n", (1_000, 8, 10), BASE.1);
    let errors = release("n", (1_000, 2, 16), BASE.1);
    let failed = release("n", BASE.0, (1_000, 21, 100.0));
    let slow = release("n", BASE.0, (1_000, 10, 126.0));
    let cases = [
        (crashes, [Status::Worse, Status::Ok, Status::Ok, Status::Ok]),
        (errors, [Status::Ok, Status::Worse, Status::Ok, Status::Ok]),
        (failed, [Status::Ok, Status::Ok, Status::Worse, Status::Ok]),
        (slow, [Status::Ok, Status::Ok, Status::Ok, Status::Worse]),
    ];
    for (new, expected) in cases {
        let g = gate(new, steady("o"));
        assert_eq!(g.verdict, Verdict::Worse);
        assert_eq!(statuses(&g), expected);
    }
}

#[test]
fn a_value_on_its_limit_is_not_over_it() {
    let g = gate(
        release("n", (1_000, 7, 10), (1_000, 10, 125.0)),
        steady("o"),
    );
    assert_eq!(g.verdict, Verdict::Fine);
}

#[test]
fn a_rate_near_zero_may_grow_by_its_slack() {
    let quiet = release("o", (1_000, 0, 0), (1_000, 0, 100.0));
    let new = release("n", (1_000, 0, 4), (1_000, 9, 100.0));
    assert_eq!(gate(new, quiet).verdict, Verdict::Fine);
}

#[test]
fn too_little_data_holds() {
    let few_sessions = release("n", (99, 0, 0), BASE.1);
    let g = gate(few_sessions, steady("o"));
    assert_eq!(
        statuses(&g),
        vec![Status::Unread, Status::Unread, Status::Ok, Status::Ok]
    );
    assert_eq!(g.verdict, Verdict::Fine);
    let nothing = release("n", (0, 0, 0), (0, 0, 0.0));
    let g = gate(nothing, steady("o"));
    assert_eq!(statuses(&g), vec![Status::Unread; 4]);
    assert_eq!(g.verdict, Verdict::Holding);
    assert!(g.reason.starts_with("Too little data"), "{}", g.reason);
}

#[test]
fn a_check_over_its_limit_beats_unread_checks() {
    let mut new = release("n", (1_000, 50, 10), (5, 0, 0.0));
    new.spans = None;
    let g = gate(new, steady("o"));
    assert_eq!(g.verdict, Verdict::Worse);
    assert_eq!(g.reason, "crash-free sessions is over its limit.");
}

#[test]
fn a_source_a_budget_cut_is_unread() {
    let cut = PerSource {
        spans: Some("2026-12-14T00:00:00Z".to_owned()),
        ..PerSource::default()
    };
    let new = release("n", BASE.0, (1_000, 900, 9_000.0));
    let g = of("release", &[new, steady("o")], Some(&cut)).unwrap();
    assert_eq!(
        statuses(&g),
        vec![Status::Ok, Status::Ok, Status::Unread, Status::Unread]
    );
    assert_eq!(g.verdict, Verdict::Fine);
}

fn seen_from(mut c: Cohort, from: &str) -> Cohort {
    c.seen = Some(Seen {
        from: from.to_owned(),
        to: "2026-12-15T10:00:00Z".to_owned(),
    });
    c
}

#[test]
fn the_release_first_seen_later_is_the_one_under_test_in_either_order() {
    let worse = || {
        seen_from(
            release("new", (1_000, 8, 10), BASE.1),
            "2026-12-14T10:00:00Z",
        )
    };
    let before = || seen_from(steady("old"), "2026-12-10T10:00:00Z");
    for cohorts in [[worse(), before()], [before(), worse()]] {
        let g = of("release", &cohorts, None).unwrap();
        assert_eq!(
            (g.release.as_str(), g.baseline.as_str(), g.verdict),
            ("new", "old", Verdict::Worse)
        );
    }
    let same = of(
        "release",
        &[release("a", (1_000, 8, 10), BASE.1), steady("b")],
        None,
    )
    .unwrap();
    assert_eq!((same.release.as_str(), same.baseline.as_str()), ("a", "b"));
}

#[test]
fn only_two_releases_have_a_gate() {
    assert!(of("environment", &[steady("a"), steady("b")], None).is_none());
    assert!(of("release", &[steady("a")], None).is_none());
    assert!(of("release", &[steady("a"), steady("b"), steady("c")], None).is_none());
}

#[test]
fn the_gate_serializes_with_snake_case_names() {
    let g = gate(release("n", (1_000, 8, 10), BASE.1), steady("o"));
    let v = serde_json::to_value(&g).unwrap();
    assert_eq!(v["verdict"], "worse");
    assert_eq!(v["checks"][0]["metric"], "crash_free");
    assert_eq!(v["checks"][0]["status"], "worse");
    assert_eq!(v["checks"][0]["limit"], 99.3);
}
