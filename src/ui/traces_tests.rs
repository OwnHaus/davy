//! The contract of the trace page's routes, on the fixture trace of two
//! projects, and that without `--unstable-traces` they are not there.

use super::{NO_HASH_WAIT, Ui, build_on, ui};
use crate::{
    retention::{Days, Defaults},
    time,
    traces::{
        hex,
        view::fixture::{self, CHECKOUT, PLACE, REMOTE, ROOT, SELECT, UNSPANNED},
    },
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

const MS: i64 = 1_000_000;
const HOUR_NS: i64 = 3_600_000 * MS;

/// The server with traces on the fixture whose checkout ends at `end`,
/// and a person's cookie.
fn traced(name: &str, end: i64) -> (Ui, String) {
    traced_with(name, end, |_| {})
}

/// [`traced`], with `more` stored under the data directory first.
fn traced_with(name: &str, end: i64, more: impl FnOnce(&Path)) -> (Ui, String) {
    let data = fixture::data(name, end);
    more(&data);
    let retention = Defaults {
        traces: Some(Days::new(30).unwrap()),
        ..Defaults::default()
    };
    let s = build_on(&data, NO_HASH_WAIT, None, retention);
    let cookie = s.person("ann@example.com", time::now_ms());
    (s, cookie)
}

/// The fixture's root end: an hour back, so the log writer's retention,
/// which runs on the wall clock, keeps the line.
fn end() -> i64 {
    time::now_ns() - HOUR_NS
}

fn uri(trace: [u8; 16], rest: &str) -> String {
    format!("/ui/api/traces/{}{rest}", hex(&trace))
}

/// Each span of a page as (id, depth, start, duration, project, status,
/// segment).
fn rows(body: &Value) -> Vec<Value> {
    let spans = body["spans"].as_array().unwrap();
    let row = |s: &Value| {
        json!([
            s["id"],
            s["depth"],
            s["start_ms"],
            s["duration_ms"],
            s["project"],
            s["status"],
            s["segment"]
        ])
    };
    spans.iter().map(row).collect()
}

#[tokio::test]
async fn the_trace_page_answers_the_tree_its_error_and_its_log() {
    let end = end();
    let (s, cookie) = traced("ui-trace", end);
    let r = s.get(&uri(CHECKOUT, ""), &[("cookie", &cookie)]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let b = &r.body;
    assert_eq!(b["trace_id"], hex(&CHECKOUT));
    assert_eq!(b["start"], time::rfc3339(end - 1_840 * MS));
    assert_eq!(b["total"], 4);
    assert_eq!(
        rows(b),
        [
            json!([hex(&ROOT), 0, 0.0, 1840.0, "api", "error", true]),
            json!([hex(&REMOTE), 1, 110.0, 30.0, "web", "ok", true]),
            json!([hex(&PLACE), 1, 140.0, 1600.0, "api", "ok", null]),
            json!([hex(&SELECT), 2, 190.0, 1500.0, "api", "error", null]),
        ]
    );
    assert_eq!(b["spans"][0]["name"], "POST /checkout");
    assert_eq!(b["spans"][0]["kind"], "server");
    assert_eq!(
        b["spans"][0]["attributes"],
        json!({"http.route": "/checkout"})
    );
    assert_eq!(
        b["spans"][2]["attributes"],
        Value::Null,
        "only segments and failed spans"
    );
    assert_eq!(b["spans"][3]["op"], "db.query");
    let error = &b["errors"][0];
    assert_eq!(
        (
            &error["id"],
            &error["issue"],
            &error["title"],
            &error["span"]
        ),
        (
            &json!(format!("{:032x}", 1)),
            &json!(1),
            &json!("deadlock in SELECT orders"),
            &json!(hex(&SELECT))
        )
    );
    assert_eq!(b["errors"].as_array().unwrap().len(), 1);
    let log = &b["logs"][0];
    assert_eq!(
        (
            &log["message"],
            &log["project"],
            &log["level"],
            &log["span_id"]
        ),
        (
            &json!("lock wait on orders"),
            &json!("api"),
            &json!("warn"),
            &json!(hex(&SELECT))
        )
    );
    assert_eq!(log["timestamp_ns"], (end - 200 * MS).to_string());
    // The logs were read from an hour before the first span to an hour
    // after the last, and the page links the log search over that range.
    assert_eq!(b["logs_from"], (end - 1_840 * MS - HOUR_NS).to_string());
    assert_eq!(b["logs_to"], (end + HOUR_NS).to_string());
    for whole in ["truncated", "logs_cut", "unscanned_to"] {
        assert_eq!(b[whole], Value::Null, "{whole}");
    }
    assert_eq!(b["left_out"], 0);
    // With the time as a hint the same trace comes back.
    let at = time::rfc3339(end);
    let hinted = s
        .get(&uri(CHECKOUT, &format!("?at={at}")), &[("cookie", &cookie)])
        .await;
    assert_eq!((hinted.status, &hinted.body["total"]), (200, &json!(4)));
}

#[tokio::test]
async fn a_trace_of_one_project_and_one_found_nowhere() {
    let end = end();
    let (s, cookie) = traced("ui-trace-project", end);
    let r = s
        .get(&uri(CHECKOUT, "?project=web"), &[("cookie", &cookie)])
        .await;
    assert_eq!((r.status, &r.body["total"]), (200, &json!(1)));
    assert_eq!(
        r.body["spans"][0]["project"],
        Value::Null,
        "one project names none"
    );
    let r = s.get(&uri([0x77; 16], ""), &[("cookie", &cookie)]).await;
    assert_eq!(r.status, 200);
    let b = &r.body;
    assert_eq!(
        (&b["total"], &b["spans"], &b["start"]),
        (&json!(0), &json!([]), &Value::Null)
    );
    assert_eq!((&b["logs_from"], &b["errors"]), (&Value::Null, &json!([])));
}

#[tokio::test]
async fn a_trace_past_500_spans_names_its_total_and_the_slowest_of_the_rest() {
    let end = end();
    let (s, cookie) = traced("ui-trace-wide", end);
    let wide = [0x6d; 16];
    // Span i lasts i ms and ends at `end`: the longer, the earlier it
    // started, so the 500 that started first are the 500 longest.
    let lone = fixture::spans(end).remove(4);
    let spans = (1..=505_u64).map(|i| crate::traces::Span {
        trace_id: wide,
        span_id: i.to_be_bytes(),
        duration: i * 1_000_000,
        ..lone.clone()
    });
    fixture::write(s.reads.data(), spans.collect());
    let r = s.get(&uri(wide, ""), &[("cookie", &cookie)]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        (&r.body["total"], r.body["spans"].as_array().unwrap().len()),
        (&json!(505), 500)
    );
    assert_eq!(r.body["spans"][0]["id"], hex(&505_u64.to_be_bytes()));
    let t = &r.body["truncated"];
    let slowest: Vec<_> = t["slowest"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["duration_ms"])
        .collect();
    assert_eq!(t["spans"], 505);
    assert_eq!(
        slowest,
        [5.0, 4.0, 3.0, 2.0, 1.0]
            .map(|d| json!(d))
            .iter()
            .collect::<Vec<_>>()
    );
    assert_eq!(t["slowest"][0]["attributes"], Value::Null);
    // A span past the 500 is named but cannot be opened.
    let past = s
        .get(
            &uri(wide, &format!("/spans/{}", hex(&5_u64.to_be_bytes()))),
            &[("cookie", &cookie)],
        )
        .await;
    assert_eq!(past.status, 404);
    assert_eq!(
        past.body["error"],
        format!(
            "no span 0000000000000005 among the 500 spans of trace {} answered with attributes: a span past them is named in truncated.slowest without its attributes",
            hex(&wide)
        )
    );
}

#[tokio::test]
async fn a_trace_without_spans_reads_its_logs_around_its_error() {
    let end = end();
    let (s, cookie) = traced_with("ui-trace-unspanned", end, |data| {
        fixture::unspanned(data, end);
    });
    let r = s.get(&uri(UNSPANNED, ""), &[("cookie", &cookie)]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let b = &r.body;
    assert_eq!((&b["total"], &b["spans"]), (&json!(0), &json!([])));
    assert_eq!(b["errors"][0]["title"], "payment refused");
    assert_eq!(b["logs"][0]["message"], "card declined");
    // An hour either side of the error event, which has whole seconds.
    let event = end / 1_000_000_000 * 1_000_000_000;
    assert_eq!(
        (&b["logs_from"], &b["logs_to"]),
        (
            &json!((event - HOUR_NS).to_string()),
            &json!((event + HOUR_NS).to_string())
        )
    );
}

#[tokio::test]
async fn an_error_whose_span_id_is_no_span_id_names_no_span() {
    let end = end();
    let (s, cookie) = traced_with("ui-trace-odd-span", end, |data| {
        fixture::event(data, end, 2, &json!(7));
    });
    let r = s.get(&uri(CHECKOUT, ""), &[("cookie", &cookie)]).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let odd: Vec<&Value> = r.body["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["id"] == format!("{:032x}", 2))
        .collect();
    assert_eq!(odd.len(), 1);
    assert_eq!(odd[0]["title"], "odd span id two");
    assert!(
        !odd[0].as_object().unwrap().contains_key("span"),
        "{}",
        odd[0]
    );
}

#[tokio::test]
async fn a_ninth_trace_read_at_once_waits() {
    let (s, cookie) = traced("ui-trace-busy", end());
    let busy = Arc::clone(&s.reads.searches)
        .try_acquire_many_owned(8)
        .unwrap();
    for rest in ["", &format!("/spans/{}", hex(&ROOT))] {
        let r = s.get(&uri(CHECKOUT, rest), &[("cookie", &cookie)]).await;
        assert_eq!(
            (r.status, r.header("retry-after"), &r.body),
            (429, "1", &json!({"error": "too many trace reads at once"})),
            "{rest}"
        );
    }
    drop(busy);
    let r = s.get(&uri(CHECKOUT, ""), &[("cookie", &cookie)]).await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn a_project_being_removed_is_refused_and_its_spans_left_out() {
    let (s, cookie) = traced("ui-trace-removed", end());
    fixture::remove(s.reads.data(), 2, "web");
    let r = s
        .get(&uri(CHECKOUT, "?project=web"), &[("cookie", &cookie)])
        .await;
    assert_eq!(r.status, 404);
    let error = r.body["error"].as_str().unwrap();
    assert!(
        error.starts_with("project \"web\" is being removed: "),
        "{error}"
    );
    let r = s.get(&uri(CHECKOUT, ""), &[("cookie", &cookie)]).await;
    assert_eq!((r.status, &r.body["total"]), (200, &json!(3)));
    let span = s
        .get(
            &uri(CHECKOUT, &format!("/spans/{}", hex(&REMOTE))),
            &[("cookie", &cookie)],
        )
        .await;
    assert_eq!(span.status, 404);
}

#[tokio::test]
async fn a_span_answers_every_attribute() {
    let end = end();
    let (s, cookie) = traced("ui-span", end);
    let r = s
        .get(
            &uri(CHECKOUT, &format!("/spans/{}", hex(&SELECT))),
            &[("cookie", &cookie)],
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let span = &r.body["span"];
    assert_eq!(r.body["trace_id"], hex(&CHECKOUT));
    assert_eq!(
        (
            &span["name"],
            &span["project"],
            &span["kind"],
            &span["status"]
        ),
        (
            &json!("SELECT orders"),
            &json!("api"),
            &json!("client"),
            &json!("error")
        )
    );
    assert_eq!(span["end"], time::rfc3339(end - 150 * MS));
    assert_eq!(
        span["attributes"],
        json!({"db.statement": "SELECT * FROM orders"})
    );
    assert_eq!(
        r.body.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["span", "trace_id"]
    );
}

#[tokio::test]
async fn wrong_ids_hints_and_projects_are_refused() {
    let (s, cookie) = traced("ui-trace-refused", end());
    let c = [("cookie", cookie.as_str())];
    let gone = format!("/spans/{}", "00000000000000ff");
    let cases = [
        (
            "/ui/api/traces/nope".to_owned(),
            400,
            "a trace id is 32 hex digits, not all zeros, not \"nope\"",
        ),
        (
            uri(CHECKOUT, "/spans/xyz"),
            400,
            "a span id is 16 hex digits, not all zeros, not \"xyz\"",
        ),
        (
            uri(CHECKOUT, "?at=soon"),
            400,
            "at is a time near the trace: ",
        ),
        (
            uri(CHECKOUT, "?q=1"),
            400,
            "this route takes only at, project",
        ),
        (
            uri(CHECKOUT, "?project=nope"),
            404,
            "unknown project \"nope\"",
        ),
        (
            uri(CHECKOUT, &gone),
            404,
            "no span 00000000000000ff among the 4 spans of trace ",
        ),
    ];
    for (uri, status, words) in cases {
        let r = s.get(&uri, &c).await;
        let error = r.body["error"].as_str().unwrap_or_default();
        assert_eq!(r.status, status, "{uri}: {error}");
        assert!(error.starts_with(words), "{uri}: {error}");
    }
    for uri in [
        uri(CHECKOUT, ""),
        uri(CHECKOUT, &format!("/spans/{}", hex(&ROOT))),
    ] {
        let r = s.get(&uri, &[]).await;
        assert_eq!(
            (r.status, &r.body),
            (401, &json!({"error": "log in first"})),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn me_says_traces_only_with_the_flag() {
    let (s, cookie) = traced("ui-trace-me", end());
    let r = s.get("/ui/api/me", &[("cookie", &cookie)]).await;
    assert_eq!(r.body, json!({"email": "ann@example.com", "traces": true}));
}

#[tokio::test]
async fn without_the_flag_the_routes_are_not_there() {
    let s = ui();
    let cookie = s.person("ann@example.com", time::now_ms());
    let c = [("cookie", cookie.as_str())];
    let r = s.get("/ui/api/me", &c).await;
    assert_eq!(
        r.body,
        json!({"email": "ann@example.com"}),
        "as 0.5.2 answers"
    );
    for uri in [
        uri(CHECKOUT, ""),
        uri(CHECKOUT, &format!("/spans/{}", hex(&ROOT))),
    ] {
        let r = s.get(&uri, &c).await;
        assert_eq!(
            (r.status, &r.body),
            (404, &json!({"error": "no such route"})),
            "{uri}"
        );
    }
}
