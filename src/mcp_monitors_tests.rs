//! The `monitors` tool on `/mcp`, against a real store writer: the gate
//! `--unstable-uptime`, who reads it, its arguments and errors, the marker
//! test on its answers, and that no tool of any level changes, starts or
//! ends a monitor or a window.

use super::super::access::tests::{ADMIN, Server, server, server_with};
use super::{CHECKS, NOTE};
use crate::{
    access::Level,
    monitor::{
        cli::{MonitorArgs, run},
        maintenance::{Note, Scope, When},
        maintenance_store::{self, NewWindow},
        shown::MAX_CHECKS,
    },
    store,
};
use clap::Parser;
use rusqlite::{Connection, types::Value as Sql};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Parser)]
struct Davy {
    #[command(subcommand)]
    command: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    Monitor(MonitorArgs),
}

/// Runs `davy monitor ARGS --unstable-uptime --data DATA`, which must
/// succeed.
pub(super) fn monitor(data: &Path, args: &[&str]) {
    let mut line = vec!["davy", "monitor"];
    line.extend(args);
    line.extend(["--unstable-uptime", "--data", data.to_str().unwrap()]);
    let Top::Monitor(parsed) = Davy::try_parse_from(line).unwrap().command;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let ran = run(&mut out, &mut err, &mut "".as_bytes(), parsed);
    ran.unwrap_or_else(|e| panic!("{args:?}: {e:#}"));
}

pub(super) fn open(data: &Path) -> Connection {
    store::open(data).unwrap()
}

/// A window over project `api` from an hour ago for two hours, with the
/// note `note`. Gives its id.
pub(super) fn window(data: &Path, note: &str) -> i64 {
    let now = crate::time::now_ms();
    let w = NewWindow {
        scope: Scope::Project(1),
        when: When::Once {
            from: now - 3_600_000,
            until: now + 3_600_000,
        },
        note: Some(Note::parse(note).unwrap()),
    };
    maintenance_store::add(&open(data), now, &w)
        .unwrap()
        .unwrap()
}

/// A server with `--unstable-uptime`, the HTTP monitor 1 `API` and the
/// heartbeat 2 `backup` of project `api`, and one window.
fn uptime() -> Server {
    let s = server_with(Some(ADMIN), true);
    let url = "https://api.example/health";
    monitor(
        &s.data,
        &[
            "add",
            "api",
            "API",
            "--url",
            url,
            "--header",
            "X-Api-Key: k",
        ],
    );
    monitor(
        &s.data,
        &[
            "add",
            "api",
            "backup",
            "--heartbeat",
            "--every",
            "1d",
            "--slug",
            "backup",
        ],
    );
    window(&s.data, "database upgrade");
    s
}

/// The answer of a call that must succeed, parsed.
async fn answer(s: &Server, token: &str, args: Value) -> Value {
    let (text, error) = s.call(token, "monitors", args).await;
    assert!(!error, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// The error text of a call that must fail.
async fn refused(s: &Server, token: &str, args: Value) -> String {
    let (text, error) = s.call(token, "monitors", args).await;
    assert!(error, "{text}");
    text
}

#[tokio::test]
async fn without_unstable_uptime_no_token_sees_or_calls_the_tool() {
    let s = server(Some(ADMIN));
    let read = s.token("reader", Level::Read, false);
    for token in [ADMIN, read.as_str()] {
        assert!(!s.tools(token).await.contains(&"monitors".to_owned()));
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "monitors", "arguments": {}}});
        let (status, body) = s.post(Some(token), call).await;
        assert_eq!(status, 200, "{body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("tool not found"), "{body}");
    }
}

#[tokio::test]
async fn every_level_reads_monitors_and_windows_with_the_flag() {
    let s = uptime();
    let tokens = [
        s.token("reader", Level::Read, false),
        s.token("triager", Level::Triage, false),
        s.token("full", Level::Full, false),
        ADMIN.to_owned(),
    ];
    for token in &tokens {
        assert!(s.tools(token).await.contains(&"monitors".to_owned()));
        let page = answer(&s, token, json!({})).await;
        let names: Vec<&str> = page["monitors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["API", "backup"]);
        assert_eq!(page["note"], NOTE);
    }
    let page = answer(&s, &tokens[0], json!({})).await;
    let api = &page["monitors"][0];
    assert_eq!(
        (&api["target"], &api["headers"], &api["state"]),
        (
            &json!("https://api.example/health"),
            &json!(["X-Api-Key"]),
            &json!("pending")
        )
    );
    let backup = &page["monitors"][1];
    assert_eq!(
        (&backup["target"], &backup["schedule"], &backup["slug"]),
        (&Value::Null, &json!("every 1d"), &json!("backup"))
    );
    assert!(api.get("checks").is_none(), "{api}");
    let windows = page["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(
        (
            &windows[0]["scope"],
            &windows[0]["note"],
            &windows[0]["active"]
        ),
        (&json!("project"), &json!("database upgrade"), &json!(true))
    );
    let id = &windows[0]["id"];
    for m in page["monitors"].as_array().unwrap() {
        assert_eq!(m["windows"], json!([id]));
    }
    assert_eq!(page["next"], Value::Null);
}

#[tokio::test]
async fn the_arguments_pick_a_project_a_monitor_and_its_checks() {
    let s = uptime();
    let read = s.token("reader", Level::Read, false);
    let c = open(&s.data);
    store::create_project(&c, "web").unwrap();
    monitor(
        &s.data,
        &["add", "web", "Web", "--url", "https://web.example/"],
    );
    let insert = "INSERT INTO checks(monitor_id,at,ok,status,ms) VALUES(1,?1,1,200,30)";
    for at in 0..30 {
        c.execute(insert, [at * 60_000]).unwrap();
    }
    let ids = |page: &Value| -> Vec<i64> {
        let all = page["monitors"].as_array().unwrap();
        all.iter().map(|m| m["id"].as_i64().unwrap()).collect()
    };
    assert_eq!(ids(&answer(&s, &read, json!({})).await), [1, 2, 3]);
    assert_eq!(
        ids(&answer(&s, &read, json!({"project": "web"})).await),
        [3]
    );
    let api = answer(&s, &read, json!({"project": "api"})).await;
    assert_eq!(ids(&api), [1, 2]);
    assert_eq!(api["windows"].as_array().unwrap().len(), 1);
    let one = answer(&s, &read, json!({"monitor": 1})).await;
    assert_eq!(ids(&one), [1]);
    let checks = one["monitors"][0]["checks"].as_array().unwrap();
    assert_eq!(checks.len(), CHECKS);
    assert_eq!(checks[0]["at"], "1970-01-01T00:29:00Z");
    assert_eq!(one["monitors"][0]["last_check"], checks[0]);
    let picked = json!({"project": "api", "monitor": 1, "checks": 3});
    let three = answer(&s, &read, picked).await;
    assert_eq!(three["monitors"][0]["checks"].as_array().unwrap().len(), 3);
    let all = answer(&s, &read, json!({"monitor": 1, "checks": MAX_CHECKS})).await;
    assert_eq!(all["monitors"][0]["checks"].as_array().unwrap().len(), 30);
    let none = answer(&s, &read, json!({"monitor": 1, "checks": 0})).await;
    assert_eq!(none["monitors"][0]["checks"], json!([]));
    assert_eq!(none["windows"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_wrong_argument_is_refused_with_its_reason() {
    let s = uptime();
    let read = s.token("reader", Level::Read, false);
    let cases = [
        (json!({"checks": 5}), "checks needs monitor".to_owned()),
        (
            json!({"monitor": 1, "checks": MAX_CHECKS + 1}),
            format!("checks is at most {MAX_CHECKS}"),
        ),
        (
            json!({"project": "nope"}),
            "unknown project \"nope\"".to_owned(),
        ),
        (json!({"monitor": 99}), "no monitor 99".to_owned()),
        (
            json!({"project": "api", "monitor": 99}),
            "no monitor 99 in project \"api\"".to_owned(),
        ),
        (json!({"limit": 0}), "limit is 1 to 200".to_owned()),
        (json!({"limit": 201}), "limit is 1 to 200".to_owned()),
        (
            json!({"monitor": 1, "limit": 200}),
            "after and limit page a list, not one monitor".to_owned(),
        ),
        (
            json!({"monitor": 1, "after": 0}),
            "after and limit page a list, not one monitor".to_owned(),
        ),
    ];
    for (args, want) in cases {
        assert_eq!(refused(&s, &read, args.clone()).await, want, "{args}");
    }
    let c = open(&s.data);
    store::create_project(&c, "web").unwrap();
    let wrong = json!({"project": "web", "monitor": 1});
    assert_eq!(
        refused(&s, &read, wrong).await,
        "no monitor 1 in project \"web\""
    );
    for args in [
        json!({"bogus": 1}),
        json!({"checks": -1, "monitor": 1}),
        json!({"monitor": "1"}),
        json!({"limit": -1}),
        json!({"after": "1"}),
    ] {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "monitors", "arguments": args}});
        let (_, body) = s.post(Some(&read), call).await;
        assert!(
            body["error"].is_object() || body["result"]["isError"] == true,
            "{args}: {body}"
        );
    }
}

/// Every row of the tables that hold monitors, windows, incidents, checks
/// and expiry state, as text, sorted.
fn snapshot(data: &Path) -> Vec<String> {
    let c = open(data);
    let mut all = Vec::new();
    for table in [
        "monitors",
        "maintenance",
        "maintenance_monitors",
        "incidents",
        "checks",
        "expiry_warnings",
        "rdap_domains",
    ] {
        let mut q = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
        let n = q.column_count();
        let rows = q
            .query_map([], |r| {
                let cells: Vec<Sql> = (0..n).map(|i| r.get(i)).collect::<Result<_, _>>()?;
                Ok(format!("{table} {cells:?}"))
            })
            .unwrap();
        all.extend(rows.map(Result::unwrap));
    }
    all.sort();
    all
}

/// Each tool `token` sees, with its input schema.
async fn listed(s: &Server, token: &str) -> Vec<(String, Value)> {
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let (_, body) = s.post(Some(token), list).await;
    let tools = body["result"]["tools"].as_array().unwrap();
    tools
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_owned(),
                t["inputSchema"].clone(),
            )
        })
        .collect()
}

/// Arguments for every property of `schema`, each a value that names
/// what exists: project `api`, id 1, `true`.
fn filled(schema: &Value) -> Value {
    let Some(props) = schema["properties"].as_object() else {
        return json!({});
    };
    let args = props.iter().map(|(name, p)| {
        let kind = match &p["type"] {
            Value::Array(kinds) => kinds.iter().find(|k| *k != "null").cloned(),
            other => Some(other.clone()),
        };
        let value = match kind.as_ref().and_then(Value::as_str) {
            Some("integer" | "number") => json!(1),
            Some("boolean") => json!(true),
            Some("array") => json!([]),
            Some("object") => json!({}),
            _ => json!("api"),
        };
        (name.clone(), value)
    });
    Value::Object(args.collect())
}

#[tokio::test]
async fn no_tool_of_any_level_changes_starts_or_ends_a_monitor_or_a_window() {
    let s = uptime();
    let url = "https://api.example/";
    monitor(
        &s.data,
        &[
            "add",
            "api",
            "Site",
            "--url",
            url,
            "--domain",
            "api.example",
        ],
    );
    let c = open(&s.data);
    c.execute_batch(
        "INSERT INTO checks(monitor_id,at,ok,status,ms) VALUES(1,1000,0,503,40);
         INSERT INTO incidents(monitor_id,started_at,reason) VALUES(1,1000,'HTTP 503');",
    )
    .unwrap();
    let now = crate::time::now_ms();
    let later = NewWindow {
        scope: Scope::Monitors(vec![1, 3]),
        when: When::Once {
            from: now + 86_400_000,
            until: now + 90_000_000,
        },
        note: None,
    };
    maintenance_store::add(&c, now, &later).unwrap().unwrap();
    let before = snapshot(&s.data);
    assert!(
        before
            .iter()
            .any(|r| r.starts_with("maintenance_monitors ")),
        "{before:?}"
    );
    let tokens = [
        s.token("reader", Level::Read, false),
        s.token("triager", Level::Triage, false),
        s.token("full", Level::Full, false),
        s.token("unlocked", Level::Full, true),
        ADMIN.to_owned(),
    ];
    let writes = [
        "DELETE FROM monitors",
        "UPDATE maintenance SET cut_at=0",
        "INSERT INTO incidents(monitor_id,started_at,reason) VALUES(1,0,'x')",
    ];
    let mut called = 0;
    for token in &tokens {
        for (tool, schema) in listed(&s, token).await {
            let mut tries = vec![json!({}), filled(&schema)];
            if tool == "sql" {
                tries.extend(writes.iter().map(|q| json!({"query": q})));
            }
            for args in tries {
                let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                  "params": {"name": tool, "arguments": args}});
                s.post(Some(token), call).await;
                called += 1;
                assert_eq!(snapshot(&s.data), before, "{tool} {args}");
            }
        }
    }
    assert!(called > 50, "{called}");
}

/// The ids of the monitors of `page`, and its `next`.
fn page(page: &Value) -> (Vec<i64>, Value) {
    let all = page["monitors"].as_array().unwrap();
    let ids = all.iter().map(|m| m["id"].as_i64().unwrap()).collect();
    (ids, page["next"].clone())
}

#[tokio::test]
async fn limit_and_after_page_the_monitors_by_id() {
    let s = uptime();
    let read = s.token("reader", Level::Read, false);
    store::create_project(&open(&s.data), "web").unwrap();
    for (project, name) in [("web", "Web"), ("api", "Docs"), ("web", "Shop")] {
        let url = "https://web.example/";
        monitor(&s.data, &["add", project, name, "--url", url]);
    }
    let cases = [
        (json!({"limit": 2}), vec![1, 2], json!(2)),
        (json!({"after": 2, "limit": 2}), vec![3, 4], json!(4)),
        (json!({"after": 4, "limit": 2}), vec![5], Value::Null),
        (json!({"limit": 5}), vec![1, 2, 3, 4, 5], Value::Null),
        (json!({"limit": 4}), vec![1, 2, 3, 4], json!(4)),
        (json!({"limit": 200}), vec![1, 2, 3, 4, 5], Value::Null),
        (json!({"after": 5}), vec![], Value::Null),
        (json!({"after": -1, "limit": 1}), vec![1], json!(1)),
        (json!({"project": "web", "limit": 1}), vec![3], json!(3)),
        (json!({"project": "web", "after": 3}), vec![5], Value::Null),
        (
            json!({"project": "api", "after": 1, "limit": 1}),
            vec![2],
            json!(2),
        ),
    ];
    for (args, ids, next) in cases {
        let got = page(&answer(&s, &read, args.clone()).await);
        assert_eq!(got, (ids, next), "{args}");
    }
    let last = answer(&s, &read, json!({"after": 5})).await;
    assert_eq!(last["windows"].as_array().unwrap().len(), 1);
    open(&s.data)
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
             INSERT INTO monitors(project_id, name, kind, url, every_s, timeout_s, state, created_at)
             SELECT 1, 'm' || i, 'http', 'https://web.example/', 60, 10, 'pending', 0 FROM n",
        )
        .unwrap();
    let (ids, next) = page(&answer(&s, &read, json!({})).await);
    assert_eq!((ids.len(), next), (100, json!(100)));
}

#[tokio::test]
async fn schema_names_the_monitors_tool_only_when_the_server_lists_it() {
    for uptime in [true, false] {
        let s = server_with(Some(ADMIN), uptime);
        let read = s.token("reader", Level::Read, false);
        let (text, error) = s.call(&read, "schema", json!({})).await;
        assert!(!error, "{text}");
        assert!(text.contains("monitors.kind is http"), "{text}");
        assert_eq!(text.contains("The monitors tool shows"), uptime, "{text}");
    }
}

#[tokio::test]
async fn a_project_being_removed_is_left_out_with_its_windows() {
    let s = uptime();
    let read = s.token("reader", Level::Read, false);
    let c = open(&s.data);
    store::create_project(&c, "web").unwrap();
    monitor(
        &s.data,
        &["add", "web", "Web", "--url", "https://web.example/"],
    );
    let now = crate::time::now_ms();
    let span = When::Once {
        from: now + 3_600_000,
        until: now + 7_200_000,
    };
    let mut ids = Vec::new();
    for scope in [Scope::Project(2), Scope::Monitors(vec![1, 3])] {
        let w = NewWindow {
            scope,
            when: span.clone(),
            note: None,
        };
        ids.push(maintenance_store::add(&c, now, &w).unwrap().unwrap());
    }
    let windows = |page: &Value| -> Vec<i64> {
        let all = page["windows"].as_array().unwrap();
        all.iter().map(|w| w["id"].as_i64().unwrap()).collect()
    };
    let before = answer(&s, &read, json!({})).await;
    assert_eq!(windows(&before), [1, ids[0], ids[1]]);
    assert_eq!(before["monitors"][2]["windows"], json!([ids[0], ids[1]]));
    c.execute_batch("INSERT INTO removed_projects(id, slug, removed_at) VALUES (2, 'web', 5)")
        .unwrap();
    let after = answer(&s, &read, json!({})).await;
    assert_eq!(page(&after).0, [1, 2]);
    assert_eq!(windows(&after), [1, ids[1]]);
    assert_eq!(
        refused(&s, &read, json!({"project": "web"})).await,
        "unknown project \"web\""
    );
    assert_eq!(
        refused(&s, &read, json!({"monitor": 3})).await,
        "no monitor 3"
    );
}
