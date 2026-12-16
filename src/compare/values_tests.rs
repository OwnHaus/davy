use super::*;
use crate::{
    event::ErrorEvent,
    retention::Days,
    test_support::scratch,
    traces::{AttrValue, SAMPLE_RATE, Span, SpanKind, SpanSource, SpanStatus, view::fixture},
};
use serde_json::json;
use std::path::PathBuf;

/// 2025-11-20 00:00 UTC in unix milliseconds.
const T: i64 = 1_763_596_800_000;
const H: i64 = 3_600_000;
const MS: i64 = 1_000_000;
/// An hour, so a loaded machine cuts no read short.
const AMPLE: Duration = Duration::from_secs(3_600);

/// The window from `T` to a day later, read at its end.
fn day() -> Window {
    let (since, until) = (time::rfc3339(T * MS), time::rfc3339((T + 24 * H) * MS));
    Window::parse(Some(&since), Some(&until), (T + 24 * H) * MS).unwrap()
}

/// A data directory with the projects `shop` and `api`.
fn data(name: &str) -> PathBuf {
    let data = scratch(name);
    let c = store::open(&data).unwrap();
    for slug in ["shop", "api"] {
        store::create_project(&c, slug).unwrap();
    }
    data
}

fn defaults() -> Defaults {
    Defaults {
        traces: Days::new(30).unwrap(),
        ..Defaults::default()
    }
}

/// The values of `dimension` for `project` over [`day`] within `budget`.
fn list_of(data: &Path, dimension: &str, project: Option<&str>, budget: Duration) -> Values {
    let dimension = Dimension::parse(dimension).unwrap();
    let window = day();
    let ask = Ask {
        dimension: &dimension,
        project,
        window: &window,
    };
    list(data, &ask, defaults(), window.until(), budget).unwrap()
}

fn names(v: &Values) -> Vec<&str> {
    v.values.iter().map(|v| v.value.as_str()).collect()
}

/// A row of `release_sessions` of `project` at `hour`.
fn session(c: &Connection, project: i64, hour: i64, (release, environment): (&str, &str)) {
    c.execute(
        "INSERT INTO release_sessions VALUES (?1, ?2, ?3, ?4, 1, 0, 0, 0)",
        params![project, hour, release, environment],
    )
    .unwrap();
}

/// Error event `n` of `project` in `environment`, received at `at`.
fn event(c: &Connection, project: i64, n: u32, at: i64, environment: &str) {
    let raw = json!({"event_id": format!("{n:032x}"), "message": "boom",
                     "level": "error", "environment": environment});
    let e = ErrorEvent {
        timestamp: at,
        received_at: at,
        ..ErrorEvent::parse(raw).unwrap()
    };
    store::insert(c, project, &e).unwrap();
}

#[test]
fn releases_are_the_newest_fifty_first_seen_before_until() {
    let data = data("values-releases");
    let c = store::open(&data).unwrap();
    for i in 0..60_i64 {
        c.execute(
            "INSERT INTO releases VALUES (1, ?1, ?2)",
            params![format!("1.{i:02}"), T + i * 60_000],
        )
        .unwrap();
    }
    // Errors received after its first session's hour began: first seen
    // at that hour, up to an hour early.
    c.execute(
        "INSERT INTO releases VALUES (1, '3.0', ?1)",
        [T + 20 * H + 1],
    )
    .unwrap();
    session(&c, 1, T + 20 * H, ("3.0", "production"));
    // Sessions alone, and on the same millisecond the greater version
    // first.
    session(&c, 1, T + 10 * H, ("2.0", "production"));
    session(&c, 1, T + 10 * H, ("2.1", "production"));
    // After until, of no release, and of another project: none.
    c.execute("INSERT INTO releases VALUES (1, '9.0', ?1)", [T + 24 * H])
        .unwrap();
    session(&c, 1, T + 11 * H, ("", "production"));
    c.execute("INSERT INTO releases VALUES (2, '8.0', ?1)", [T + 12 * H])
        .unwrap();
    let v = list_of(&data, "release", Some("shop"), AMPLE);
    assert_eq!(v.values.len(), 50);
    assert_eq!(names(&v)[..5], ["3.0", "2.1", "2.0", "1.59", "1.58"]);
    assert_eq!(names(&v)[49], "1.13");
    let seen: Vec<_> = v.values[..4].iter().map(|v| v.seen.as_deref()).collect();
    assert_eq!(
        seen,
        [
            Some("2025-11-20T20:00:00Z"),
            Some("2025-11-20T10:00:00Z"),
            Some("2025-11-20T10:00:00Z"),
            Some("2025-11-20T00:59:00Z"),
        ]
    );
    assert_eq!(v.read, Read::default());
}

#[test]
fn environments_are_the_fifty_seen_last_so_junk_cannot_push_one_out() {
    let data = data("values-environments");
    let c = store::open(&data).unwrap();
    for n in 0..60 {
        event(&c, 1, n, T + i64::from(n) * 1_000, &format!("junk-{n:02}"));
    }
    // Seen last by its errors and by its sessions in the window.
    event(&c, 1, 100, T + 5 * H, "production");
    session(&c, 1, T + 6 * H, ("1.0", "staging"));
    // Sessions before the window, of no environment, and another
    // project's environment: none.
    session(&c, 1, T - H, ("1.0", "old"));
    session(&c, 1, T + 7 * H, ("1.0", ""));
    event(&c, 2, 101, T + 8 * H, "elsewhere");
    let v = list_of(&data, "environment", Some("shop"), AMPLE);
    assert_eq!(v.values.len(), 50);
    assert_eq!(
        names(&v)[..4],
        ["staging", "production", "junk-59", "junk-58"]
    );
    assert_eq!(names(&v)[49], "junk-12");
    assert_eq!(v.read, Read::default());
}

/// The statements of the lists read the project's rows by an index and
/// never a whole table, on the real schema without statistics.
#[test]
fn the_sqlite_lists_read_only_the_project() {
    let data = data("values-plans");
    let c = store::open(&data).unwrap();
    let lists: [(&str, &[i64], &str); 2] = [
        (ENVIRONMENTS, &[1, 0, T, 50], "issue_tags_issue"),
        (
            errors::FIRST_SEEN,
            &[1, T, 50],
            "sqlite_autoindex_releases_1",
        ),
    ];
    for (sql, bound, index) in lists {
        let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let plan: Vec<String> = q
            .query_map(rusqlite::params_from_iter(bound), |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains(index), "{plan}");
        assert!(
            plan.contains("release_sessions USING PRIMARY KEY (project_id=?"),
            "{plan}"
        );
        let scans = plan.lines().filter(|l| l.starts_with("SCAN "));
        assert!(
            scans.clone().all(|l| l.starts_with("SCAN (subquery")),
            "{plan}"
        );
    }
}

/// Entry span `n` of project 1 of `service`.
fn span(n: u32, service: &str) -> Span {
    let id = n.to_le_bytes();
    let mut trace_id = [0; 16];
    trace_id[..4].copy_from_slice(&id);
    Span {
        project_id: 1,
        trace_id,
        span_id: [1; 8],
        parent_span_id: None,
        end: (T + 12 * H) * MS + i64::from(n),
        duration: 1_000_000,
        name: "GET /".into(),
        op: None,
        service: Some(service.into()),
        kind: SpanKind::Server,
        status: SpanStatus::Ok,
        segment: true,
        source: SpanSource::SpanV2,
        attributes: vec![(SAMPLE_RATE.into(), AttrValue::Float(1.0))],
        resource: None,
    }
}

#[test]
fn services_are_the_fifty_with_the_most_spans_without_the_empty_one() {
    let data = data("values-services");
    let mut spans = Vec::new();
    let mut n = 0;
    // Service `s<i>` has i spans; the empty one has the most.
    for (count, service) in (1..=55)
        .map(|i| (i, format!("s{i:02}")))
        .chain([(80, String::new())])
    {
        for _ in 0..count {
            n += 1;
            spans.push(span(n, &service));
        }
    }
    fixture::write(&data, spans);
    let v = list_of(&data, "service", Some("shop"), AMPLE);
    assert_eq!(v.values.len(), 50);
    assert_eq!((names(&v)[0], names(&v)[49]), ("s55", "s06"));
    assert!(v.values.iter().all(|v| v.seen.is_none()));
    assert_eq!(v.read, Read::default());
}

#[test]
fn projects_are_fifty_live_slugs_by_name() {
    let data = scratch("values-projects");
    let c = store::open(&data).unwrap();
    for i in 0..55 {
        store::create_project(&c, &format!("p{i:02}")).unwrap();
    }
    fixture::remove(&data, 1, "p00");
    let v = list_of(&data, "project", None, AMPLE);
    assert_eq!(v.values.len(), 50);
    assert_eq!((names(&v)[0], names(&v)[49]), ("p01", "p50"));
    let window = day();
    let ask = Ask {
        dimension: &Dimension::Release,
        project: Some("p00"),
        window: &window,
    };
    let e = list(&data, &ask, defaults(), window.until(), AMPLE).unwrap_err();
    assert!(e.downcast_ref::<Missing>().is_some(), "{e}");
}

/// A spent budget leaves each list empty and says it was cut, so an empty
/// list never reads as complete.
#[test]
fn a_spent_budget_cuts_releases_environments_and_services() {
    let data = data("values-cut");
    let c = store::open(&data).unwrap();
    c.execute("INSERT INTO releases VALUES (1, '1.0', ?1)", [T + H])
        .unwrap();
    event(&c, 1, 1, T + H, "production");
    fixture::write(&data, vec![span(1, "api")]);
    for dimension in ["release", "environment", "service"] {
        let v = list_of(&data, dimension, Some("shop"), Duration::ZERO);
        assert_eq!(v.values, [], "{dimension}");
        assert_eq!(
            v.read.unscanned_to.as_deref(),
            Some("2025-11-20T23:59:59.999999999Z"),
            "{dimension}"
        );
        let whole = list_of(&data, dimension, Some("shop"), AMPLE);
        assert_eq!((whole.values.len(), whole.read), (1, Read::default()));
    }
    let v = list_of(&data, "project", None, Duration::ZERO);
    assert_eq!(names(&v), ["api", "shop"]);
}
