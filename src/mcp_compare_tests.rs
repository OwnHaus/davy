//! `compare_cohorts` on `/mcp`, against a real store writer: its answer
//! field by field, its refusals, that it is absent without
//! `--unstable-compare`, that a read token calls it without a ledger row,
//! and the marker test on what it never shows.

use super::super::access::tests::{ADMIN, Server, server, server_with};
use super::SCHEMA_NOTE;
use crate::{
    access::Level,
    event::{ErrorEvent, Timestamp},
    store, time,
    traces::{AttrValue, SAMPLE_RATE, Span, SpanKind, SpanSource, SpanStatus, view::fixture},
};
use rusqlite::params;
use serde_json::{Value, json};

const H: Timestamp = 3_600_000;
const MS_NS: i64 = 1_000_000;
const CRASHED: i64 = 2 | 4;

/// Values the answer never holds unless a call names them as a cohort.
const MARKERS: [&str; 8] = [
    "MARK-tag-1",
    "MARK-extra-2",
    "MARK-user-3",
    "MARK-env-4",
    "MARK-release-5",
    "MARK-service-6",
    "MARK-attr-7",
    "MARK-name-8",
];

/// The start of the current hour, unix milliseconds: the fixtures are
/// laid out back from it, as the tool reads the retention from now.
fn hour() -> Timestamp {
    let now = time::now_ms();
    now - now.rem_euclid(H)
}

/// The 48 hours before [`hour`], RFC 3339.
fn window(h: Timestamp) -> (String, String) {
    (
        time::rfc3339((h - 48 * H) * MS_NS),
        time::rfc3339(h * MS_NS),
    )
}

/// Error event `n` of project `api`.
fn event(c: &rusqlite::Connection, n: u32, at: Timestamp, mut raw: Value) {
    raw["event_id"] = json!(format!("{n:032x}"));
    let e = ErrorEvent {
        timestamp: at,
        received_at: at,
        ..ErrorEvent::parse(raw).unwrap()
    };
    store::insert(c, 1, &e).unwrap();
}

/// Span `n` of `api`, of `release` and `service`, `ms` long, ending at
/// `end` (unix ms) plus `n` ms, with `attributes` besides its release.
fn span(
    n: u32,
    end: Timestamp,
    (release, service): (&str, &str),
    attributes: &[(&str, &str)],
) -> Span {
    let id = n.to_le_bytes();
    let mut trace_id = [0; 16];
    trace_id[..4].copy_from_slice(&id);
    let mut span_id = [1; 8];
    span_id[..4].copy_from_slice(&id);
    let mut attrs = vec![
        ("sentry.release".into(), AttrValue::Str(release.into())),
        (SAMPLE_RATE.into(), AttrValue::Float(1.0)),
    ];
    attrs.extend(
        attributes
            .iter()
            .map(|(k, v)| ((*k).into(), AttrValue::Str((*v).into()))),
    );
    Span {
        project_id: 1,
        trace_id,
        span_id,
        parent_span_id: None,
        end: (end + i64::from(n)) * MS_NS,
        duration: 10 * 1_000_000,
        name: if n == 1 { "MARK-name-8" } else { "GET /" }.into(),
        op: None,
        service: Some(service.into()),
        kind: SpanKind::Server,
        status: if n.is_multiple_of(5) {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        segment: true,
        source: SpanSource::SpanV2,
        attributes: attrs,
        resource: None,
    }
}

/// Project `api` of `s`: errors, sessions and users of `2.0` and `1.0`
/// and their spans, an event of `2.0` whose tags, extra, user and
/// environment are markers, an event of release `MARK-release-5`, and a
/// span whose service, name and attribute are markers.
fn seed(s: &Server, h: Timestamp) {
    let c = store::open(&s.data).unwrap();
    let boom = json!({"message": "boom", "level": "error", "release": "2.0",
                      "environment": "production"});
    event(&c, 1, h - 2 * H, boom);
    let marked = json!({"message": "boom", "level": "error", "release": "2.0",
                        "environment": "MARK-env-4", "tags": {"k": "MARK-tag-1"},
                        "extra": {"k": "MARK-extra-2"}, "user": {"id": "MARK-user-3"}});
    event(&c, 2, h - 3 * H, marked);
    let crash = json!({"message": "crash", "level": "fatal", "release": "1.0",
                       "environment": "production"});
    event(&c, 3, h - 30 * H, crash);
    let other = json!({"message": "other", "level": "error", "release": "MARK-release-5",
                       "environment": "production"});
    event(&c, 4, h - 40 * H, other);
    c.execute(
        "INSERT INTO release_sessions VALUES (1, ?1, '2.0', 'production', 6, 3, 1, 0)",
        params![h - 2 * H],
    )
    .unwrap();
    let day = (h - 2 * H).div_euclid(24 * H) * 24 * H;
    for (user, flags) in [(1, 0), (2, CRASHED)] {
        c.execute(
            "INSERT INTO release_users VALUES (?1, 1, '2.0', 'production', ?2, ?3)",
            params![day, user, flags],
        )
        .unwrap();
    }
    let mut spans: Vec<Span> = (1..=25)
        .map(|n| span(n, h - 2 * H, ("2.0", "api"), &[]))
        .collect();
    spans.extend((26..=28).map(|n| span(n, h - 30 * H, ("1.0", "api"), &[])));
    let marked = [("http.url", "MARK-attr-7")];
    spans.push(span(29, h - 3 * H, ("2.0", "MARK-service-6"), &marked));
    fixture::write(&s.data, spans);
}

/// The answer of `compare_cohorts` to `args` over the window of `h`,
/// which must succeed.
async fn compare(s: &Server, token: &str, h: Timestamp, mut args: Value) -> Value {
    let (since, until) = window(h);
    args["since"] = json!(since);
    args["until"] = json!(until);
    let (text, error) = s.call(token, "compare_cohorts", args).await;
    assert!(!error, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn ledger_rows(s: &Server) -> i64 {
    let c = store::open(&s.data).unwrap();
    c.query_row("SELECT count(*) FROM ledger", [], |r| r.get(0))
        .unwrap()
}

#[tokio::test]
async fn a_read_token_compares_releases_and_leaves_no_ledger_row() {
    let s = server(Some(ADMIN));
    let read = s.token("reader", Level::Read, false);
    let h = hour();
    seed(&s, h);
    let before = ledger_rows(&s);
    let args = json!({"dimension": "release", "project": "api", "values": ["2.0", "1.0"]});
    let v = compare(&s, &read, h, args).await;
    assert_eq!(ledger_rows(&s), before);
    let (since, until) = window(h);
    assert_eq!(
        (
            &v["dimension"],
            &v["project"],
            &v["since"],
            &v["until"],
            &v["hours"]
        ),
        (
            &json!("release"),
            &json!("api"),
            &json!(since),
            &json!(until),
            &json!(48)
        )
    );
    assert_eq!(
        (&v["users_days"]["from"], &v["users_days"]["to"]),
        (
            &json!(time::day_of((h - 48 * H) * MS_NS).to_string()),
            &json!(time::day_of(h * MS_NS - 1).to_string())
        )
    );
    let new = &v["cohorts"][0];
    assert_eq!(new["value"], "2.0");
    assert_eq!(
        (
            &new["errors"]["events"],
            &new["errors"]["errors"],
            &new["errors"]["issues"]
        ),
        (&json!(2), &json!(2), &json!(1))
    );
    assert_eq!(new["errors"]["top_issues"][0]["title"], "boom");
    assert_eq!(new["errors"]["top_issues"][0]["only_here"], true);
    assert_eq!(
        new["sessions"],
        json!({"started": 6, "errored": 3, "crashed": 1, "abnormal": 0,
               "crash_free": 83.33, "errored_share": 50.0})
    );
    assert_eq!(
        new["users"],
        json!({"users": 2, "errored_users": 1, "crashed_users": 1, "crash_free_users": 50.0})
    );
    assert_eq!(
        (&new["spans"]["count"], &new["spans"]["errors"]),
        (&json!(26), &json!(5))
    );
    assert!(new["spans"]["p95_ms"].is_number() && new["spans"]["p99_ms"].is_null());
    assert!(new["seen"]["from"].is_string() && new["bins"].is_null());
    let old = &v["cohorts"][1];
    assert_eq!(
        (&old["value"], &old["errors"]["events"]),
        (&json!("1.0"), &json!(1))
    );
    assert_eq!(old["sessions"]["started"], 0);
    assert!(old["users"].is_null(), "1.0 has no user");
    assert_eq!(old["spans"]["count"], 3);
    assert!(v["edges_ms"].is_null() && v["from"].is_null() && v["unscanned_to"].is_null());
    assert_eq!(
        v["notes"][0],
        "Percentiles are within 1% and counts are of the spans stored, never scaled."
    );
}

#[tokio::test]
async fn a_service_reads_spans_only_and_distribution_adds_the_bins() {
    let s = server(Some(ADMIN));
    let h = hour();
    seed(&s, h);
    let args = json!({"dimension": "service", "project": "api", "values": ["api", "web"],
                      "distribution": true, "segment": false});
    let v = compare(&s, ADMIN, h, args).await;
    assert!(v["users_days"].is_null());
    for c in v["cohorts"].as_array().unwrap() {
        for block in ["seen", "errors", "sessions", "users"] {
            assert!(c[block].is_null(), "{block} of {c}");
        }
    }
    assert_eq!(v["cohorts"][0]["spans"]["count"], 28);
    let edges = v["edges_ms"].as_array().unwrap().len();
    assert_eq!(v["cohorts"][0]["bins"].as_array().unwrap().len() + 1, edges);
    assert_eq!(
        v["notes"].as_array().unwrap().last().unwrap(),
        "nothing in any source matched \"web\": a value matches byte for byte, case included, and release_health and span_stats list the values to compare."
    );
}

#[tokio::test]
async fn values_left_out_compare_the_two_newest_releases() {
    let s = server(Some(ADMIN));
    let h = hour();
    seed(&s, h);
    let v = compare(
        &s,
        ADMIN,
        h,
        json!({"dimension": "release", "project": "api"}),
    )
    .await;
    assert_eq!(
        (&v["cohorts"][0]["value"], &v["cohorts"][1]["value"]),
        (&json!("2.0"), &json!("1.0"))
    );
    assert_eq!(
        v["notes"][0],
        "values were left out, so the two newest releases of api first seen before until in errors or sessions are compared: \"2.0\" and \"1.0\""
    );
}

#[tokio::test]
async fn since_and_until_left_out_compare_the_7_days_up_to_now() {
    let s = server(Some(ADMIN));
    let h = hour();
    seed(&s, h);
    let args = json!({"dimension": "release", "project": "api", "values": ["2.0", "1.0"]});
    let (text, error) = s.call(ADMIN, "compare_cohorts", args).await;
    assert!(!error, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    // 168 hours, or 169 when now is inside an hour, raised to its end.
    let hours = v["hours"].as_u64().unwrap();
    assert!((168..=169).contains(&hours), "{v}");
    let at = |key: &str| time::instant(v[key].as_str().unwrap(), 0).unwrap() / MS_NS;
    let (since, until) = (at("since"), at("until"));
    assert_eq!(until - since, i64::try_from(hours).unwrap() * H);
    assert!(until >= h && since <= h - 7 * 24 * H + H, "{v}");
    let counted: Vec<&Value> = v["cohorts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["errors"]["events"])
        .collect();
    assert_eq!(counted, [&json!(2), &json!(1)]);
}

#[tokio::test]
async fn each_refusal_says_what_is_wrong() {
    let s = server(Some(ADMIN));
    let pair = json!(["2.0", "1.0"]);
    let seven = json!(["1", "2", "3", "4", "5", "6", "7"]);
    let cases = [
        (
            json!({"dimension": "release", "project": "api", "values": pair,
                "since": "2025-01-01T00:00:00Z", "until": "2025-04-01T01:30:00Z"}),
            "the window is 2162 hours, and a comparison covers at most 2161: 90 days and the hour they start in",
        ),
        (
            json!({"dimension": "release", "project": "api", "values": ["1.0"]}),
            "compare_cohorts takes 2 to 6 values and got 1",
        ),
        (
            json!({"dimension": "release", "project": "api", "values": seven}),
            "compare_cohorts takes 2 to 6 values and got 7",
        ),
        (
            json!({"dimension": "release", "project": "api", "values": ["1.0", "1.0"]}),
            "the value \"1.0\" is given twice",
        ),
        (
            json!({"dimension": "release", "values": pair}),
            "project is required for the dimension release: give the project's slug, or compare projects with dimension project",
        ),
        (
            json!({"dimension": "project", "project": "api", "values": ["api", "web"]}),
            "the dimension project takes the projects as values, so leave project out",
        ),
        (
            json!({"dimension": "service", "project": "api"}),
            "compare_cohorts takes 2 to 6 values for the dimension service: only release may leave them out, and release_health and span_stats list the values to compare",
        ),
        (
            json!({"dimension": "release", "project": "nope", "values": pair}),
            "unknown project \"nope\"",
        ),
        (
            json!({"dimension": "project", "values": ["api", "nope"]}),
            "unknown project \"nope\"",
        ),
        (
            json!({"dimension": "release", "project": "api"}),
            "api has no release first seen before until, so give values",
        ),
    ];
    for (args, expected) in cases {
        let (text, error) = s.call(ADMIN, "compare_cohorts", args.clone()).await;
        assert_eq!((text.as_str(), error), (expected, true), "{args}");
    }
    let args = json!({"dimension": "release", "project": "api", "values": pair,
                      "since": "2h", "until": "3h"});
    let (text, error) = s.call(ADMIN, "compare_cohorts", args).await;
    assert!(error && text.contains(" is before since "), "{text}");
    let args = json!({"dimension": "region", "project": "api", "values": pair});
    let (text, error) = s.call(ADMIN, "compare_cohorts", args).await;
    assert!(error && text.contains("region"), "{text}");
    let c = store::open(&s.data).unwrap();
    let boom = json!({"message": "boom", "level": "error", "release": "2.0"});
    event(&c, 1, hour() - 2 * H, boom);
    let args = json!({"dimension": "release", "project": "api"});
    let (text, error) = s.call(ADMIN, "compare_cohorts", args).await;
    assert_eq!(
        (text.as_str(), error),
        (
            "api has one release first seen before until, \"2.0\", so give values to compare it with",
            true
        )
    );
    fixture::remove(&s.data, 1, "api");
    let args = json!({"dimension": "release", "project": "api", "values": pair});
    let (text, error) = s.call(ADMIN, "compare_cohorts", args).await;
    assert!(
        error && text.starts_with("project \"api\" is being removed: "),
        "{text}"
    );
}

#[tokio::test]
async fn without_the_flag_the_tool_is_absent_and_schema_says_nothing_of_it() {
    let s = server_with(Some(ADMIN), false);
    assert!(!s.tools(ADMIN).await.contains(&"compare_cohorts".to_owned()));
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "compare_cohorts",
                                 "arguments": {"dimension": "release", "project": "api"}}});
    let (status, body) = s.post(Some(ADMIN), call).await;
    assert_eq!(status, 200);
    assert_eq!(body["error"]["message"], "tool not found");
    let (schema, error) = s.call(ADMIN, "schema", json!({})).await;
    assert!(!error && !schema.contains("compare_cohorts"), "{schema}");
    assert!(schema.contains("event_hourly"));
    let on = server(Some(ADMIN));
    assert!(
        on.tools(ADMIN)
            .await
            .contains(&"compare_cohorts".to_owned())
    );
    let (schema, _) = on.call(ADMIN, "schema", json!({})).await;
    assert!(schema.contains(SCHEMA_NOTE.trim()), "{schema}");
}

#[tokio::test]
async fn no_payload_user_or_value_not_asked_for_shows_in_any_answer() {
    let s = server(Some(ADMIN));
    let h = hour();
    seed(&s, h);
    let calls = [
        json!({"dimension": "release", "project": "api", "values": ["2.0", "1.0"],
               "distribution": true}),
        json!({"dimension": "release", "project": "api"}),
        json!({"dimension": "environment", "project": "api", "values": ["production", "staging"]}),
        json!({"dimension": "project", "values": ["api", "api2"]}),
        json!({"dimension": "service", "project": "api", "values": ["api", "web"],
               "segment": false}),
        json!({"dimension": "attributes.http.url", "project": "api", "values": ["a", "b"]}),
    ];
    let c = store::open(&s.data).unwrap();
    store::create_project(&c, "api2").unwrap();
    for args in calls {
        let answer = compare(&s, ADMIN, h, args.clone()).await.to_string();
        for marker in MARKERS {
            assert!(!answer.contains(marker), "{marker} in {answer} of {args}");
        }
    }
    // Named as cohorts, the values show as the cohorts' values only.
    let asked = [
        ("release", "MARK-release-5", "errors"),
        ("environment", "MARK-env-4", "errors"),
        ("service", "MARK-service-6", "spans"),
        ("attributes.http.url", "MARK-attr-7", "spans"),
    ];
    for (dimension, value, block) in asked {
        let args = json!({"dimension": dimension, "project": "api", "values": [value, "2.0"]});
        let v = compare(&s, ADMIN, h, args).await;
        assert_eq!(v["cohorts"][0]["value"], value);
        let counted = &v["cohorts"][0][block];
        assert!(
            counted["events"] == 1 || counted["count"] == 1,
            "{dimension}: {v}"
        );
        let answer = v.to_string();
        assert_eq!(answer.matches(value).count(), 1, "{answer}");
        for marker in MARKERS.iter().filter(|m| **m != value) {
            assert!(!answer.contains(marker), "{marker} in {answer}");
        }
    }
}

/// `davy compare --json` with `args`, over the data of `s`.
fn cli_json(s: &Server, args: &[&str]) -> String {
    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        compare: crate::compare::cli::Args,
    }
    let data = s.data.to_str().unwrap();
    let fixed = ["davy", "--unstable-compare", "--json", "--data", data];
    let cli = <Cli as clap::Parser>::try_parse_from(fixed.iter().chain(args)).unwrap();
    let hour = std::time::Duration::from_secs(3_600);
    let budget = crate::compare::view::Budget {
        sqlite: hour,
        spans: hour,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    crate::compare::cli::show(&mut out, &mut err, &cli.compare, time::now_ns(), budget).unwrap();
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    String::from_utf8(out).unwrap()
}

#[tokio::test]
async fn davy_compare_json_prints_the_answer_byte_for_byte() {
    let s = server(Some(ADMIN));
    let h = hour();
    seed(&s, h);
    let (since, until) = window(h);
    let window = ["--since", &since, "--until", &until];
    let calls: [(Value, &[&str]); 3] = [
        (
            json!({"dimension": "release", "project": "api", "distribution": true}),
            &["release", "--project", "api", "--distribution"],
        ),
        (
            json!({"dimension": "service", "project": "api",
                   "values": ["api", "MARK-service-6"], "segment": false}),
            &[
                "service",
                "api",
                "MARK-service-6",
                "--project",
                "api",
                "--all-spans",
            ],
        ),
        (
            json!({"dimension": "release", "project": "api", "values": ["2.0", "9.9"]}),
            &["release", "2.0", "9.9", "--project", "api"],
        ),
    ];
    for (mut args, flags) in calls {
        args["since"] = json!(since);
        args["until"] = json!(until);
        let (text, error) = s.call(ADMIN, "compare_cohorts", args).await;
        assert!(!error, "{text}");
        let printed = cli_json(&s, &[flags, &window[..]].concat());
        assert_eq!(printed, format!("{text}\n"));
    }
}
