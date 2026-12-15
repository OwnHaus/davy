//! Each field of a monitor as the `monitors` MCP tool shows it, read from
//! rows the CLI, the checks and the windows wrote.

use super::checkin_store_tests::ms;
use super::cli_tests::{fixture, on};
use super::hold_tests::{down, up};
use super::maintenance::Scope;
use super::maintenance_store::{self, NewWindow};
use super::maintenance_store_tests::{NOW, once};
use super::shown::{self, MAX_CHECKS, Pick, shown_url};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::Path;

const DAY_MS: i64 = 86_400_000;

/// Runs `davy monitor ARGS --unstable-uptime`, which must succeed.
pub(super) fn add(data: &Path, args: &[&str]) {
    let (r, _, err) = on(data, args);
    r.unwrap_or_else(|e| panic!("{args:?}: {e}\n{err}"));
}

pub(super) fn open(data: &Path) -> Connection {
    crate::store::open(data).unwrap()
}

/// The monitors `pick` names at `at`, as JSON.
pub(super) fn read(data: &Path, pick: Pick, at: &str) -> Vec<Value> {
    let mut c = open(data);
    let tx = c.transaction().unwrap();
    let read = shown::read(&tx, pick, ms(at)).unwrap();
    read.monitors
        .iter()
        .map(|m| serde_json::to_value(m).unwrap())
        .collect()
}

/// Monitor `id` at `at`.
pub(super) fn one(data: &Path, id: i64, at: &str) -> Value {
    let pick = Pick {
        monitor: Some(id),
        ..Pick::default()
    };
    let mut all = read(data, pick, at);
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

pub(super) fn sql(data: &Path, sql: &str) {
    open(data).execute_batch(sql).unwrap();
}

/// The fields every kind shares, of a monitor that never ran.
fn idle(
    id: i64,
    name: &str,
    kind: &str,
    target: Option<&str>,
    every: i64,
    timeout: Option<i64>,
) -> Value {
    json!({
        "id": id, "project": "shop", "name": name, "kind": kind, "state": "pending",
        "target": target, "every_s": every, "timeout_s": timeout,
        "last_check": null, "incident": null, "certificate": null, "domain": null,
        "windows": [],
    })
}

/// `base` with the fields of `parts` added.
fn with(mut base: Value, parts: Value) -> Value {
    let (Value::Object(b), Value::Object(p)) = (&mut base, parts) else {
        panic!("objects only");
    };
    b.extend(p);
    base
}

#[test]
fn the_url_loses_its_login_query_and_fragment() {
    let cases = [
        (
            "https://ops:pw@shop.example/a?key=1#x",
            "https://shop.example/a",
        ),
        ("https://shop.example:8443/", "https://shop.example:8443/"),
        ("http://[::1]/h?", "http://[::1]/h"),
    ];
    for (url, shown) in cases {
        assert_eq!(shown_url(url).as_deref(), Some(shown), "{url}");
    }
    assert_eq!(shown_url("not a url"), None);
}

#[test]
fn an_http_monitor_shows_what_it_sends_by_name_and_size() {
    let data = fixture("shown-http");
    add(
        &data,
        &[
            "add",
            "shop",
            "API",
            "--url",
            "https://shop.example/api?key=1#top",
            "--method",
            "post",
            "--header",
            "X-Api-Key: one",
            "--header",
            "Content-Type: application/json",
            "--body",
            "{\"a\":1}",
            "--expect-status",
            "200-299,301",
            "--no-redirects",
            "--every",
            "2m",
            "--timeout",
            "5s",
        ],
    );
    add(
        &data,
        &["add", "shop", "Web", "--url", "https://shop.example/"],
    );
    add(
        &data,
        &[
            "add",
            "shop",
            "Same",
            "--url",
            "https://shop.example/",
            "--header",
            "X-Api-Key: k",
        ],
    );
    let target = Some("https://shop.example/api");
    let api = json!({
        "method": "POST", "headers": ["X-Api-Key", "Content-Type"], "body_bytes": 7,
        "statuses": "200-299,301", "redirects": "none",
    });
    assert_eq!(
        one(&data, 1, NOW),
        with(idle(1, "API", "http", target, 120, Some(5)), api)
    );
    let web = json!({
        "method": "GET", "headers": [], "body_bytes": null, "statuses": null,
        "redirects": "all",
    });
    let target = Some("https://shop.example/");
    assert_eq!(
        one(&data, 2, NOW),
        with(idle(2, "Web", "http", target, 60, Some(10)), web)
    );
    assert_eq!(one(&data, 3, NOW)["redirects"], "same_origin");
    // The CLI refuses a login in the URL; a row may still hold one.
    sql(
        &data,
        "UPDATE monitors SET url='https://ops:pw@shop.example/x?k=1' WHERE id=2",
    );
    let web = one(&data, 2, NOW);
    assert_eq!(web["target"], Value::Null);
    assert_eq!(
        web["unreadable"],
        "HTTP monitor 2: the column url holds no valid value"
    );
}

#[test]
fn a_heartbeat_shows_its_schedule_and_slug_and_no_target() {
    let data = fixture("shown-heartbeat");
    add(
        &data,
        &[
            "add",
            "shop",
            "backup",
            "--heartbeat",
            "--every",
            "1d",
            "--slug",
            "backup",
        ],
    );
    add(
        &data,
        &["add", "shop", "cron", "--heartbeat", "--every", "1h"],
    );
    let parts = json!({"schedule": "every 1d", "slug": "backup"});
    let backup = idle(1, "backup", "heartbeat", None, 86_400, None);
    assert_eq!(one(&data, 1, NOW), with(backup, parts));
    let parts = json!({"schedule": "every 1h", "slug": null});
    let hourly = idle(2, "cron", "heartbeat", None, 3_600, None);
    assert_eq!(one(&data, 2, NOW), with(hourly, parts));
    sql(
        &data,
        "UPDATE monitors SET every_s=0,cron='0 * * * *',zone='Nowhere/Atlantis' WHERE id=2",
    );
    assert_eq!(one(&data, 2, NOW)["schedule"], "invalid stored schedule");
}

#[test]
fn tcp_and_dns_monitors_show_the_fields_of_their_kind() {
    let data = fixture("shown-tcp-dns");
    add(
        &data,
        &["add", "shop", "db", "--tcp", "db.example:5432", "--tls"],
    );
    add(
        &data,
        &["add", "shop", "redis", "--tcp", "[2001:db8::1]:6379"],
    );
    add(
        &data,
        &[
            "add",
            "shop",
            "spf",
            "--dns",
            "Example.com.",
            "--type",
            "txt",
            "--expect",
            "v=spf1 -all",
            "--resolver",
            "9.9.9.9",
        ],
    );
    add(&data, &["add", "shop", "a", "--dns", "example.com"]);
    let tcp = |id, name, target: &str, host: &str, port, tls| {
        let base = idle(id, name, "tcp", Some(target), 60, Some(10));
        with(base, json!({"host": host, "port": port, "tls": tls}))
    };
    assert_eq!(
        one(&data, 1, NOW),
        tcp(1, "db", "db.example:5432", "db.example", 5432, true)
    );
    let v6 = "[2001:db8::1]:6379";
    assert_eq!(
        one(&data, 2, NOW),
        tcp(2, "redis", v6, "2001:db8::1", 6379, false)
    );
    let spf = json!({
        "dns_name": "example.com", "type": "TXT", "expect": ["v=spf1 -all"],
        "resolver": "9.9.9.9:53",
    });
    let base = idle(3, "spf", "dns", Some("example.com TXT"), 60, Some(10));
    assert_eq!(one(&data, 3, NOW), with(base, spf));
    let a = json!({"dns_name": "example.com", "type": "A", "expect": [], "resolver": null});
    let base = idle(4, "a", "dns", Some("example.com A"), 60, Some(10));
    assert_eq!(one(&data, 4, NOW), with(base, a));
}

#[test]
fn a_row_davy_cannot_read_says_why_and_still_shows_the_rest() {
    let data = fixture("shown-unreadable");
    add(
        &data,
        &["add", "shop", "API", "--url", "https://shop.example/"],
    );
    add(&data, &["add", "shop", "db", "--tcp", "db.example:5432"]);
    add(&data, &["add", "shop", "a", "--dns", "example.com"]);
    add(
        &data,
        &["add", "shop", "odd", "--url", "https://shop.example/"],
    );
    sql(
        &data,
        "UPDATE monitors SET headers='not json' WHERE id=1;
         UPDATE monitors SET port=0 WHERE id=2;
         UPDATE monitors SET dns_type='BOGUS' WHERE id=3;
         UPDATE monitors SET kind='smtp' WHERE id=4;",
    );
    let shown = read(&data, Pick::default(), NOW);
    let why: Vec<&str> = shown
        .iter()
        .map(|m| m["unreadable"].as_str().unwrap())
        .collect();
    assert_eq!(
        why,
        [
            "HTTP monitor 1: the column headers holds no valid value",
            "TCP monitor 2: the column port holds no valid value",
            "DNS monitor 3: the column dns_type holds no valid value",
            "monitor 4: the column kind holds no valid value",
        ]
    );
    assert_eq!(shown[1]["name"], "db");
    assert_eq!(shown[3]["kind"], Value::Null);
    for m in &shown {
        assert_eq!(m["target"], Value::Null, "{m}");
        assert!(m.get("method").is_none() && m.get("host").is_none(), "{m}");
    }
}

/// Stores a certificate on monitor `id`: valid `from` to `to`, served by
/// `db.example:443`, warning `secs` ahead.
fn certificate(data: &Path, id: i64, secs: Option<i64>, from: &str, to: i64) {
    let c = open(data);
    let set = "UPDATE monitors SET tls_expiry_s=?2,tls_host='db.example:443',tls_valid_from=?3,tls_not_after=?4 WHERE id=?1";
    c.execute(set, rusqlite::params![id, secs, ms(from), to])
        .unwrap();
}

#[test]
fn a_certificate_shows_its_expiry_days_left_and_warning_point() {
    let data = fixture("shown-certificate");
    for name in ["a", "b", "c", "d"] {
        add(
            &data,
            &["add", "shop", name, "--url", "https://shop.example/"],
        );
    }
    let to = ms("2027-03-01T00:00:00Z");
    certificate(&data, 1, Some(14 * 86_400), "2026-12-01T00:00:00Z", to);
    certificate(&data, 2, None, "2026-12-01T00:00:00Z", to);
    certificate(
        &data,
        3,
        Some(14 * 86_400),
        "2026-12-01T00:00:00Z",
        super::cert::NO_EXPIRY,
    );
    let shown = read(&data, Pick::default(), NOW);
    let cert = |host, expires: Value, days: Value, warns: Value, never| {
        json!({"host": host, "expires_at": expires, "days_left": days, "warns_at": warns,
               "never_expires": never})
    };
    let expires = json!("2027-03-01T00:00:00Z");
    assert_eq!(
        shown[0]["certificate"],
        cert(
            "db.example:443",
            expires.clone(),
            json!(79),
            json!("2027-02-15T00:00:00Z"),
            false
        )
    );
    assert_eq!(
        shown[1]["certificate"],
        cert("db.example:443", expires, json!(79), Value::Null, false)
    );
    let never = cert(
        "db.example:443",
        Value::Null,
        Value::Null,
        Value::Null,
        true,
    );
    assert_eq!(shown[2]["certificate"], never);
    assert_eq!(shown[3]["certificate"], Value::Null);
}

#[test]
fn a_short_certificate_warns_at_a_quarter_of_its_lifetime_and_counts_days_down() {
    let data = fixture("shown-certificate-short");
    add(
        &data,
        &["add", "shop", "a", "--url", "https://shop.example/"],
    );
    let to = ms("2026-12-21T00:00:00Z");
    certificate(&data, 1, Some(14 * 86_400), "2026-12-13T00:00:00Z", to);
    let cert = one(&data, 1, NOW)["certificate"].clone();
    assert_eq!(cert["warns_at"], "2026-12-19T00:00:00Z");
    let days = |at| one(&data, 1, at)["certificate"]["days_left"].clone();
    assert_eq!(days("2026-12-20T23:59:59.999Z"), 0);
    assert_eq!(days("2026-12-21T00:00:00Z"), 0);
    assert_eq!(days("2026-12-21T00:00:00.001Z"), -1);
    assert_eq!(days("2026-12-19T00:00:00Z"), 2);
    certificate(
        &data,
        1,
        Some(14 * 86_400),
        "2026-12-13T00:00:00Z",
        to + DAY_MS,
    );
    assert_eq!(days("2026-12-19T00:00:00Z"), 3);
}

#[test]
fn a_domain_shows_its_registration_and_warning_point() {
    let data = fixture("shown-domain");
    for name in ["a", "b", "c", "d"] {
        let url = format!("https://{name}.example/");
        let domain = format!("{name}.example");
        let mut args = vec!["add", "shop", name, "--url", &url, "--domain", &domain];
        if name == "b" {
            args.extend(["--domain-expiry", "off"]);
        }
        add(&data, &args);
    }
    add(&data, &["add", "shop", "e", "--url", "https://e.example/"]);
    let expires = ms("2027-01-31T00:00:00Z");
    let c = open(&data);
    let set =
        "UPDATE rdap_domains SET state='ok',expires_at=?1 WHERE name IN ('a.example','b.example')";
    c.execute(set, [expires]).unwrap();
    c.execute_batch(
        "UPDATE rdap_domains SET state='failed',error='the registry answered 503' WHERE name='d.example'",
    )
    .unwrap();
    let shown = read(&data, Pick::default(), NOW);
    let domain = |name, state, expires: Value, days: Value, warns: Value, error: Value| {
        json!({"name": name, "state": state, "expires_at": expires, "days_left": days,
               "warns_at": warns, "error": error})
    };
    let at = json!("2027-01-31T00:00:00Z");
    let null = Value::Null;
    assert_eq!(
        shown[0]["domain"],
        domain(
            "a.example",
            "ok",
            at.clone(),
            json!(50),
            json!("2027-01-01T00:00:00Z"),
            null.clone()
        )
    );
    assert_eq!(
        shown[1]["domain"],
        domain("b.example", "ok", at, json!(50), null.clone(), null.clone())
    );
    assert_eq!(
        shown[2]["domain"],
        domain(
            "c.example",
            "pending",
            null.clone(),
            null.clone(),
            null.clone(),
            null.clone()
        )
    );
    let failed = domain(
        "d.example",
        "failed",
        null.clone(),
        null.clone(),
        null.clone(),
        json!("the registry answered 503"),
    );
    assert_eq!(shown[3]["domain"], failed);
    assert_eq!(shown[4]["domain"], null);
}

#[test]
fn the_open_incident_shows_the_window_that_holds_its_alert() {
    let data = fixture("shown-incident");
    add(
        &data,
        &["add", "shop", "API", "--url", "https://shop.example/"],
    );
    add(
        &data,
        &["add", "shop", "Web", "--url", "https://shop.example/"],
    );
    let c = open(&data);
    down(&c, 1, "2026-12-11T10:00:00Z");
    down(&c, 2, "2026-12-11T09:00:00Z");
    up(&c, 2, "2026-12-11T09:30:00Z");
    let held = "UPDATE incidents SET held_by=7,held_until=?1 WHERE monitor_id=1";
    c.execute(held, [ms("2026-12-11T11:00:00Z")]).unwrap();
    let shown = read(&data, Pick::default(), NOW);
    let incident = &shown[0]["incident"];
    assert_eq!(incident["started_at"], "2026-12-11T10:00:00Z");
    assert_eq!(incident["held_by"], 7);
    assert_eq!(incident["held_until"], "2026-12-11T11:00:00Z");
    assert!(
        incident["reason"].as_str().unwrap().contains("503"),
        "{incident}"
    );
    assert!(incident["id"].as_i64().unwrap() > 0, "{incident}");
    assert_eq!(shown[0]["state"], "down");
    assert_eq!(shown[1]["incident"], Value::Null);
    assert_eq!(shown[1]["state"], "up");
    c.execute_batch("UPDATE incidents SET held_by=NULL,held_until=NULL")
        .unwrap();
    let incident = &read(&data, Pick::default(), NOW)[0]["incident"];
    assert_eq!(
        (&incident["held_by"], &incident["held_until"]),
        (&Value::Null, &Value::Null)
    );
}

#[test]
fn checks_come_newest_first_and_the_last_one_always_shows() {
    let data = fixture("shown-checks");
    add(
        &data,
        &["add", "shop", "API", "--url", "https://shop.example/"],
    );
    add(
        &data,
        &["add", "shop", "Web", "--url", "https://shop.example/"],
    );
    let c = open(&data);
    up(&c, 1, "2026-12-11T10:00:00Z");
    down(&c, 1, "2026-12-11T10:05:00Z");
    up(&c, 1, "2026-12-11T10:10:00Z");
    let at = |m: &Value| m["at"].as_str().unwrap().to_owned();
    let pick = |checks| Pick {
        monitor: Some(1),
        checks,
        ..Pick::default()
    };
    let shown = read(&data, pick(Some(3)), NOW).remove(0);
    let checks = shown["checks"].as_array().unwrap();
    let ats: Vec<String> = checks.iter().map(at).collect();
    assert_eq!(
        ats,
        [
            "2026-12-11T10:10:00Z",
            "2026-12-11T10:05:00Z",
            "2026-12-11T10:04:00Z"
        ]
    );
    assert_eq!(
        checks[1],
        json!({"at": "2026-12-11T10:05:00Z", "ok": false, "status": 503, "ms": 40,
               "reason": checks[1]["reason"]})
    );
    assert!(checks[1]["reason"].as_str().unwrap().contains("503"));
    assert_eq!(checks[0]["reason"], Value::Null);
    assert_eq!(shown["last_check"], checks[0]);
    assert_eq!(
        read(&data, pick(Some(10)), NOW)[0]["checks"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(read(&data, pick(Some(0)), NOW)[0]["checks"], json!([]));
    assert!(read(&data, pick(None), NOW)[0].get("checks").is_none());
    let web = &read(&data, Pick::default(), NOW)[1];
    assert_eq!(
        (&web["last_check"], web.get("checks")),
        (&Value::Null, None)
    );
}

#[test]
fn checks_stop_at_the_most_a_monitor_shows() {
    let data = fixture("shown-checks-max");
    add(
        &data,
        &["add", "shop", "API", "--url", "https://shop.example/"],
    );
    let c = open(&data);
    let insert = "INSERT INTO checks(monitor_id,at,ok) VALUES(1,?1,1)";
    for at in 0..=i64::try_from(MAX_CHECKS).unwrap() {
        c.execute(insert, [at]).unwrap();
    }
    let pick = Pick {
        monitor: Some(1),
        checks: Some(MAX_CHECKS + 5),
        ..Pick::default()
    };
    let checks = read(&data, pick, NOW)[0]["checks"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(checks, MAX_CHECKS);
}

/// Adds window `w` at [`NOW`] and gives its id.
fn window(c: &Connection, w: &NewWindow) -> i64 {
    maintenance_store::add(c, ms(NOW), w).unwrap().unwrap()
}

#[test]
fn a_monitor_shows_the_windows_that_cover_it_through_its_project_or_its_id() {
    let data = fixture("shown-windows");
    let c = open(&data);
    crate::store::create_project(&c, "blog").unwrap();
    add(
        &data,
        &["add", "shop", "API", "--url", "https://shop.example/"],
    );
    add(
        &data,
        &["add", "shop", "Web", "--url", "https://shop.example/"],
    );
    add(
        &data,
        &["add", "blog", "Blog", "--url", "https://blog.example/"],
    );
    let now = once(
        Scope::Project(1),
        "2026-12-11T10:00:00Z",
        "2026-12-11T11:00:00Z",
    );
    let later = once(
        Scope::Monitors(vec![2]),
        "2026-12-12T10:00:00Z",
        "2026-12-12T11:00:00Z",
    );
    let tonight = once(
        Scope::Project(1),
        "2026-12-12T20:00:00Z",
        "2026-12-12T21:00:00Z",
    );
    let (shop, web) = (window(&c, &now), window(&c, &later));
    let again = window(&c, &tonight);
    let shown = read(&data, Pick::default(), NOW);
    assert_eq!(shown[0]["windows"], json!([shop, again]));
    assert_eq!(shown[1]["windows"], json!([shop, web, again]));
    assert_eq!(shown[2]["windows"], json!([]));
    let mut c = open(&data);
    let tx = c.transaction().unwrap();
    let all = shown::read(&tx, Pick::default(), ms(NOW)).unwrap();
    assert_eq!(
        all.windows.iter().map(|w| w.id).collect::<Vec<_>>(),
        [shop, web, again]
    );
}

#[test]
fn the_pick_names_a_project_or_a_monitor_and_a_removed_project_is_left_out() {
    let data = fixture("shown-pick");
    let c = open(&data);
    crate::store::create_project(&c, "blog").unwrap();
    add(
        &data,
        &["add", "shop", "API", "--url", "https://shop.example/"],
    );
    add(
        &data,
        &["add", "blog", "Blog", "--url", "https://blog.example/"],
    );
    add(
        &data,
        &["add", "shop", "Web", "--url", "https://shop.example/"],
    );
    let ids = |pick| -> Vec<i64> {
        read(&data, pick, NOW)
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect()
    };
    let project = |p| Pick {
        project: Some(p),
        ..Pick::default()
    };
    assert_eq!(ids(Pick::default()), [1, 2, 3]);
    assert_eq!(ids(project(1)), [1, 3]);
    assert_eq!(ids(project(2)), [2]);
    let both = Pick {
        project: Some(1),
        monitor: Some(2),
        ..Pick::default()
    };
    assert_eq!(ids(both), Vec::<i64>::new());
    assert_eq!(read(&data, project(2), NOW)[0]["project"], "blog");
    c.execute_batch("INSERT INTO removed_projects(id, slug, removed_at) VALUES (2, 'blog', 5)")
        .unwrap();
    assert_eq!(ids(Pick::default()), [1, 3]);
    let blog = Pick {
        monitor: Some(2),
        ..Pick::default()
    };
    assert_eq!(ids(blog), Vec::<i64>::new());
}
