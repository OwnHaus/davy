//! The contract of the compare page's routes: each answer is what
//! `compare::view` builds with its distribution, the tool's refusals are
//! `400`, a project unknown or being removed `404`, both routes are
//! unknown without `--unstable-compare`, a ninth read waits, and the
//! values the builder offers per dimension.

use super::{NO_HASH_WAIT, Ui, build_on, status_cache};
use crate::{
    compare::{
        Dimension, Question, Window,
        view::{self, Budget, Call},
    },
    event::{ErrorEvent, Timestamp},
    retention::{Days, Defaults},
    store, time,
    traces::{AttrValue, SAMPLE_RATE, Span, SpanKind, SpanSource, SpanStatus, view::fixture},
    ui::compare::ComparePage,
};
use rusqlite::params;
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

const H: Timestamp = 3_600_000;
const MS_NS: i64 = 1_000_000;

/// The start of the current hour, unix milliseconds: the fixture is laid
/// out back from it, as retention counts from now.
fn hour() -> Timestamp {
    let now = time::now_ms();
    now - now.rem_euclid(H)
}

/// The 48 hours before `h`, RFC 3339.
fn window(h: Timestamp) -> (String, String) {
    (
        time::rfc3339((h - 48 * H) * MS_NS),
        time::rfc3339(h * MS_NS),
    )
}

fn retention() -> Defaults {
    Defaults {
        traces: Days::new(30).unwrap(),
        ..Defaults::default()
    }
}

/// Error event `n` of `api`, of `release` in `environment`, at `at`.
fn event(c: &rusqlite::Connection, n: u32, at: Timestamp, (release, environment): (&str, &str)) {
    let raw = json!({"event_id": format!("{n:032x}"), "message": format!("boom {n}"),
                     "level": "error", "release": release, "environment": environment});
    let e = ErrorEvent {
        timestamp: at,
        received_at: at,
        ..ErrorEvent::parse(raw).unwrap()
    };
    store::insert(c, 1, &e).unwrap();
}

/// Span `n` of `project`, of `release` and `service`, ending at `end`
/// (unix ms) plus `n` ms, an entry span when `segment`.
fn span(n: u32, (project, end): (i64, Timestamp), (release, service): (&str, &str)) -> Span {
    let id = n.to_le_bytes();
    let mut trace_id = [0; 16];
    trace_id[..4].copy_from_slice(&id);
    let mut span_id = [1; 8];
    span_id[..4].copy_from_slice(&id);
    Span {
        project_id: project,
        trace_id,
        span_id,
        parent_span_id: None,
        end: (end + i64::from(n)) * MS_NS,
        duration: u64::from(n) * 1_000_000,
        name: "GET /".into(),
        op: None,
        service: Some(service.into()),
        kind: SpanKind::Server,
        status: if n.is_multiple_of(4) {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        segment: true,
        source: SpanSource::SpanV2,
        attributes: vec![
            ("sentry.release".into(), AttrValue::Str(release.into())),
            (
                "sentry.environment".into(),
                AttrValue::Str("production".into()),
            ),
            (SAMPLE_RATE.into(), AttrValue::Float(1.0)),
        ],
        resource: None,
    }
}

/// Projects `api`, `web` and `gone`, being removed. `api` has errors of
/// `2.0` and `1.0` in `production`, sessions of `2.0` in `staging` in
/// the window and of `1.0` in `old` before it, which makes `1.0` first
/// seen there, and spans of the services `api` and `worker`,
/// one not an entry span of `inner`; `web` has spans of `web`.
fn seed(data: &Path, h: Timestamp) {
    let c = store::open(data).unwrap();
    for slug in ["api", "web"] {
        store::create_project(&c, slug).unwrap();
    }
    let (gone, _key) = store::create_project(&c, "gone").unwrap();
    fixture::remove(data, gone, "gone");
    event(&c, 1, h - 2 * H, ("2.0", "production"));
    event(&c, 2, h - 3 * H, ("2.0", "production"));
    event(&c, 3, h - 30 * H, ("1.0", "production"));
    for (at, release, environment) in [(h - 2 * H, "2.0", "staging"), (h - 100 * H, "1.0", "old")] {
        c.execute(
            "INSERT INTO release_sessions VALUES (1, ?1, ?2, ?3, 6, 3, 1, 0)",
            params![at, release, environment],
        )
        .unwrap();
    }
    let mut spans: Vec<Span> = (1..=12)
        .map(|n| span(n, (1, h - 2 * H), ("2.0", "api")))
        .collect();
    spans.extend((13..=16).map(|n| span(n, (1, h - 30 * H), ("1.0", "worker"))));
    let mut inner = span(17, (1, h - 2 * H), ("2.0", "inner"));
    (inner.parent_span_id, inner.segment) = (Some([1; 8]), false);
    spans.push(inner);
    spans.extend((18..=20).map(|n| span(n, (2, h - 5 * H), ("3.0", "web"))));
    fixture::write(data, spans);
}

/// The server on the seeded data `name` with the compare routes on, the
/// data directory, the hour the fixture counts back from and a person's
/// cookie.
fn seeded(name: &str) -> (Ui, std::path::PathBuf, Timestamp, String) {
    let data = crate::test_support::scratch(name);
    let h = hour();
    seed(&data, h);
    let s = build_on(&data, NO_HASH_WAIT, None, retention(), status_cache(&data));
    let cookie = s.person("ann@example.com", time::now_ms());
    (s, data, h, cookie)
}

/// `route` with `pairs` and the window of `h` as its query string.
fn uri(route: &str, h: Timestamp, pairs: &[(&str, &str)]) -> String {
    let (since, until) = window(h);
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.extend_pairs(pairs);
    q.extend_pairs([("since", since.as_str()), ("until", until.as_str())]);
    format!("{route}?{}", q.finish())
}

/// What `compare::view` builds for the question, with the distribution.
fn built(
    data: &Path,
    h: Timestamp,
    (dimension, project, values): (&str, Option<&str>, &[&str]),
    segment: bool,
) -> Value {
    let values = (!values.is_empty()).then(|| values.iter().map(|v| (*v).to_owned()).collect());
    let question = Question::parse(dimension, project.map(str::to_owned), values).unwrap();
    let (since, until) = window(h);
    let call = Call {
        question: &question,
        window: Window::parse(Some(&since), Some(&until), time::now_ns()).unwrap(),
        segment,
        distribution: true,
    };
    let view = view::build(data, &call, retention(), time::now_ns(), Budget::SERVED).unwrap();
    serde_json::to_value(ComparePage::from(view)).unwrap()
}

/// A comparison asked: the dimension, the project, the values and
/// whether it reads entry spans only.
type Asked = (
    &'static str,
    Option<&'static str>,
    &'static [&'static str],
    bool,
);

#[tokio::test]
async fn each_comparison_is_what_compare_view_builds_with_its_distribution() {
    let (s, data, h, cookie) = seeded("ui-compare");
    let asks: [Asked; 6] = [
        ("release", Some("api"), &["2.0", "1.0"], true),
        ("release", Some("api"), &[], true),
        ("environment", Some("api"), &["production", "staging"], true),
        ("project", None, &["web", "api"], true),
        ("service", Some("api"), &["api", "worker"], true),
        ("service", Some("api"), &["api", "inner"], false),
    ];
    for (dimension, project, values, segment) in asks {
        let mut pairs = vec![("dimension", dimension)];
        pairs.extend(project.map(|p| ("project", p)));
        pairs.extend(values.iter().map(|v| ("value", *v)));
        if !segment {
            pairs.push(("segment", "false"));
        }
        let r = s
            .get(&uri("/ui/api/compare", h, &pairs), &[("cookie", &cookie)])
            .await;
        assert_eq!(r.status, 200, "{dimension} {values:?}: {}", r.body);
        let ask = (dimension, project, values);
        assert_eq!(
            r.body,
            built(&data, h, ask, segment),
            "{dimension} {values:?}"
        );
        let got: Vec<&Value> = r.body["cohorts"].as_array().unwrap().iter().collect();
        let named: Vec<&str> = got.iter().map(|c| c["value"].as_str().unwrap()).collect();
        // A release comparison without values picks the two newest.
        let picked: &[&str] = if values.is_empty() {
            &["2.0", "1.0"]
        } else {
            values
        };
        assert_eq!(named, picked);
        assert!(r.body["edges_ms"].is_array(), "{dimension}: {}", r.body);
        assert!(got.iter().all(|c| c["bins"].is_array()), "{}", r.body);
    }
}

#[tokio::test]
async fn the_spans_counted_follow_segment() {
    let (s, _data, h, cookie) = seeded("ui-compare-segment");
    let count = |b: &Value, i: usize| b["cohorts"][i]["spans"]["count"].clone();
    let pairs = [
        ("dimension", "service"),
        ("project", "api"),
        ("value", "api"),
        ("value", "inner"),
    ];
    let r = s
        .get(&uri("/ui/api/compare", h, &pairs), &[("cookie", &cookie)])
        .await;
    assert_eq!(
        (count(&r.body, 0), count(&r.body, 1)),
        (json!(12), json!(0))
    );
    let all = [pairs.as_slice(), &[("segment", "false")]].concat();
    let r = s
        .get(&uri("/ui/api/compare", h, &all), &[("cookie", &cookie)])
        .await;
    assert_eq!(
        (count(&r.body, 0), count(&r.body, 1)),
        (json!(12), json!(1))
    );
}

#[tokio::test]
async fn a_refusal_of_the_tool_is_a_400_with_its_text() {
    let (s, _data, h, cookie) = seeded("ui-compare-400");
    let (since, until) = window(h);
    let long = time::rfc3339((h - 2_881 * H) * MS_NS);
    let too_long = Window::parse(Some(&long), Some(&until), time::now_ns()).unwrap_err();
    let bad = Dimension::parse("nope").unwrap_err();
    let required = "dimension is required: release, environment, project, service or attributes.<path>, such as attributes.resource.cloud.region";
    let compare = |q: &str| format!("/ui/api/compare?{q}&since={since}&until={until}");
    let cases = [
        (
            compare("dimension=release&project=api&value=2.0"),
            "compare_cohorts takes 2 to 6 values and got 1".to_owned(),
        ),
        (
            compare("dimension=release&project=api&value=2.0&value=2.0"),
            "the value \"2.0\" is given twice".to_owned(),
        ),
        (
            compare("dimension=release&value=2.0&value=1.0"),
            "project is required for the dimension release: give the project's slug, or compare projects with dimension project".to_owned(),
        ),
        (
            compare("dimension=project&project=api&value=api&value=web"),
            "the dimension project takes the projects as values, so leave project out"
                .to_owned(),
        ),
        (compare("dimension=nope&project=api"), bad.clone()),
        (compare("project=api"), required.to_owned()),
        (
            compare("dimension=release&project=web"),
            "web has no release first seen before until, so give values".to_owned(),
        ),
        (
            compare("dimension=service&project=api&value=a&value=b&segment=maybe"),
            "segment is true or false".to_owned(),
        ),
        (
            format!("/ui/api/compare?dimension=release&project=api&since={long}&until={until}"),
            too_long.clone(),
        ),
        (
            compare("dimension=release&project=api&since=1h"),
            "since is given twice".to_owned(),
        ),
        (
            compare("dimension=release&project=api&distribution=true"),
            "this route takes only project, dimension, value, since, until, segment".to_owned(),
        ),
        (
            "/ui/api/compare/values?dimension=project&project=api".to_owned(),
            "the dimension project takes the projects as values, so leave project out"
                .to_owned(),
        ),
        (
            "/ui/api/compare/values?dimension=service".to_owned(),
            "project is required for the dimension service: give the project's slug, or compare projects with dimension project".to_owned(),
        ),
        ("/ui/api/compare/values?dimension=nope&project=api".to_owned(), bad),
        ("/ui/api/compare/values?project=api".to_owned(), required.to_owned()),
        (
            format!("/ui/api/compare/values?dimension=release&project=api&since={long}&until={until}"),
            too_long,
        ),
        (
            "/ui/api/compare/values?dimension=release&project=api&value=1".to_owned(),
            "this route takes only project, dimension, since, until".to_owned(),
        ),
    ];
    for (uri, error) in cases {
        let r = s.get(&uri, &[("cookie", &cookie)]).await;
        assert_eq!(
            (r.status, &r.body),
            (400, &json!({ "error": error })),
            "{uri}"
        );
    }
    assert_eq!(s.reads.searches.available_permits(), 8);
}

#[tokio::test]
async fn an_unknown_project_or_one_being_removed_is_a_404() {
    let (s, _data, h, cookie) = seeded("ui-compare-404");
    let unknown = json!({"error": "unknown project \"nope\""});
    let pairs = |project| [("dimension", "release"), ("project", project)];
    for route in ["/ui/api/compare", "/ui/api/compare/values"] {
        let r = s
            .get(&uri(route, h, &pairs("nope")), &[("cookie", &cookie)])
            .await;
        assert_eq!((r.status, &r.body), (404, &unknown), "{route}");
        let r = s
            .get(&uri(route, h, &pairs("gone")), &[("cookie", &cookie)])
            .await;
        assert_eq!(r.status, 404, "{route}: {}", r.body);
        let error = r.body["error"].as_str().unwrap();
        assert!(
            error.starts_with("project \"gone\" is being removed"),
            "{error}"
        );
    }
    let projects = [
        ("dimension", "project"),
        ("value", "api"),
        ("value", "nope"),
    ];
    let r = s
        .get(
            &uri("/ui/api/compare", h, &projects),
            &[("cookie", &cookie)],
        )
        .await;
    assert_eq!((r.status, &r.body), (404, &unknown));
    assert_eq!(s.reads.searches.available_permits(), 8);
}

#[tokio::test]
async fn without_the_flag_both_routes_are_unknown() {
    let (s, data, h, cookie) = seeded("ui-compare-off");
    let reads = super::super::issues::Reads::new(
        store::open(&data).unwrap(),
        data.clone(),
        s.ingest.clone(),
        s.writer.ui.clone(),
        status_cache(&data),
    );
    let public_url = url::Url::parse("https://davy.example/").unwrap();
    let app = super::super::router(
        Arc::clone(&s.local),
        Arc::new(reads),
        &public_url,
        retention(),
    );
    let off = Ui { app, ..s };
    let pairs = [
        ("dimension", "release"),
        ("project", "api"),
        ("value", "2.0"),
        ("value", "1.0"),
    ];
    for route in ["/ui/api/compare", "/ui/api/compare/values"] {
        let asked = if route.ends_with("values") {
            uri(route, h, &pairs[..2])
        } else {
            uri(route, h, &pairs)
        };
        let r = off.get(&asked, &[("cookie", &cookie)]).await;
        assert_eq!(
            (r.status, &r.body),
            (404, &json!({"error": "no such route"})),
            "{route}"
        );
        let r = off.get(route, &[]).await;
        assert_eq!(r.status, 401, "{route} without a session");
    }
}

#[tokio::test]
async fn a_ninth_read_at_once_waits_a_second() {
    let (s, _data, h, cookie) = seeded("ui-compare-429");
    let pairs = [
        ("dimension", "release"),
        ("project", "api"),
        ("value", "2.0"),
        ("value", "1.0"),
    ];
    let asks = [
        uri("/ui/api/compare", h, &pairs),
        uri("/ui/api/compare/values", h, &pairs[..2]),
    ];
    let eight = Arc::clone(&s.reads.searches)
        .try_acquire_many_owned(8)
        .unwrap();
    for asked in &asks {
        let r = s.get(asked, &[("cookie", &cookie)]).await;
        assert_eq!((r.status, r.header("retry-after")), (429, "1"), "{asked}");
        assert_eq!(r.body, json!({"error": "too many comparisons at once"}));
    }
    drop(eight);
    for asked in &asks {
        let r = s.get(asked, &[("cookie", &cookie)]).await;
        assert_eq!(r.status, 200, "{asked}: {}", r.body);
    }
    assert_eq!(s.reads.searches.available_permits(), 8);
}

#[tokio::test]
async fn the_values_to_pick_per_dimension() {
    let (s, _data, h, cookie) = seeded("ui-compare-values");
    let named = |values: &[&str]| {
        let values: Vec<Value> = values.iter().map(|v| json!({ "value": v })).collect();
        json!({ "values": values })
    };
    let releases = json!({"values": [
        // The first event of `2.0` received.
        {"value": "2.0", "seen": time::rfc3339_ms(h - 2 * H)},
        {"value": "1.0", "seen": time::rfc3339_ms(h - 100 * H)},
    ]});
    let asks = [
        (vec![("dimension", "release"), ("project", "api")], releases),
        (
            vec![("dimension", "environment"), ("project", "api")],
            named(&["production", "staging"]),
        ),
        (
            vec![("dimension", "service"), ("project", "api")],
            named(&["api", "worker"]),
        ),
        (
            vec![("dimension", "service"), ("project", "web")],
            named(&["web"]),
        ),
        (vec![("dimension", "project")], named(&["api", "web"])),
        (
            vec![("dimension", "attributes.http.route"), ("project", "api")],
            named(&[]),
        ),
        (
            vec![("dimension", "release"), ("project", "web")],
            named(&[]),
        ),
    ];
    for (pairs, want) in asks {
        let asked = uri("/ui/api/compare/values", h, &pairs);
        let r = s.get(&asked, &[("cookie", &cookie)]).await;
        assert_eq!((r.status, &r.body), (200, &want), "{asked}");
    }
}

#[tokio::test]
async fn the_values_follow_the_window() {
    let (s, _data, h, cookie) = seeded("ui-compare-values-window");
    let since = time::rfc3339((h - 200 * H) * MS_NS);
    let until = time::rfc3339((h - 10 * H) * MS_NS);
    let ask = |dimension: &str| {
        format!(
            "/ui/api/compare/values?dimension={dimension}&project=api&since={since}&until={until}"
        )
    };
    let values = |b: &Value| -> Vec<String> {
        let all = b["values"].as_array().unwrap();
        all.iter()
            .map(|v| v["value"].as_str().unwrap().to_owned())
            .collect()
    };
    let r = s.get(&ask("environment"), &[("cookie", &cookie)]).await;
    // Issue tags are not windowed, so production, last seen two hours ago
    // on an issue, comes before old, last seen in a session in the window.
    assert_eq!(values(&r.body), ["production", "old"]);
    let r = s.get(&ask("release"), &[("cookie", &cookie)]).await;
    assert_eq!(values(&r.body), ["1.0"]);
    let r = s.get(&ask("service"), &[("cookie", &cookie)]).await;
    assert_eq!(values(&r.body), ["worker"]);
}
