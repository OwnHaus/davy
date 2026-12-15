//! The Uptime routes with `--unstable-uptime`: each kind of monitor as the
//! `monitors` tool shows it, a held incident, the maintenance windows and
//! their route, which is no route without the flag, and the marker test of
//! "Web UI" in "More kinds of uptime checks" of `docs/design.md`.

use super::{NO_HASH_WAIT, Reply, Ui, build_on, status_cache};
use crate::{
    monitor::{
        cli::{MonitorArgs, run},
        maintenance::{Note, Scope, When},
        maintenance_store::{self, NewWindow},
        shown::{self, Pick},
    },
    retention::Defaults,
    store, time,
};
use clap::Parser;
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

/// The fields of a monitor row before `--unstable-uptime`, which a server
/// without the flag still gives byte for byte.
const ROW: [&str; 12] = [
    "every_s",
    "hourly",
    "id",
    "kind",
    "last_heard",
    "name",
    "open_since",
    "project",
    "schedule",
    "slug",
    "state",
    "url",
];

/// A UI on its own data directory, with `--unstable-uptime` when `uptime`,
/// project `shop` and a person, whose cookie it gives.
pub(super) fn site(uptime: bool) -> (Ui, std::path::PathBuf, String) {
    let data = crate::test_support::scratch("ui-kinds");
    let status = status_cache(&data);
    let s = build_on(
        &data,
        NO_HASH_WAIT,
        None,
        Defaults::default(),
        status,
        uptime,
    );
    store::create_project(&s.db, "shop").unwrap();
    let cookie = s.person("ann@example.com", time::now_ms());
    (s, data, cookie)
}

/// Monitors 1 to 4 of `shop`, one of each kind: `web` (HTTP), `backup`
/// (heartbeat), `db` (TCP) and `resolve` (DNS). `db` has an open incident
/// held by window 1, which covers it. Gives window 1's id.
pub(super) fn kinds(data: &Path, s: &Ui, now: i64) -> i64 {
    monitor(
        data,
        &["add", "shop", "web", "--url", "https://shop.example/health"],
    );
    monitor(
        data,
        &["add", "shop", "backup", "--heartbeat", "--every", "1h"],
    );
    monitor(
        data,
        &["add", "shop", "db", "--tcp", "db.shop.example:5432"],
    );
    let dns = [
        "add",
        "shop",
        "resolve",
        "--dns",
        "shop.example",
        "--type",
        "AAAA",
    ];
    monitor(data, &dns);
    let window = NewWindow {
        scope: Scope::Monitors(vec![3]),
        when: When::Once {
            from: now - 3_600_000,
            until: now + 3_600_000,
        },
        note: Some(Note::parse("MARK-note").unwrap()),
    };
    let id = maintenance_store::add(&s.db, now, &window)
        .unwrap()
        .unwrap();
    s.db.execute(
        "INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until) VALUES (3,?1,'refused',?2,?3)",
        rusqlite::params![now - 60_000, id, now + 3_600_000],
    )
    .unwrap();
    let checked = "UPDATE monitors SET last_check_at=?1 WHERE id=3";
    s.db.execute(checked, [now - 30_000]).unwrap();
    id
}

/// What the `monitors` tool reads at `now`: each monitor and the windows.
pub(super) fn tool(data: &Path, now: i64) -> (Vec<Value>, Value) {
    let mut c = store::open(data).unwrap();
    let tx = c.transaction().unwrap();
    let read = shown::read(&tx, Pick::default(), now).unwrap();
    let monitors = read
        .monitors
        .iter()
        .map(|m| serde_json::to_value(m).unwrap());
    (
        monitors.collect(),
        serde_json::to_value(&read.windows).unwrap(),
    )
}

pub(super) async fn get(s: &Ui, uri: &str, cookie: &str) -> Reply {
    s.get(uri, &[("cookie", cookie)]).await
}

/// The keys of a row, without `tool`.
fn keys(row: &Value) -> Vec<&str> {
    let keys = row.as_object().unwrap().keys().map(String::as_str);
    let mut keys: Vec<&str> = keys.filter(|k| *k != "tool").collect();
    keys.sort_unstable();
    keys
}

#[tokio::test]
async fn with_the_flag_each_kind_shows_as_the_tool_shows_it() {
    let (s, data, cookie) = site(true);
    let now = time::now_ms();
    let window = kinds(&data, &s, now);
    let list = get(&s, "/ui/api/monitors", &cookie).await;
    assert_eq!(list.status, 200, "{}", list.body);
    let rows = list.body["monitors"].as_array().unwrap();
    let named: Vec<(&str, &str)> = rows
        .iter()
        .map(|r| (r["name"].as_str().unwrap(), r["kind"].as_str().unwrap()))
        .collect();
    let kinds = [
        ("backup", "heartbeat"),
        ("db", "tcp"),
        ("resolve", "dns"),
        ("web", "http"),
    ];
    assert_eq!(named, kinds);
    let (tool, windows) = tool(&data, now);
    for row in rows {
        assert_eq!(keys(row), ROW);
        let id = row["id"].as_i64().unwrap();
        let shown = tool.iter().find(|t| t["id"] == id).unwrap();
        assert_eq!(&row["tool"], shown, "{row}");
    }
    let db = &rows[1];
    assert_eq!(db["url"], Value::Null);
    assert_eq!(db["schedule"], Value::Null, "a TCP monitor has no schedule");
    assert_eq!(db["last_heard"], time::rfc3339_ms(now - 30_000));
    let t = &db["tool"];
    assert_eq!(t["target"], "db.shop.example:5432");
    assert_eq!(
        (&t["host"], &t["port"], &t["tls"]),
        (&json!("db.shop.example"), &json!(5432), &json!(false))
    );
    assert_eq!(t["incident"]["held_by"], window);
    assert_eq!(
        t["incident"]["held_until"],
        time::rfc3339_ms(now + 3_600_000)
    );
    assert_eq!(t["windows"], json!([window]));
    let dns = &rows[2]["tool"];
    assert_eq!(
        (&dns["target"], &dns["type"]),
        (&json!("shop.example AAAA"), &json!("AAAA"))
    );
    assert_eq!(rows[3]["tool"]["method"], "GET");
    assert_eq!(rows[0]["tool"]["target"], Value::Null);

    let one = get(&s, "/ui/api/monitors/3", &cookie).await;
    assert_eq!(one.status, 200);
    assert_eq!(one.body["monitor"]["tool"], tool[2]);
    assert_eq!(one.body["monitor"]["kind"], "tcp");
    assert_eq!(one.body["incidents"][0]["reason"], "refused");

    let m = get(&s, "/ui/api/maintenance", &cookie).await;
    assert_eq!(m.status, 200, "{}", m.body);
    assert_eq!(m.body, json!({ "windows": windows }));
    let w = &m.body["windows"][0];
    assert_eq!(
        (&w["id"], &w["active"], &w["note"]),
        (&json!(window), &json!(true), &json!("MARK-note"))
    );
    assert_eq!(w["monitors"], json!([3]));
    for (uri, status) in [
        ("/ui/api/maintenance?full=1", 400),
        ("/ui/api/maintenance/1", 404),
    ] {
        assert_eq!(get(&s, uri, &cookie).await.status, status, "{uri}");
    }
    let anon = s.get("/ui/api/maintenance", &[]).await;
    assert_eq!(
        (anon.status, anon.body),
        (401, json!({ "error": "log in first" }))
    );
}

#[tokio::test]
async fn without_the_flag_the_route_is_unknown_and_the_fields_stay() {
    let (s, data, cookie) = site(false);
    let now = time::now_ms();
    kinds(&data, &s, now);
    let unknown = get(&s, "/ui/api/no-such-thing", &cookie).await;
    let m = get(&s, "/ui/api/maintenance", &cookie).await;
    assert_eq!(
        (m.status, &m.body),
        (404, &json!({ "error": "no such route" }))
    );
    assert_eq!((m.status, m.body), (unknown.status, unknown.body));
    let list = get(&s, "/ui/api/monitors", &cookie).await;
    let rows = list.body["monitors"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        let all: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(!all.contains(&"tool"), "{row}");
    }
    let web = &rows[3];
    assert_eq!(keys(web), ROW);
    let expected = json!({
        "id": 1, "project": "shop", "name": "web", "kind": "http",
        "url": "https://shop.example/health", "state": "pending", "every_s": 60,
        "last_heard": null, "open_since": null, "schedule": null, "slug": null,
        "hourly": web["hourly"],
    });
    assert_eq!(web, &expected);
    let one = get(&s, "/ui/api/monitors/1", &cookie).await;
    assert_eq!(one.body["monitor"], expected);
}

/// Monitor 5 `hook` sends a header and a body to a URL with a query string
/// and a fragment, 6 `bearer` a bearer token, and 7 `login` has a login in
/// its URL, which the CLI refuses, so it is written to its row. Gives the
/// heartbeat token of monitor 2.
fn marked(data: &Path) -> String {
    let hook = "https://shop.example/MARK-path/hook?key=MARK-query#MARK-fragment";
    let mut args = vec!["add", "shop", "hook", "--url", hook, "--method", "post"];
    args.extend(["--header", "X-Api-Key: MARK-header", "--body", "MARK-body"]);
    args.extend(["--header", "Content-Type: text/plain"]);
    monitor(data, &args);
    let bearer = ["add", "shop", "bearer", "--url", "https://shop.example/b"];
    monitor(data, &[&bearer[..], &["--bearer", "MARK-bearer"]].concat());
    monitor(
        data,
        &["add", "shop", "login", "--url", "https://shop.example/l"],
    );
    let c = store::open(data).unwrap();
    c.execute_batch(
        "UPDATE monitors SET url='https://ops:MARK-login@shop.example/l?key=MARK-query#MARK-fragment' WHERE id=7",
    )
    .unwrap();
    c.query_row("SELECT heartbeat_token FROM monitors WHERE id=2", [], |r| {
        r.get(0)
    })
    .unwrap()
}

#[tokio::test]
async fn no_uptime_route_shows_a_header_value_body_login_query_or_heartbeat_token() {
    let (s, data, cookie) = site(true);
    kinds(&data, &s, time::now_ms());
    let token = marked(&data);
    let mut seen = String::new();
    let mut uris = vec![
        "/ui/api/monitors".to_owned(),
        "/ui/api/maintenance".to_owned(),
    ];
    uris.extend((1..=7).map(|id| format!("/ui/api/monitors/{id}")));
    for uri in &uris {
        let r = get(&s, uri, &cookie).await;
        assert_eq!(r.status, 200, "{uri}");
        seen += &r.body.to_string();
    }
    let secrets = [
        "MARK-header",
        "MARK-bearer",
        "MARK-body",
        "MARK-login",
        "ops:",
        "MARK-query",
        "MARK-fragment",
        &token,
    ];
    for secret in secrets {
        assert!(!seen.contains(secret), "{secret} shows: {seen}");
    }
    // What the design shows: the URL's path, header names and the note.
    for shown in [
        "https://shop.example/MARK-path/hook\"",
        "\"X-Api-Key\"",
        "\"Authorization\"",
        "MARK-note",
    ] {
        assert!(seen.contains(shown), "{shown} is missing: {seen}");
    }
}

#[tokio::test]
async fn every_monitor_has_its_fields_past_the_page_of_the_tool() {
    let (s, data, cookie) = site(true);
    kinds(&data, &s, time::now_ms());
    let columns: Vec<String> = s
        .db
        .prepare("SELECT name FROM pragma_table_info('monitors') WHERE name NOT IN ('id','name')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let columns = columns.join(",");
    let copies = shown::MAX_LIMIT;
    s.db.execute(
        &format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{copies})
             INSERT INTO monitors(name,{columns})
             SELECT 'web-'||i,{columns} FROM n, monitors WHERE id=1"
        ),
        [],
    )
    .unwrap();
    let list = get(&s, "/ui/api/monitors", &cookie).await;
    let rows = list.body["monitors"].as_array().unwrap();
    assert_eq!(rows.len(), copies + 4);
    let without: Vec<&Value> = rows.iter().filter(|r| r["tool"].is_null()).collect();
    assert!(without.is_empty(), "{without:?}");
}
