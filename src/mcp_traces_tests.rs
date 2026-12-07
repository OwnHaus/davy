//! The trace tools on `/mcp`, with and without `--unstable-traces`.

use super::super::router;
use crate::{
    access::Level,
    retention::{Days, Defaults},
    store, time,
    token::Token,
    tokens::{self, Name},
    traces::{
        hex,
        view::fixture::{self, CHECKOUT, LONE, REMOTE, ROOT, SELECT, STOCK},
    },
    usage,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::header,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use tower::ServiceExt;

const ADMIN: &str = "a-test-token-that-is-long-enough!";
const HOUR_NS: i64 = 3_600_000_000_000;

struct Server {
    app: Router,
    data: PathBuf,
    /// Applies the jobs, as in `davy serve`.
    _writer: store::Writer,
    end: i64,
}

/// `/mcp` over the fixture, its checkout ending an hour back, with
/// `--unstable-traces` when `traces`.
fn server(name: &str, traces: bool) -> Server {
    let end = time::now_ns() - HOUR_NS;
    let data = fixture::data(name, end);
    let writer = store::Writer::start(store::open(&data).unwrap(), 64);
    let defaults = Defaults {
        traces: traces.then(|| Days::new(30).unwrap()),
        ..Defaults::default()
    };
    let app = router(
        data.clone(),
        writer.sender.clone(),
        Some(Token::new(ADMIN)),
        &url::Url::parse("https://davy.example/").unwrap(),
        defaults,
        usage::Shared::default(),
    )
    .unwrap();
    Server {
        app,
        data,
        _writer: writer,
        end,
    }
}

impl Server {
    fn token(&self, name: &str, level: Level, unlocked: bool) -> String {
        let c = store::open(&self.data).unwrap();
        let name = Name::parse(name).unwrap();
        let (_, secret) = tokens::create(&c, &name, level, time::now_ms())
            .unwrap()
            .unwrap();
        if unlocked {
            let unlock = tokens::Change::Unlock {
                name: name.as_str().into(),
                by: "ann@example.com".into(),
                at: time::now_ms(),
            };
            tokens::apply(&c, &unlock).unwrap().unwrap();
        }
        secret
    }

    async fn post(&self, token: &str, body: Value) -> Value {
        let req = axum::http::Request::post("/mcp")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let r = self
            .app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let body = to_bytes(r.into_body(), 4_000_000).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn tools(&self, token: &str) -> Vec<String> {
        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let body = self.post(token, list).await;
        let mut names: Vec<String> = body["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    }

    /// The whole reply to a call of `tool` by the admin token.
    async fn reply(&self, tool: &str, arguments: Value) -> Value {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": tool, "arguments": arguments}});
        self.post(ADMIN, call).await
    }

    /// The answer of a call that must succeed, as JSON.
    async fn ok(&self, tool: &str, arguments: Value) -> Value {
        let reply = self.reply(tool, arguments).await;
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert_ne!(reply["result"]["isError"], json!(true), "{text}");
        serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
    }

    /// The text of a call that must fail.
    async fn refused(&self, tool: &str, arguments: Value) -> String {
        let reply = self.reply(tool, arguments).await;
        assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

fn ids(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .collect()
}

const TRACE_TOOLS: [&str; 3] = ["get_trace", "search_spans", "span_stats"];

#[tokio::test]
async fn a_read_token_sees_the_trace_tools_only_with_the_flag() {
    let on = server("mcp-traces-on", true);
    let off = server("mcp-traces-off", false);
    for (s, flag) in [(&on, true), (&off, false)] {
        let read = s.token("reader", Level::Read, false);
        let unlocked = s.token("trusted", Level::Full, true);
        let (read, all) = (s.tools(&read).await, s.tools(&unlocked).await);
        let has = |names: &[String]| TRACE_TOOLS.iter().all(|t| names.iter().any(|n| n == t));
        assert_eq!(
            (read.len(), all.len()),
            if flag { (15, 21) } else { (12, 18) }
        );
        assert_eq!((has(&read), has(&all)), (flag, flag));
    }
}

#[tokio::test]
async fn without_the_flag_every_answer_is_as_before() {
    let s = server("mcp-traces-none", false);
    let args = json!({"trace_id": hex(&CHECKOUT)});
    for tool in ["get_trace", "search_spans", "span_stats"] {
        let reply = s.reply(tool, args.clone()).await;
        assert_eq!(
            reply["error"]["message"], "tool not found",
            "{tool}: {reply}"
        );
    }
    let schema = s.ok("schema", json!({})).await;
    let schema = schema.as_str().unwrap();
    assert!(!schema.contains("Spans are not in SQL"), "{schema}");
    assert!(!schema.contains("duration:>200ms"), "{schema}");
    let status = s.ok("project_status", json!({"slug": "api"})).await;
    assert!(status.get("last_span").is_none(), "{status}");
    assert!(status["retention"].get("traces").is_none(), "{status}");
}

#[tokio::test]
async fn with_the_flag_schema_and_project_status_tell_of_spans() {
    let s = server("mcp-traces-schema", true);
    let schema = s.ok("schema", json!({})).await;
    assert!(schema.as_str().unwrap().contains("duration:>200ms"));
    let status = s.ok("project_status", json!({"slug": "api"})).await;
    assert_eq!(status["last_span"], json!(s.end));
}

#[tokio::test]
async fn get_trace_answers_the_tree_its_error_and_its_log() {
    let s = server("mcp-get-trace", true);
    let t = s.ok("get_trace", json!({"trace_id": hex(&CHECKOUT)})).await;
    assert_eq!(t["total"], 4);
    assert_eq!(ids(&t["spans"]).len(), 4);
    assert_eq!(t["spans"][0]["id"], hex(&ROOT));
    assert_eq!(t["spans"][1]["project"], "web");
    assert_eq!(t["spans"][3]["status"], "error");
    assert_eq!(t["spans"][3]["duration_ms"], 1_500.0);
    assert_eq!(t["errors"][0]["span"], hex(&SELECT));
    assert_eq!(t["logs"][0]["message"], "lock wait on orders");
    let one = json!({"trace_id": hex(&CHECKOUT), "span_id": hex(&REMOTE)});
    let span = s.ok("get_trace", one).await;
    assert_eq!(span["span"]["name"], "GET /stock");
    assert_eq!(span["span"]["project"], "web");
    // Of api alone the trace of web is empty, even with its time.
    let at = time::rfc3339(s.end);
    let other = json!({"trace_id": hex(&STOCK), "project": "api", "at": at});
    let t = s.ok("get_trace", other).await;
    assert_eq!((&t["total"], &t["spans"]), (&json!(0), &json!([])));
    let unknown = s.refused("get_trace", json!({"trace_id": "x"})).await;
    assert!(unknown.contains("32 hex digits"), "{unknown}");
    let extra = json!({"trace_id": hex(&CHECKOUT), "dur": 1});
    let reply = s.reply("get_trace", extra).await;
    assert!(reply.get("error").is_some() || reply["result"]["isError"] == json!(true));
}

#[tokio::test]
async fn search_spans_filters_orders_and_stays_in_its_project() {
    let s = server("mcp-search-spans", true);
    let since = time::rfc3339(s.end - HOUR_NS);
    let failed = json!({"status": "error", "order": "slowest", "since": since});
    let found = s.ok("search_spans", failed).await;
    assert_eq!(ids(&found["spans"]), [hex(&ROOT), hex(&SELECT)]);
    assert_eq!(found["spans"][0]["trace_id"], hex(&CHECKOUT));
    let web = s
        .ok("search_spans", json!({"project": "web", "since": since}))
        .await;
    assert_eq!(ids(&web["spans"]), [hex(&REMOTE), hex(&LONE)]);
    assert!(
        web["spans"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["project"] == "web")
    );
    let capped = s
        .ok("search_spans", json!({"limit": 100_000, "since": since}))
        .await;
    assert_eq!(capped["spans"].as_array().unwrap().len(), 5);
    let long = s
        .refused("search_spans", json!({"query": "a".repeat(1_001)}))
        .await;
    assert_eq!(long, "the query has at most 1000 characters");
    let raw = s
        .refused("search_spans", json!({"query": "project:2"}))
        .await;
    assert!(raw.contains("not a field of the span query"), "{raw}");
}

#[tokio::test]
async fn span_stats_count_segments_unless_asked_for_every_span() {
    let s = server("mcp-span-stats", true);
    let since = time::rfc3339(s.end - HOUR_NS);
    let st = s
        .ok("span_stats", json!({"since": since, "sort": "count"}))
        .await;
    assert_eq!(st["total"], 3);
    assert_eq!(st["groups"][0]["value"], "GET /stock");
    // The fixture's SDK gave no sample rate and Davy kept every trace.
    assert_eq!(st["sample_rate"], json!({"low": 1.0, "high": 1.0}));
    assert!(st["note"].as_str().unwrap().contains("1%"));
    let all = json!({"since": since, "segment": false, "by": "service", "sort": "count"});
    let st = s.ok("span_stats", all).await;
    assert_eq!(st["total"], 5);
    assert_eq!(st["groups"][0]["value"], "api");
    let bad = s.refused("span_stats", json!({"by": "nothing"})).await;
    assert!(bad.contains("nothing"), "{bad}");
}

#[tokio::test]
async fn a_project_being_removed_is_refused_and_never_answered() {
    let s = server("mcp-traces-removed", true);
    fixture::remove(&s.data, 2, "web");
    let since = time::rfc3339(s.end - HOUR_NS);
    let text = s.refused("search_spans", json!({"project": "web"})).await;
    assert!(text.contains("is being removed"), "{text}");
    let text = s.refused("span_stats", json!({"project": "web"})).await;
    assert!(text.contains("is being removed"), "{text}");
    let found = s.ok("search_spans", json!({"since": since})).await;
    assert!(
        found["spans"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["project"] == "api")
    );
    let t = s.ok("get_trace", json!({"trace_id": hex(&CHECKOUT)})).await;
    assert_eq!(t["total"], 3);
}

#[tokio::test]
async fn issue_context_gives_the_trace_only_with_the_flag() {
    let on = server("mcp-issue-trace-on", true);
    let ctx = on.ok("issue_context", json!({"issue_id": 1})).await;
    assert_eq!(
        ctx["trace"],
        json!({
            "trace_id": hex(&CHECKOUT),
            "root": {"name": "POST /checkout", "service": "api", "duration_ms": 1_840.0, "status": "error"},
            "spans": 4,
            "error_span": {"id": hex(&SELECT), "name": "SELECT orders", "duration_ms": 1_500.0},
            "path": ["POST /checkout", "OrderService.place", "SELECT orders"],
            "slowest": [
                {"name": "POST /checkout", "duration_ms": 1_840.0},
                {"name": "OrderService.place", "duration_ms": 1_600.0},
                {"name": "SELECT orders", "duration_ms": 1_500.0},
                {"name": "GET /stock", "duration_ms": 30.0},
            ],
            "more": "get_trace",
        })
    );
    let off = server("mcp-issue-trace-off", false);
    let ctx = off.ok("issue_context", json!({"issue_id": 1})).await;
    assert!(ctx.get("trace").is_none(), "{ctx}");
    assert_eq!(ctx["issue"]["project"], "api");
}

#[test]
fn a_span_query_nested_or_long_past_the_limit_is_refused() {
    use crate::test_support::{block_on_serve_stack, nested};
    block_on_serve_stack(|| async {
        let s = server("mcp-span-depth", true);
        let deep = "the query has at most 64 opening parentheses and NOTs together";
        let long = "the query has at most 1000 characters";
        for tool in ["search_spans", "span_stats"] {
            for (depth, error) in [(65, deep), (400, deep), (2_000, long)] {
                let query = json!({"query": nested(depth, "checkout")});
                assert_eq!(s.refused(tool, query).await, error, "{tool} {depth}");
            }
            // Joined to the filters, the query at the limit still runs.
            let at_limit = json!({"query": nested(64, "checkout"), "service": "api"});
            s.ok(tool, at_limit).await;
        }
    });
}

#[tokio::test]
async fn an_attribute_with_dots_in_its_key_is_found_and_grouped() {
    let s = server("mcp-span-dotted", true);
    let since = time::rfc3339(s.end - HOUR_NS);
    for query in [
        r#"attributes.http.route:"/checkout""#,
        r#"attributes.http\.route:"/checkout""#,
    ] {
        let found = s
            .ok("search_spans", json!({"query": query, "since": since}))
            .await;
        assert_eq!(ids(&found["spans"]), [hex(&ROOT)], "{query}");
    }
    for by in ["attributes.http.route", r"attributes.http\.route"] {
        let all = json!({"since": since, "segment": false, "by": by, "sort": "count"});
        let st = s.ok("span_stats", all).await;
        assert_eq!(st["groups"][0]["value"], "/checkout", "{by} {st}");
        assert_eq!(st["groups"][0]["count"], 1, "{by} {st}");
    }
    // The query is one term beside service, whatever its OR.
    let either = json!({"query": r#"name:"GET /stock" OR name:"POST /checkout""#,
                        "service": "web", "since": since});
    let found = s.ok("search_spans", either).await;
    assert_eq!(ids(&found["spans"]), [hex(&REMOTE), hex(&LONE)]);
    let star = s
        .refused("search_spans", json!({"query": "name:POST*"}))
        .await;
    assert_eq!(
        star,
        r#"invalid query "name:POST*": name matches the whole value, exact case, so it takes no *: write the value out, such as name:"POST /checkout""#
    );
}

#[tokio::test]
async fn get_trace_leaves_out_an_error_span_that_is_no_span_id() {
    let s = server("mcp-trace-odd-span", true);
    fixture::event(&s.data, s.end, 2, &json!(42));
    fixture::event(&s.data, s.end, 3, &json!("not-hex-at-all!!"));
    let t = s.ok("get_trace", json!({"trace_id": hex(&CHECKOUT)})).await;
    let spans: Vec<&Value> = t["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["span"])
        .collect();
    assert_eq!(spans, [&json!(hex(&SELECT)), &Value::Null, &Value::Null]);
}
