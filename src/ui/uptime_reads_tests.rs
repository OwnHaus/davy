//! What the Uptime routes read with `--unstable-uptime` and without it:
//! rows byte for byte without the flag, a hold that ended, a read of the
//! `monitors` tool that fails, a detail that reads only its own monitor,
//! and the windows of a project being removed.

use super::uptime_kinds::{get, kinds, site, tool};
use super::{Ui, request};
use crate::{
    monitor::{
        maintenance::{Scope, When},
        maintenance_store::{self, NewWindow},
        shown::{self, Pick},
    },
    time,
};
use axum::body::{Body, to_bytes};
use serde_json::{Value, json};
use tower::ServiceExt;

/// The body of `GET uri` as the server wrote it.
async fn raw(s: &Ui, uri: &str, cookie: &str) -> String {
    let req = request("GET", uri, &[("cookie", cookie)]);
    let reply = s
        .app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(reply.status(), 200, "{uri}");
    let bytes = to_bytes(reply.into_body(), 1 << 20).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A row as a server without the flag writes it, with hours that hold no
/// check, the last of them down when an incident is open.
fn row(fields: &str, open: bool) -> String {
    let hour = |down: bool| format!(r#"{{"checks":0,"failed":0,"ms":null,"down":{down}}}"#);
    let mut hours = vec![hour(false); crate::issues::HOURS];
    if let Some(last) = hours.last_mut() {
        *last = hour(open);
    }
    let hours = hours.join(",");
    format!(r#"{{{fields},"hourly":[{hours}]}}"#)
}

#[tokio::test]
async fn without_the_flag_every_kind_of_row_is_written_byte_for_byte_as_before() {
    let (s, data, cookie) = site(false);
    let now = time::now_ms();
    kinds(&data, &s, now);
    // Opened now, so only the last hour is down.
    let opened_at = "UPDATE incidents SET started_at=?1 WHERE monitor_id=3";
    s.db.execute(opened_at, [now]).unwrap();
    let checked = time::rfc3339_ms(now - 30_000);
    let opened = time::rfc3339_ms(now);
    let backup = row(
        r#""id":2,"project":"shop","name":"backup","kind":"heartbeat","url":null,"state":"pending","every_s":3600,"schedule":"every 1h","slug":null,"last_heard":null,"open_since":null"#,
        false,
    );
    let db = row(
        &format!(
            r#""id":3,"project":"shop","name":"db","kind":"tcp","url":null,"state":"pending","every_s":60,"schedule":null,"slug":null,"last_heard":"{checked}","open_since":"{opened}""#
        ),
        true,
    );
    let resolve = row(
        r#""id":4,"project":"shop","name":"resolve","kind":"dns","url":null,"state":"pending","every_s":60,"schedule":null,"slug":null,"last_heard":null,"open_since":null"#,
        false,
    );
    let web = row(
        r#""id":1,"project":"shop","name":"web","kind":"http","url":"https://shop.example/health","state":"pending","every_s":60,"schedule":null,"slug":null,"last_heard":null,"open_since":null"#,
        false,
    );
    let list = raw(&s, "/ui/api/monitors", &cookie).await;
    let from: Value = serde_json::from_str(&list).unwrap();
    let from = from["hours_from"].as_str().unwrap();
    assert_eq!(
        list,
        format!(r#"{{"monitors":[{backup},{db},{resolve},{web}],"hours_from":"{from}"}}"#)
    );
    for (id, row) in [(2, &backup), (3, &db), (4, &resolve)] {
        let one = raw(&s, &format!("/ui/api/monitors/{id}"), &cookie).await;
        let prefix = format!(r#"{{"monitor":{row},"hours_from":"{from}","#);
        assert!(one.starts_with(&prefix), "{one}");
    }
}

#[tokio::test]
async fn with_the_flag_the_list_says_so_and_a_dns_row_is_the_tool_s() {
    let (s, data, cookie) = site(true);
    let now = time::now_ms();
    kinds(&data, &s, now);
    s.db.execute(
        "UPDATE monitors SET last_check_at=?1 WHERE id=4",
        [now - 20_000],
    )
    .unwrap();
    let list = get(&s, "/ui/api/monitors", &cookie).await;
    assert_eq!(list.body["uptime"], true);
    let (tool, _) = tool(&data, now);
    let resolve = &list.body["monitors"][2];
    assert_eq!(resolve["kind"], "dns");
    assert_eq!(resolve["last_heard"], time::rfc3339_ms(now - 20_000));
    let one = get(&s, "/ui/api/monitors/4", &cookie).await;
    assert_eq!(one.status, 200);
    assert_eq!(one.body["monitor"]["kind"], "dns");
    assert_eq!(
        one.body["monitor"]["last_heard"],
        time::rfc3339_ms(now - 20_000)
    );
    assert_eq!(one.body["monitor"]["tool"], tool[3]);
    assert_eq!(
        (
            &tool[3]["dns_name"],
            &tool[3]["expect"],
            &tool[3]["resolver"]
        ),
        (&json!("shop.example"), &json!([]), &Value::Null)
    );
}

/// Opens an incident of `monitor` held by `window` until `until`, `None`
/// for a hold released when its alert went out.
fn held(s: &Ui, monitor: i64, window: i64, until: Option<i64>, now: i64) {
    s.db.execute(
        "INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until) VALUES (?1,?2,'timeout',?3,?4)",
        rusqlite::params![monitor, now - 120_000, window, until],
    )
    .unwrap();
}

#[tokio::test]
async fn a_hold_that_ended_names_its_window_without_a_time() {
    let (s, data, cookie) = site(true);
    let now = time::now_ms();
    let window = kinds(&data, &s, now);
    held(&s, 2, window, None, now);
    held(&s, 4, window, Some(now), now);
    held(&s, 1, window, Some(now + 1), now);
    let (tool, windows) = tool(&data, now);
    let incident = |i: usize| {
        (
            &tool[i]["incident"]["held_by"],
            &tool[i]["incident"]["held_until"],
        )
    };
    assert_eq!(incident(1), (&json!(window), &Value::Null), "released");
    assert_eq!(incident(3), (&json!(window), &Value::Null), "ended at now");
    let until = json!(time::rfc3339_ms(now + 1));
    assert_eq!(incident(0), (&json!(window), &until), "still held");
    // The windows count only the holds that still keep an alert back.
    let holds: Vec<i64> = serde_json::from_value(windows[0]["holds"].clone()).unwrap();
    assert!(!holds.is_empty() && holds.len() == 2, "{holds:?}");
    let list = get(&s, "/ui/api/monitors", &cookie).await;
    let backup = &list.body["monitors"][0];
    assert_eq!(backup["name"], "backup");
    assert_eq!(backup["tool"]["incident"]["held_by"], window);
    assert_eq!(backup["tool"]["incident"]["held_until"], Value::Null);
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn a_failed_read_of_the_tool_leaves_the_rows_and_a_detail_reads_only_its_monitor() {
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::unlimited(4096);
    let _installed = crate::self_report::install(&sink);
    let (s, data, cookie) = site(true);
    let now = time::now_ms();
    kinds(&data, &s, now);
    // A check whose `ok` is no number fails the read of monitor 2.
    s.db.execute(
        "INSERT INTO checks(monitor_id,at,ok,status,ms) VALUES (2,?1,'bad',200,10)",
        [now - 1000],
    )
    .unwrap();
    let mut c = crate::store::open(&data).unwrap();
    let tx = c.transaction().unwrap();
    assert!(shown::read(&tx, Pick::default(), now).is_err());
    drop(tx);
    let list = get(&s, "/ui/api/monitors", &cookie).await;
    assert_eq!(list.status, 200, "{}", list.body);
    assert_eq!(list.body["uptime"], true);
    let rows = list.body["monitors"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r.get("tool").is_none()), "{rows:?}");
    let reported: Vec<String> = lines
        .try_iter()
        .filter(|l| l.component == "ui" && l.message.contains("the monitors tool"))
        .map(|l| l.message)
        .collect();
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert!(
        reported[0].starts_with("the monitors could not be read as the monitors tool shows them: "),
        "{reported:?}"
    );
    let one = get(&s, "/ui/api/monitors/1", &cookie).await;
    assert_eq!(one.status, 200);
    assert_eq!(one.body["monitor"]["tool"]["id"], 1, "{}", one.body);
    let pick = Pick {
        monitor: Some(1),
        ..Pick::default()
    };
    let tx = c.transaction().unwrap();
    let alone = shown::read(&tx, pick, now).unwrap();
    assert_eq!(
        one.body["monitor"]["tool"],
        serde_json::to_value(&alone.monitors[0]).unwrap()
    );
}

#[tokio::test]
async fn the_windows_of_a_project_being_removed_are_not_listed() {
    let (s, data, cookie) = site(true);
    let now = time::now_ms();
    let kept = kinds(&data, &s, now);
    let old = crate::store::create_project(&s.db, "old").unwrap().0;
    let window = |scope| NewWindow {
        scope,
        when: When::Once {
            from: now + 3_600_000,
            until: now + 7_200_000,
        },
        note: None,
    };
    let shop = maintenance_store::add(&s.db, now, &window(Scope::Project(1)))
        .unwrap()
        .unwrap();
    let gone = maintenance_store::add(&s.db, now, &window(Scope::Project(old)))
        .unwrap()
        .unwrap();
    s.db.execute(
        "INSERT INTO removed_projects(id,slug,removed_at) VALUES (?1,'old',?2)",
        [old, now],
    )
    .unwrap();
    let m = get(&s, "/ui/api/maintenance", &cookie).await;
    assert_eq!(m.status, 200, "{}", m.body);
    let ids: Vec<i64> = m.body["windows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [kept, shop], "not {gone}");
    let list = get(&s, "/ui/api/monitors", &cookie).await;
    assert_eq!(list.body["monitors"][0]["tool"]["windows"], json!([shop]));
}
