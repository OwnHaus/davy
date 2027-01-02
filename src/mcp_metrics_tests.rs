//! `metric_names` and `metric_stats` on `/mcp`: hidden without
//! `--unstable-metrics`, reached with a `read` token, every wrong argument
//! refused in Davy's words, and at most two reads of a token at once.

use super::super::Tools;
use super::super::access::tests::{ADMIN, Server, server, server_taking};
use super::*;
use crate::{
    access::Level,
    metrics::{
        Kind,
        read::MINUTE,
        stats::fixture::{NOW, counter, done, key, minute, segment},
        writer,
    },
    retention::Defaults,
    text, usage,
};
use serde_json::json;
use tokio::sync::Semaphore;

/// `req` of project `api` by route `/a`, 4 ten minutes before the
/// tests' noon.
fn sent(s: &Server) {
    let mut seg = segment(&writer::dir(&s.data), NOW, 1);
    let req = key("req", Kind::Counter, "1", &[("route", "/a")]);
    minute(&mut seg, &req, NOW - 10 * MINUTE, &counter(4.0));
    done(seg);
}

fn names_args(v: Value) -> MetricNames {
    serde_json::from_value(v).unwrap()
}

fn stats_args(v: Value) -> MetricStats {
    serde_json::from_value(v).unwrap()
}

/// Tools over `s` with the read slots `reads`, or none.
fn tools(s: &Server, reads: Option<Arc<Reads>>) -> Tools {
    Tools {
        public_url: url::Url::parse("https://davy.example/").unwrap(),
        data: Arc::from(s.data.as_path()),
        writes: s.writer.sender.clone(),
        retention: Defaults::default(),
        usage: usage::Shared::default(),
        tool_router: Tools::metric_router(),
        status: s.status.clone(),
        rule_tests: Arc::new(Semaphore::new(2)),
        metrics: reads,
    }
}

#[tokio::test]
async fn without_the_flag_no_metric_tool_is_listed_called_or_described() {
    let s = server(Some(ADMIN));
    let reader = s.token("reader", Level::Read, false);
    let listed = s.tools(&reader).await;
    assert!(
        !listed.iter().any(|t| t.starts_with("metric_")),
        "{listed:?}"
    );
    for tool in ["metric_names", "metric_stats"] {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": tool, "arguments": {"project": "api"}}});
        let (_, body) = s.post(Some(ADMIN), call).await;
        assert!(body["result"].is_null(), "{body}");
        assert!(body["error"]["message"].is_string(), "{body}");
    }
    let (schema, _) = s.call(&reader, "schema", json!({})).await;
    assert!(!schema.contains("metric_names"), "{schema}");
    let (_, _, page) = s.get("/llms.txt").await;
    assert!(!page.contains("metric_"), "{page}");
    let s = tools(&s, None);
    assert_eq!(
        s.names_for(None, names_args(json!({"project": "api"})))
            .await,
        Err("this server does not take metrics".to_owned())
    );
}

#[tokio::test]
async fn a_read_token_lists_and_calls_both_and_the_answer_is_the_views() {
    let s = server_taking(Some(ADMIN), true);
    sent(&s);
    let reader = s.token("reader", Level::Read, false);
    let listed = s.tools(&reader).await;
    assert!(listed.contains(&"metric_names".to_owned()), "{listed:?}");
    assert!(listed.contains(&"metric_stats".to_owned()), "{listed:?}");
    let (schema, _) = s.call(&reader, "schema", json!({})).await;
    assert!(schema.contains("Call metric_names first"), "{schema}");
    let (_, _, page) = s.get("/llms.txt").await;
    assert!(
        page.contains("metric_names") && page.contains("metric_stats"),
        "{page}"
    );

    let (names, error) = s
        .call(&reader, "metric_names", json!({"project": "api"}))
        .await;
    assert!(!error, "{names}");
    let call = NamesCall {
        project: "api".into(),
        ..NamesCall::default()
    };
    let read = view::names(&s.data, &call, view::now_ns(), &view::budget()).unwrap();
    assert_eq!(names, text::json(&read, false).unwrap());
    let names: Value = serde_json::from_str(&names).unwrap();
    assert_eq!(names["metrics"][0]["name"], "req");

    let args =
        json!({"project": "api", "name": "req", "agg": "sum", "since": "1h", "step": "none"});
    let (stats, error) = s.call(&reader, "metric_stats", args).await;
    assert!(!error, "{stats}");
    let stats: Value = serde_json::from_str(&stats).unwrap();
    assert_eq!(stats["groups"][0]["total"], 4.0);
    assert_eq!(stats["note"], view::NOTE);
}

#[tokio::test]
async fn an_unknown_project_is_refused_and_no_other_project_is_read() {
    let s = server_taking(Some(ADMIN), true);
    sent(&s);
    let reader = s.token("reader", Level::Read, false);
    let (said, error) = s
        .call(&reader, "metric_names", json!({"project": "web"}))
        .await;
    assert_eq!((said.as_str(), error), (r#"unknown project "web""#, true));
    let c = crate::store::open(&s.data).unwrap();
    crate::store::create_project(&c, "web").unwrap();
    let (said, error) = s
        .call(&reader, "metric_names", json!({"project": "web"}))
        .await;
    assert!(!error, "{said}");
    let said: Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said["metrics"], json!([]));
}

/// Each wrong `metric_names` argument and what Davy says of it.
const NAMES_WRONG: &[(&str, &str)] = &[
    (
        r#"{"project": "api", "\u202eproject": "x"}"#,
        r#"unknown argument "\u202eproject": the arguments are project, match, name, since and until"#,
    ),
    ("{}", "project is required"),
    (r#"{"project": 1}"#, "project is a number: give text"),
    (
        r#"{"project": "api", "match": ["a"]}"#,
        "match is a list: give text",
    ),
    (
        r#"{"project": "api", "name": {}}"#,
        "name is an object: give text",
    ),
    (
        r#"{"project": "api", "since": true}"#,
        "since is true or false: give text",
    ),
    (
        r#"{"project": "api", "until": 5}"#,
        "until is a number: give text",
    ),
];

/// Each wrong `metric_stats` argument and what Davy says of it.
const STATS_WRONG: &[(&str, &str)] = &[
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "filter": 1}"#,
        r#"unknown argument "filter": the arguments are project, name, agg, kind, unit, where, by, since, until, step and limit"#,
    ),
    (r#"{"project": "api", "agg": "sum"}"#, "name is required"),
    (r#"{"project": "api", "name": "req"}"#, "agg is required"),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "kind": 1}"#,
        "kind is a number: give text",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "unit": []}"#,
        "unit is a list: give text",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "step": 60}"#,
        "step is a number: give text",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "where": ["a"]}"#,
        r#"where is a list: give an object such as {"http.route": "/checkout"}"#,
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "where": {"k\n": {}}}"#,
        r#"a where of "k\n" is an object: give text, a number, true or false, or a list of them"#,
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "where": {"k": [null]}}"#,
        r#"a where of "k" is null: give text, a number, true or false, or a list of them"#,
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "where": {"a":1,"b":1,"c":1,"d":1,"e":1,"f":1,"g":1,"h":1,"i":1,"j":1,"k":1}}"#,
        "a where of 11 keys: at most 10",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "by": 1}"#,
        "by is a number: give a list of keys",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "by": [1]}"#,
        "a by key is a number: give text",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "by": ["a", "b", "c", "d"]}"#,
        "a by of 4 keys: at most 3",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "limit": 1.5}"#,
        "limit is not a whole number: give 1 to 50",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "limit": "5"}"#,
        "limit is text: give 1 to 50",
    ),
    (
        r#"{"project": "api", "name": "req", "agg": "sum", "limit": 51}"#,
        "a limit of 51: from 1 to 50",
    ),
];

#[tokio::test]
async fn each_wrong_argument_is_refused_in_davys_words() {
    let s = server_taking(Some(ADMIN), true);
    let reader = s.token("reader", Level::Read, false);
    let tools = [("metric_names", NAMES_WRONG), ("metric_stats", STATS_WRONG)];
    for (tool, wrong) in tools {
        for (args, says) in wrong {
            let args: Value = serde_json::from_str(args).unwrap();
            let (said, error) = s.call(&reader, tool, args.clone()).await;
            assert!(error, "{tool} {args}: {said}");
            assert_eq!(said, *says, "{tool} {args}");
        }
    }
}

#[tokio::test]
async fn a_where_takes_numbers_and_true_or_false_as_text() {
    let args = json!({"project": "api", "name": "req", "agg": "sum",
                      "where": {"code": [500, 503], "ok": false, "!env": "staging",
                                "d": [500.0, 1e300, -0.0, 0.5, 1.5e-8, -7]}});
    let call = stats_args(args).call().unwrap();
    let mut got: Vec<_> = (call.filters.iter())
        .map(|f| (f.key.as_str(), format!("{:?}", f.cond)))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("code", r#"AnyOf(["500", "503"])"#.to_owned()),
            (
                "d",
                r#"AnyOf(["500", "1e300", "0", "0.5", "1.5e-8", "-7"])"#.to_owned()
            ),
            ("env", r#"NoneOf(["staging"])"#.to_owned()),
            ("ok", r#"AnyOf(["false"])"#.to_owned()),
        ]
    );
    let by = stats_args(json!({"project": "api", "name": "req", "agg": "sum", "by": "route"}));
    assert_eq!(by.call().unwrap().by, ["route"]);
}

#[tokio::test]
async fn a_token_runs_at_most_two_reads_at_once_and_gets_them_back() {
    let s = server_taking(Some(ADMIN), true);
    let reads = Arc::new(Reads::default());
    let t = tools(&s, Some(Arc::clone(&reads)));
    let names = || names_args(json!({"project": "api"}));
    let held: Vec<_> = (0..READS).map(|_| reads.take(Some(7)).unwrap()).collect();
    assert!(reads.take(Some(7)).is_none());
    let busy = Err(
        "2 metric reads of this token are running already: try again once one is done".to_owned(),
    );
    assert_eq!(t.names_for(Some(7), names()).await, busy);
    let stats = stats_args(json!({"project": "api", "name": "req", "agg": "sum"}));
    assert_eq!(t.stats_for(Some(7), stats).await, busy);
    assert!(t.names_for(Some(8), names()).await.is_ok(), "another token");
    assert!(t.names_for(None, names()).await.is_ok(), "the admin");
    drop(held);
    assert!(t.names_for(Some(7), names()).await.is_ok());
    let refused = t
        .names_for(Some(7), names_args(json!({"project": "nope"})))
        .await;
    assert_eq!(refused, Err(r#"unknown project "nope""#.to_owned()));
    let wrong = t
        .names_for(Some(7), names_args(json!({"project": 1})))
        .await;
    assert!(wrong.is_err());
    let slot = t.slot(Some(7)).unwrap();
    let crashed = t
        .blocking(move |_| {
            let _slot = slot;
            panic!("a read that panics")
        })
        .await;
    assert!(crashed.unwrap_err().starts_with("tool crashed"));
    let left = reads.0.lock().unwrap();
    assert!(left.is_empty(), "every slot came back: {left:?}");
}

#[tokio::test]
async fn no_call_reads_metrics_without_a_valid_token() {
    let s = server_taking(Some(ADMIN), true);
    sent(&s);
    for token in [None, Some("not-a-token-of-this-server-at-all")] {
        for tool in ["metric_names", "metric_stats"] {
            let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": tool, "arguments": {"project": "api"}}});
            let (status, body) = s.post(token, call).await;
            assert_eq!(status, 401, "{tool}: {body}");
            assert!(!body.to_string().contains("req"), "{body}");
        }
    }
}

#[tokio::test]
async fn a_where_of_more_than_a_hundred_values_is_refused() {
    let s = server_taking(Some(ADMIN), true);
    let reader = s.token("reader", Level::Read, false);
    let values: Vec<String> = (0..=100).map(|n| n.to_string()).collect();
    let args = json!({"project": "api", "name": "req", "agg": "sum", "where": {"k": values}});
    let (said, error) = s.call(&reader, "metric_stats", args).await;
    assert_eq!(
        (said.as_str(), error),
        (r#"a where of "k" with 101 values: at most 100"#, true)
    );
}

#[tokio::test]
async fn a_long_key_is_refused_by_its_length_without_being_quoted() {
    let s = server_taking(Some(ADMIN), true);
    let reader = s.token("reader", Level::Read, false);
    let long = "k".repeat(200_000);
    let cases = [
        (
            "metric_names",
            json!({"project": "api", (long.as_str()): 1}),
            "an unknown argument of 200000 bytes: at most 128",
        ),
        (
            "metric_stats",
            json!({"project": "api", "name": "req", "agg": "sum", "where": {(long.as_str()): {}}}),
            "a where key of 200000 bytes: at most 128",
        ),
        (
            "metric_stats",
            json!({"project": "api", "name": "req", "agg": "sum", "where": {(long.as_str()): [1]}}),
            "a where key of 200000 bytes: at most 128",
        ),
    ];
    for (tool, args, says) in cases {
        let (said, error) = s.call(&reader, tool, args).await;
        assert_eq!((said.as_str(), error), (says, true), "{tool}");
    }
}

#[test]
fn the_values_of_a_where_are_counted_before_they_are_read() {
    let many = vec![json!({}); 101];
    let args = json!({"project": "api", "name": "req", "agg": "sum", "where": {"k": many}});
    let said = view::said(&stats_args(args).call().unwrap_err());
    assert_eq!(said, r#"a where of "k" with 101 values: at most 100"#);
}

#[test]
fn a_limit_is_a_whole_number_written_either_way() {
    let limit = |v: Value| {
        let args = json!({"project": "api", "name": "req", "agg": "sum", "limit": v});
        stats_args(args)
            .call()
            .map(|c| c.limit)
            .map_err(|e| view::said(&e))
    };
    assert_eq!(limit(json!(10)), Ok(Some(10)));
    assert_eq!(limit(json!(10.0)), Ok(Some(10)));
    assert_eq!(
        limit(json!(1e300)),
        Err("a limit of 1e300: from 1 to 50".to_owned())
    );
    assert_eq!(
        limit(json!(2.5)),
        Err("limit is not a whole number: give 1 to 50".to_owned())
    );
}

#[test]
fn the_schemas_take_no_other_argument_and_where_values_of_each_kind() {
    let names = rmcp::schemars::schema_for!(MetricNames);
    assert_eq!(names.get("additionalProperties"), Some(&json!(false)));
    let stats = serde_json::to_value(rmcp::schemars::schema_for!(MetricStats)).unwrap();
    assert_eq!(stats["additionalProperties"], false);
    let schema = stats.to_string();
    for kind in [r#""string""#, r#""number""#, r#""boolean""#] {
        assert!(schema.contains(kind), "{kind}: {schema}");
    }
}
