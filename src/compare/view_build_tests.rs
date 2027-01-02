use super::*;
use crate::{
    event::{ErrorEvent, Timestamp},
    retention::Days,
    test_support::scratch,
    traces::{AttrValue, SAMPLE_RATE, Span, SpanKind, SpanSource, SpanStatus, view::fixture},
};
use rusqlite::params;
use serde_json::{Value, json};
use std::path::PathBuf;

/// 2025-11-20 and 22 at 00:00 UTC, the first and last day of [`WINDOW`],
/// in unix milliseconds.
const DAY1: Timestamp = 1_763_596_800_000;
const DAY3: Timestamp = DAY1 + 2 * D;
const H: Timestamp = 3_600_000;
const D: Timestamp = 86_400_000;
const MS_NS: i64 = 1_000_000;
/// 2025-11-23 at 01:00 UTC, an hour after the window, in nanoseconds.
const NOW: i64 = (DAY3 + D + H) * MS_NS;
const CRASHED: i64 = 2 | 4;
const WINDOW: (&str, &str) = ("2025-11-20T00:00:00Z", "2025-11-23T00:00:00Z");
const PERCENTILES: &str =
    "Percentiles are within 1% and counts are of the spans stored, never scaled.";
const FEW: &str = "p95_ms is left out of a cohort with fewer than 20 spans and p99_ms of one with fewer than 100, as by nearest rank they would be its longest span.";

/// Span `n` of `project`, release `release` and service `service`,
/// lasting `ms` milliseconds and ending on 2025-11-22 at 12:00 plus `n`
/// ms, failed for every tenth.
fn span(n: u32, project: i64, (release, service): (&str, &str), segment: bool, ms: u64) -> Span {
    let id = n.to_le_bytes();
    let mut trace_id = [0; 16];
    trace_id[..4].copy_from_slice(&id);
    let mut span_id = [1; 8];
    span_id[..4].copy_from_slice(&id);
    Span {
        project_id: project,
        trace_id,
        span_id,
        parent_span_id: (!segment).then_some([9; 8]),
        end: (DAY3 + 12 * H) * MS_NS + i64::from(n) * MS_NS,
        duration: ms * 1_000_000,
        name: "GET /".into(),
        op: None,
        service: Some(service.into()),
        kind: SpanKind::Server,
        status: if n.is_multiple_of(10) {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        segment,
        source: SpanSource::SpanV2,
        attributes: vec![
            ("sentry.release".into(), AttrValue::Str(release.into())),
            (SAMPLE_RATE.into(), AttrValue::Float(1.0)),
        ],
        resource: None,
    }
}

/// Of `shop`: 30 entry spans of `1.5.0` on `api`, 1 to 30 ms, with 3
/// child spans, and 5 of `1.4.0` on `web`. Of `api`: 2 of `1.5.0`.
fn spans() -> Vec<Span> {
    let mut spans: Vec<Span> = (1..=30)
        .map(|i| span(i, 1, ("1.5.0", "api"), true, u64::from(i)))
        .collect();
    spans.extend((1..=3).map(|i| span(100 + i, 1, ("1.5.0", "api"), false, 50)));
    spans.extend((1..=5).map(|i| span(200 + i, 1, ("1.4.0", "web"), true, 10)));
    spans.extend((1..=2).map(|i| span(300 + i, 2, ("1.5.0", "api"), true, 10)));
    spans
}

/// A data directory with the projects `shop`, 1, and `api`, 2: errors,
/// sessions and users of `1.5.0` and `1.4.0` of `shop`, and [`spans`].
fn data(name: &str) -> PathBuf {
    let data = scratch(name);
    let c = store::open(&data).unwrap();
    for slug in ["shop", "api"] {
        store::create_project(&c, slug).unwrap();
    }
    let events = [
        (DAY3 + H, "1.5.0", "error", "boom"), // issue 1
        (DAY3 + H, "1.5.0", "error", "boom"),
        (DAY3 + 2 * H, "1.5.0", "warning", "slow"), // issue 2
        (DAY1 + 5 * H, "1.4.0", "fatal", "crash"),  // issue 3
    ];
    for (i, (at, release, level, message)) in events.into_iter().enumerate() {
        let raw = json!({
            "event_id": format!("{:032x}", i + 1),
            "message": message,
            "level": level,
            "release": release,
            "environment": "production",
        });
        let e = ErrorEvent {
            timestamp: at,
            received_at: at,
            ..ErrorEvent::parse(raw).unwrap()
        };
        store::insert(&c, 1, &e).unwrap();
    }
    let sessions = [
        (DAY3 + H, "1.5.0", [10, 2, 1, 0]),
        (DAY1 + H, "1.4.0", [4, 0, 0, 0]),
    ];
    for (hour, release, n) in sessions {
        c.execute(
            "INSERT INTO release_sessions VALUES (1, ?1, ?2, 'production', ?3, ?4, ?5, ?6)",
            params![hour, release, n[0], n[1], n[2], n[3]],
        )
        .unwrap();
    }
    users(&c, 1..=4);
    fixture::write(&data, spans());
    data
}

/// Users of `1.5.0` on 2025-11-22, the last of them crashed.
fn users(c: &Connection, ids: std::ops::RangeInclusive<i64>) {
    let last = *ids.end();
    for user in ids {
        let flags = if user == last { CRASHED } else { 0 };
        c.execute(
            "INSERT INTO release_users VALUES (?1, 1, '1.5.0', 'production', ?2, ?3)",
            params![DAY3, user, flags],
        )
        .unwrap();
    }
}

/// A budget never spent.
fn ample() -> Budget {
    let hour = Duration::from_secs(3_600);
    Budget {
        sqlite: hour,
        spans: hour,
    }
}

/// What `dimension` of `project` over `values` answers over [`WINDOW`]
/// at [`NOW`], with `distribution` and `segment` given.
fn compare(
    data: &Path,
    (dimension, project, values): (&str, Option<&str>, Option<&[&str]>),
    (segment, distribution): (bool, bool),
) -> Result<CompareView> {
    let values = values.map(|v| v.iter().map(|s| (*s).to_owned()).collect());
    let question = Question::parse(dimension, project.map(str::to_owned), values).unwrap();
    let call = Call {
        question: &question,
        window: Window::parse(Some(WINDOW.0), Some(WINDOW.1), NOW).unwrap(),
        segment,
        distribution,
    };
    build(data, &call, Defaults::default(), NOW, ample())
}

fn releases(data: &Path, values: &[&str]) -> CompareView {
    compare(data, ("release", Some("shop"), Some(values)), (true, false)).unwrap()
}

/// Each cohort's span count, errors, and whether it has p95 and p99.
fn span_counts(v: &CompareView) -> Vec<(u64, u64, bool, bool)> {
    v.cohorts
        .iter()
        .map(|c| {
            let s = c.spans.as_ref().unwrap();
            (s.count, s.errors, s.p95_ms.is_some(), s.p99_ms.is_some())
        })
        .collect()
}

fn to_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

#[test]
fn a_release_comparison_gives_the_window_and_each_block_it_reads() {
    let data = data("compare-build-release");
    let v = releases(&data, &["1.5.0", "1.4.0"]);
    assert_eq!(
        (v.dimension.as_str(), v.project.as_deref()),
        ("release", Some("shop"))
    );
    assert_eq!((v.since.as_str(), v.until.as_str()), WINDOW);
    assert_eq!(v.hours, 72);
    assert_eq!(
        to_json(&v.users_days),
        json!({"from": "2025-11-20", "to": "2025-11-22"})
    );
    let [new, old] = &v.cohorts[..] else {
        panic!("{v:?}")
    };
    assert_eq!(
        to_json(new).as_object().unwrap().keys().collect::<Vec<_>>(),
        ["errors", "seen", "sessions", "spans", "users", "value"]
    );
    assert_eq!(new.value, "1.5.0");
    assert_eq!(
        to_json(&new.seen),
        json!({"from": "2025-11-22T01:00:00Z", "to": "2025-11-22T02:00:00Z"})
    );
    assert_eq!(
        to_json(&new.errors),
        json!({"events": 3, "errors": 2, "per_hour": 0.04, "per_1k_sessions": 300.0,
               "issues": 2, "top_issues": [
                   {"id": 1, "title": "boom", "events": 2, "only_here": true},
                   {"id": 2, "title": "slow", "events": 1, "only_here": true}]})
    );
    assert_eq!(
        to_json(&new.sessions),
        json!({"started": 10, "errored": 2, "crashed": 1, "abnormal": 0,
               "crash_free": 90.0, "errored_share": 20.0})
    );
    assert_eq!(
        to_json(&new.users),
        json!({"users": 4, "errored_users": 1, "crashed_users": 1, "crash_free_users": 75.0})
    );
    let spans = new.spans.as_ref().unwrap();
    assert_eq!((spans.count, spans.errors, spans.error_rate), (30, 3, 0.1));
    assert!(spans.p50_ms.is_some() && spans.max_ms.is_some());
    assert_eq!(old.value, "1.4.0");
    assert_eq!(old.users, None, "1.4.0 has no user");
    assert_eq!(
        to_json(&old.errors)["top_issues"],
        json!([{"id": 3, "title": "crash", "events": 1, "only_here": true}])
    );
    assert_eq!(old.sessions.as_ref().unwrap().started, 4);
    assert_eq!(
        span_counts(&v),
        [(30, 3, true, false), (5, 0, false, false)]
    );
    assert_eq!(
        (&v.edges_ms, &v.from, &v.unscanned_to),
        (&None, &None, &None)
    );
    assert!(old.bins.is_none() && new.bins.is_none());
    assert_eq!(v.notes, [PERCENTILES, FEW]);
}

#[test]
fn two_releases_carry_a_gate_and_nothing_else_does() {
    let data = data("compare-build-gate");
    for values in [["1.5.0", "1.4.0"], ["1.4.0", "1.5.0"]] {
        let gate = releases(&data, &values).gate.unwrap();
        // 10 and 4 sessions, under the 100 each check needs.
        assert_eq!(
            (gate.release.as_str(), gate.baseline.as_str(), gate.verdict),
            ("1.5.0", "1.4.0", gate::Verdict::Holding),
            "{values:?}"
        );
    }
    assert!(releases(&data, &["1.5.0", "1.4.0", "1.3.0"]).gate.is_none());
    let env = (
        "environment",
        Some("shop"),
        Some(&["production", "staging"][..]),
    );
    assert!(compare(&data, env, (true, false)).unwrap().gate.is_none());
}

#[test]
fn values_left_out_compare_the_two_newest_releases_and_name_them() {
    let data = data("compare-build-newest");
    let v = compare(&data, ("release", Some("shop"), None), (true, false)).unwrap();
    let values: Vec<&str> = v.cohorts.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(values, ["1.5.0", "1.4.0"]);
    assert_eq!(
        v.notes[0],
        "values were left out, so the two newest releases of shop first seen before until in errors or sessions are compared: \"1.5.0\" and \"1.4.0\""
    );
}

#[test]
fn a_service_comparison_reads_spans_only() {
    let data = data("compare-build-service");
    let v = compare(
        &data,
        ("service", Some("shop"), Some(&["api", "web"])),
        (true, false),
    )
    .unwrap();
    assert_eq!(v.users_days, None);
    for c in &v.cohorts {
        let blocks = (&c.seen, &c.errors, &c.sessions, &c.users);
        assert_eq!(blocks, (&None, &None, &None, &None), "{c:?}");
    }
    assert_eq!(
        span_counts(&v),
        [(30, 3, true, false), (5, 0, false, false)]
    );
    assert_eq!(v.from, None);
}

#[test]
fn segment_false_counts_the_child_spans_too() {
    let data = data("compare-build-segment");
    let v = compare(
        &data,
        ("release", Some("shop"), Some(&["1.5.0", "1.4.0"])),
        (false, false),
    )
    .unwrap();
    assert_eq!(span_counts(&v)[0].0, 33);
}

#[test]
fn distribution_adds_the_shared_edges_and_each_cohorts_bins() {
    let data = data("compare-build-bins");
    let v = compare(
        &data,
        ("release", Some("shop"), Some(&["1.5.0", "1.4.0"])),
        (true, true),
    )
    .unwrap();
    let edges = v.edges_ms.as_ref().unwrap();
    for c in &v.cohorts {
        let bins = c.bins.as_ref().unwrap();
        assert_eq!(bins.len() + 1, edges.len());
        assert_eq!(bins.iter().sum::<u64>(), c.spans.as_ref().unwrap().count);
    }
}

#[test]
fn projects_are_compared_by_slug_and_name_no_issue_as_only_theirs() {
    let data = data("compare-build-projects");
    let v = compare(
        &data,
        ("project", None, Some(&["shop", "api"])),
        (true, false),
    )
    .unwrap();
    assert_eq!(v.project, None);
    let [shop, api] = &v.cohorts[..] else {
        panic!("{v:?}")
    };
    let errors = shop.errors.as_ref().unwrap();
    assert_eq!(errors.events, 4);
    assert!(errors.top_issues.iter().all(|i| i.only_here.is_none()));
    assert_eq!(api.errors.as_ref().unwrap().events, 0);
    assert_eq!(api.sessions.as_ref().unwrap().started, 0);
    assert_eq!(
        span_counts(&v),
        [(35, 3, true, false), (2, 0, false, false)]
    );
}

#[test]
fn a_value_that_matched_nothing_is_named() {
    let data = data("compare-build-nothing");
    let v = releases(&data, &["1.5.0", "1.5.O"]);
    let nothing = &v.cohorts[1];
    assert_eq!(nothing.errors.as_ref().unwrap().events, 0);
    assert_eq!(nothing.spans.as_ref().unwrap().count, 0);
    assert_eq!(
        v.notes.last().unwrap(),
        "nothing in any source matched \"1.5.O\": a value matches byte for byte, case included, so check its spelling against what your apps send."
    );
}

#[test]
fn a_spent_budget_leaves_the_users_out_and_says_where_it_stopped() {
    let data = data("compare-build-spent");
    // Enough rows that the count runs past the progress handler's steps.
    users(&store::open(&data).unwrap(), 100..=1_100);
    let question = Question::parse(
        "release",
        Some("shop".to_owned()),
        Some(vec!["1.5.0".to_owned(), "9.9.9".to_owned()]),
    )
    .unwrap();
    let call = Call {
        question: &question,
        window: Window::parse(Some(WINDOW.0), Some(WINDOW.1), NOW).unwrap(),
        segment: true,
        distribution: false,
    };
    let spent = Budget {
        sqlite: Duration::ZERO,
        ..ample()
    };
    let v = build(&data, &call, Defaults::default(), NOW, spent).unwrap();
    assert!(v.cohorts.iter().all(|c| c.users.is_none()));
    assert_eq!(
        to_json(&v.unscanned_to),
        json!({"errors": WINDOW.1, "sessions": WINDOW.1})
    );
    assert_eq!(
        v.notes[2..],
        [
            "users are left out of every cohort: counting them took longer than the 1 s the errors, sessions and users have, and a shorter window brings them back.",
            "nothing in any source matched \"9.9.9\" in what was read before a budget ran out: a value matches byte for byte, case included, so check its spelling against what your apps send."
        ]
    );
}

#[test]
fn unknown_projects_and_those_being_removed_are_refused_as_missing() {
    let data = data("compare-build-missing");
    let refusal = |(dimension, project, values)| {
        let e = compare(&data, (dimension, project, values), (true, false)).unwrap_err();
        assert!(e.downcast_ref::<Missing>().is_some(), "{e:#}");
        e.to_string()
    };
    let unknown = "unknown project \"nope\"";
    let pair: &[&str] = &["1.5.0", "1.4.0"];
    assert_eq!(refusal(("release", Some("nope"), Some(pair))), unknown);
    let slugs: &[&str] = &["shop", "nope"];
    assert_eq!(refusal(("project", None, Some(slugs))), unknown);
    fixture::remove(&data, 2, "api");
    assert!(
        refusal(("release", Some("api"), Some(pair)))
            .starts_with("project \"api\" is being removed: ")
    );
    let slugs: &[&str] = &["shop", "api"];
    assert!(
        refusal(("project", None, Some(slugs))).starts_with("project \"api\" is being removed: ")
    );
}

/// A call of `dimension` over `values` and [`WINDOW`], with `shop` as
/// its project unless the dimension is `project`.
fn question(dimension: &str, values: &[&str]) -> Question {
    let project = (dimension != "project").then(|| "shop".to_owned());
    let values = values.iter().map(|s| (*s).to_owned()).collect();
    Question::parse(dimension, project, Some(values)).unwrap()
}

fn call(question: &Question) -> Call<'_> {
    Call {
        question,
        window: Window::parse(Some(WINDOW.0), Some(WINDOW.1), NOW).unwrap(),
        segment: true,
        distribution: false,
    }
}

/// Each cohort's events, `per_hour`, sessions started and users.
fn sql_counts(v: &CompareView) -> Vec<(u64, f64, u64, Option<u64>)> {
    v.cohorts
        .iter()
        .map(|c| {
            let e = c.errors.as_ref().unwrap();
            let started = c.sessions.as_ref().unwrap().started;
            (
                e.events,
                e.per_hour,
                started,
                c.users.as_ref().map(|u| u.users),
            )
        })
        .collect()
}

/// `from` and `users_days` as JSON.
fn starts(v: &CompareView) -> (Value, Value) {
    (to_json(&v.from), to_json(&v.users_days))
}

#[test]
fn errors_and_sessions_start_where_their_retention_does() {
    let data = data("compare-build-from");
    let question = question("release", &["1.5.0", "1.4.0"]);
    let call = call(&question);
    let errors = |days| Defaults {
        errors: Days::new(days).unwrap(),
        ..Defaults::default()
    };
    // Errors kept 2 days from 2025-11-23 01:00 start on 2025-11-21 01:00,
    // and sessions are read over the same hours, so neither counts the
    // first day, and per_hour divides by the 47 hours read.
    let v = build(&data, &call, errors(2), NOW, ample()).unwrap();
    let day2 = "2025-11-21T01:00:00Z";
    assert_eq!(
        starts(&v),
        (
            json!({"errors": day2, "sessions": day2}),
            json!({"from": "2025-11-21", "to": "2025-11-22"})
        )
    );
    assert_eq!(sql_counts(&v), [(3, 0.06, 10, Some(4)), (0, 0.0, 0, None)]);
    assert_eq!(v.hours, 72);
    // 88 days later, the sessions kept start on 2025-11-21, and errors
    // kept 365 days start before the window, so both start there.
    let later = NOW + 88 * D * MS_NS;
    let v = build(&data, &call, errors(365), later, ample()).unwrap();
    let day2 = "2025-11-21T00:00:00Z";
    assert_eq!(
        (&to_json(&v.from)["errors"], &to_json(&v.from)["sessions"]),
        (&json!(day2), &json!(day2))
    );
    assert_eq!(sql_counts(&v), [(3, 0.06, 10, Some(4)), (0, 0.0, 0, None)]);
    // Errors kept 2 days then keep none of the window: both start at its
    // until, nothing is read and every cohort counts zero.
    let v = build(&data, &call, errors(2), later, ample()).unwrap();
    assert_eq!(
        (&to_json(&v.from)["errors"], &to_json(&v.from)["sessions"]),
        (&json!(WINDOW.1), &json!(WINDOW.1))
    );
    assert_eq!(v.users_days, None);
    assert_eq!(sql_counts(&v), [(0, 0.0, 0, None); 2]);
    assert!(v.cohorts.iter().all(|c| c.seen.is_none()), "{v:?}");
    assert_eq!(v.unscanned_to, None);
    // Spans kept 30 days keep none of it either, so the values are not
    // blamed for matching nothing.
    assert_eq!(to_json(&v.from)["spans"], json!(WINDOW.1));
    assert_eq!(
        v.notes.last().unwrap(),
        "no source keeps any of the window, so nothing matched \"1.5.0\", \"1.4.0\": retention deleted what is older, and a later since reads what is kept."
    ); // The web UI reads the state as a field, not from the words.
    assert!(v.read.none_kept && !v.read.users_cut);
}

#[test]
fn projects_start_where_the_one_that_keeps_errors_least_does() {
    let data = data("compare-build-from-projects");
    let c = store::open(&data).unwrap();
    let change = retention::Change {
        project: "api".into(),
        logs_days: None,
        errors_days: Some(retention::Setting::Days(2)),
        traces_days: None,
        metrics_days: None,
    };
    retention::set(&c, &change, retention::By::Person)
        .unwrap()
        .unwrap();
    let question = question("project", &["shop", "api"]);
    let v = build(&data, &call(&question), Defaults::default(), NOW, ample()).unwrap();
    // api keeps errors from 2025-11-21 01:00, so shop is read from there
    // too and its first day's error and sessions are left out.
    let day2 = "2025-11-21T01:00:00Z";
    assert_eq!(
        starts(&v),
        (
            json!({"errors": day2, "sessions": day2}),
            json!({"from": "2025-11-21", "to": "2025-11-22"})
        )
    );
    assert_eq!(sql_counts(&v), [(3, 0.06, 10, Some(4)), (0, 0.0, 0, None)]);
}

#[test]
fn spans_pass_on_where_they_start_and_where_their_budget_cut_them() {
    let data = data("compare-build-spans-from");
    let question = question("release", &["1.5.0", "1.4.0"]);
    let call = call(&question);
    // Spans kept a day from 2025-11-23 01:00 start on 2025-11-22.
    let defaults = Defaults {
        traces: Days::new(1).unwrap(),
        ..Defaults::default()
    };
    let v = build(&data, &call, defaults, NOW, ample()).unwrap();
    assert_eq!(to_json(&v.from), json!({"spans": "2025-11-22T00:00:00Z"}));
    assert_eq!(span_counts(&v)[0].0, 30);
    let spent = Budget {
        spans: Duration::ZERO,
        ..ample()
    };
    let v = build(&data, &call, Defaults::default(), NOW, spent).unwrap();
    assert_eq!(
        to_json(&v.unscanned_to),
        json!({"spans": "2025-11-22T23:59:59.999999999Z"})
    );
    assert_eq!(span_counts(&v), [(0, 0, false, false); 2]);
    assert_eq!(v.cohorts[0].errors.as_ref().unwrap().events, 3);
}

#[test]
fn cold_and_sample_rate_are_given_as_the_span_read_gives_them() {
    let hot = data("compare-build-sample-rate");
    let question = question("release", &["1.5.0", "1.4.0"]);
    let call = call(&question);
    let v = build(&hot, &call, Defaults::default(), NOW, ample()).unwrap();
    assert_eq!(to_json(&v.sample_rate), json!({"low": 1.0, "high": 1.0}));
    assert_eq!(v.cold, None);
    let cold = scratch("compare-build-cold");
    let c = store::open(&cold).unwrap();
    store::create_project(&c, "shop").unwrap();
    traces::store::write_cold(
        &traces::store::dir(&cold),
        spans(),
        time::day_of(DAY3 * MS_NS),
    );
    let v = build(&cold, &call, Defaults::default(), NOW, ample()).unwrap();
    assert_eq!(span_counts(&v)[0].0, 30);
    let note = v.cold.as_ref().unwrap();
    assert_eq!(
        (
            note.cold_from.as_str(),
            note.cold_to.as_str(),
            note.unscanned_to.as_deref()
        ),
        (
            "2025-11-22T00:00:00Z",
            "2025-11-22T23:59:59.999999999Z",
            None
        )
    );
    assert_eq!(to_json(&v.sample_rate), json!({"low": 1.0, "high": 1.0}));
}

#[test]
fn users_cut_alone_says_nothing_matched_only_in_what_was_read() {
    let question = question("release", &["1.5.0", "9.9.9"]);
    let call = call(&question);
    let resolved = Resolved {
        project: Some((1, "shop".to_owned())),
        cohorts: vec![(1, "1.5.0".to_owned()), (1, "9.9.9".to_owned())],
        picked: false,
    };
    let counts = Counts {
        read: Some(call.window),
        counted: sqlite::Read {
            users_cut: true,
            ..sqlite::Read::nothing(2)
        },
    };
    let span = |count| spans::Counted {
        spans: SpanNumbers::of(count, 0, [MS_NS.cast_unsigned(); 4]),
        hist: traces::store::query::Histogram::new(),
    };
    let read = spans::Read {
        cohorts: vec![span(3), span(0)],
        from: None,
        unscanned_to: None,
        cold: None,
        sample_rate: None,
    };
    let v = assemble(&call, &resolved, Some(counts), read);
    assert_eq!(v.unscanned_to, None);
    assert_eq!(
        v.read,
        Read {
            users_cut: true,
            none_kept: false
        }
    );
    assert_eq!(
        v.notes[2..],
        [
            "users are left out of every cohort: counting them took longer than the 1 s the errors, sessions and users have, and a shorter window brings them back.",
            "nothing in any source matched \"9.9.9\" in what was read before a budget ran out: a value matches byte for byte, case included, so check its spelling against what your apps send."
        ]
    );
}
