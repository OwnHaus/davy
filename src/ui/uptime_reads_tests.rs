//! What the Uptime routes read: a DNS row, a hold that ended, a read of
//! the `monitors` tool that fails, a detail that reads only its own
//! monitor, and the windows of a project being removed.

use super::Ui;
use super::uptime_kinds::{get, kinds, site, tool};
use crate::{
    monitor::{
        maintenance::{Scope, When},
        maintenance_store::{self, NewWindow},
        shown::{self, Pick},
    },
    time,
};
use serde_json::{Value, json};

#[tokio::test]
async fn a_dns_row_is_the_tool_s() {
    let (s, data, cookie) = site();
    let now = time::now_ms();
    kinds(&data, &s, now);
    s.db.execute(
        "UPDATE monitors SET last_check_at=?1 WHERE id=4",
        [now - 20_000],
    )
    .unwrap();
    let list = get(&s, "/ui/api/monitors", &cookie).await;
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
    let (s, data, cookie) = site();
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
    let (s, data, cookie) = site();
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
    let (s, data, cookie) = site();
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
