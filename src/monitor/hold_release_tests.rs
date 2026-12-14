//! Releasing held alerts in the sweep: the room in each channel, a hold
//! that ends further ahead than any can, a project being removed, and the
//! incidents a check-in, a heartbeat or a status page sees, at literal
//! times.

use super::checkin_store_tests::{memory, ms, send};
use super::hold_tests::{down, held, night, released, sent, shop, sweep, types, up};
use super::maintenance_store_tests::{HOUR, every, monitor, number, rows};
use super::{CheckUrl, NewMonitor, Target, store};
use crate::alert::{self, Destination};
use rusqlite::Connection;
use std::time::Duration;

/// Adds a webhook channel for `project`, or for every project when `None`.
fn hook(c: &Connection, project: Option<i64>) {
    let url = Destination::Webhook(CheckUrl::parse("https://hooks.example/all").unwrap());
    alert::store::add(c, project, &url, false, 0).unwrap();
}

/// Stores `n` incidents of `monitor` held by window 1 until 1000.
fn held_many(c: &Connection, monitor: i64, n: i64) {
    c.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{n})
         INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until)
         SELECT {monitor},i,'HTTP 503',1,1000 FROM n"
    ))
    .unwrap();
}

/// Per channel: its id, the `monitor.down` rows it holds, the distinct
/// incidents they name and its `dropped`.
fn outbox(c: &Connection) -> Vec<String> {
    rows(
        c,
        "SELECT ch.id||' '||count(n.id)||' '||count(DISTINCT json_extract(n.payload,'$.incident.id'))||' '||ch.dropped
         FROM channels ch LEFT JOIN notifications n ON n.channel_id=ch.id GROUP BY ch.id ORDER BY ch.id",
    )
}

fn still_held(c: &Connection) -> i64 {
    number(
        c,
        "SELECT count(*) FROM incidents WHERE held_until IS NOT NULL",
    )
}

/// Marks every queued row sent, as the notifier would.
fn delivered(c: &Connection) {
    c.execute("UPDATE notifications SET sent_at=1", []).unwrap();
}

#[test]
fn a_release_larger_than_a_channel_s_room_waits_for_the_next_sweep_rather_than_drop() {
    let (c, api) = shop();
    hook(&c, None);
    held_many(&c, api, 150);
    store::sweep(&c, 5_000).unwrap();
    assert_eq!(outbox(&c), ["1 100 100 0", "2 100 100 0"]);
    assert_eq!(still_held(&c), 50);
    store::sweep(&c, 15_000).unwrap();
    assert_eq!(still_held(&c), 50);
    delivered(&c);
    store::sweep(&c, 25_000).unwrap();
    assert_eq!(outbox(&c), ["1 150 150 0", "2 150 150 0"]);
    assert_eq!(still_held(&c), 0);
}

#[test]
fn two_projects_released_together_share_the_room_of_a_channel_of_all_projects() {
    let c = memory();
    crate::store::create_project(&c, "blog").unwrap();
    hook(&c, None);
    held_many(&c, monitor(&c, 1, "API"), 60);
    held_many(&c, monitor(&c, 2, "Blog"), 60);
    store::sweep(&c, 5_000).unwrap();
    assert_eq!(outbox(&c), ["1 100 100 0"]);
    assert_eq!(still_held(&c), 20);
    delivered(&c);
    store::sweep(&c, 15_000).unwrap();
    assert_eq!(outbox(&c), ["1 120 120 0"]);
    assert_eq!(still_held(&c), 0);
}

#[test]
fn a_hold_set_while_the_clock_ran_decades_ahead_is_released_at_the_next_sweep() {
    let (c, api) = shop();
    super::hold_tests::window(
        &c,
        &every(
            super::maintenance::Scope::Project(1),
            "0 2 * * *",
            "UTC",
            HOUR,
        ),
    );
    down(&c, api, "2056-12-13T02:10:00Z");
    assert_eq!(held(&c), (Some(1), Some(ms("2056-12-13T03:00:00Z"))));
    sweep(&c, "2026-12-13T05:00:00Z");
    let down = released(1, "2026-12-13T05:00:00Z", 1, "2056-12-13T02:10:00Z");
    assert_eq!(sent(&c), [down]);
}

#[test]
fn a_hold_up_to_8_days_ahead_of_the_sweep_waits_and_one_beyond_is_released() {
    let (c, api) = shop();
    let eight_days = 8 * 24 * 3_600_000;
    c.execute(
        "INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until)
         VALUES (?1,0,'HTTP 503',1,?2),(?1,0,'HTTP 503',1,?2+1)",
        [api, 5_000 + eight_days],
    )
    .unwrap();
    store::sweep(&c, 5_000).unwrap();
    assert_eq!(
        rows(&c, "SELECT id||'' FROM incidents WHERE held_until IS NULL"),
        ["2"]
    );
}

#[test]
fn a_resolved_incident_is_never_released() {
    let (c, api) = shop();
    c.execute(
        "INSERT INTO incidents(monitor_id,started_at,resolved_at,reason,held_by,held_until)
         VALUES (?1,0,10,'HTTP 503',1,20)",
        [api],
    )
    .unwrap();
    store::sweep(&c, 5_000).unwrap();
    assert_eq!(types(&c), Vec::<String>::new());
}

#[test]
fn a_held_alert_of_a_project_being_removed_goes_nowhere() {
    let (c, api) = shop();
    hook(&c, None);
    night(&c);
    down(&c, api, "2026-12-13T02:10:00Z");
    c.execute(
        "INSERT INTO removed_projects(id,slug,removed_at) VALUES (1,'shop',?1)",
        [ms("2026-12-13T03:00:00Z")],
    )
    .unwrap();
    sweep(&c, "2026-12-13T04:00:00Z");
    assert_eq!(types(&c), Vec::<String>::new());
    assert_eq!(held(&c), (Some(1), None));
}

#[test]
fn a_held_alert_of_a_monitor_made_by_check_ins_is_released_through_the_digest_lane() {
    let (c, _) = shop();
    night(&c);
    let config = r#","monitor_config":{"schedule":{"type":"crontab","value":"0 * * * *"},"checkin_margin":2}"#;
    send(&c, "2026-12-13T01:00:35Z", "report", "ok", config);
    sweep(&c, "2026-12-13T02:02:01Z");
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T04:00:00Z"))));
    assert_eq!(types(&c), Vec::<String>::new());
    sweep(&c, "2026-12-13T04:00:00Z");
    assert_eq!(types(&c), ["monitor.digest"]);
    assert!(sent(&c)[0].contains(r#""held_by":1"#), "{:?}", sent(&c));
}

#[test]
fn a_full_operator_class_does_not_hold_back_the_release_of_a_monitor_made_by_check_ins() {
    let (c, _) = shop();
    night(&c);
    let config = r#","monitor_config":{"schedule":{"type":"crontab","value":"0 * * * *"},"checkin_margin":2}"#;
    send(&c, "2026-12-13T01:00:35Z", "report", "ok", config);
    sweep(&c, "2026-12-13T02:02:01Z");
    c.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO notifications(channel_id,type,payload,created_at,next_at)
         SELECT 1,'monitor.down','',0,0 FROM n",
    )
    .unwrap();
    sweep(&c, "2026-12-13T04:00:00Z");
    assert_eq!(held(&c), (Some(1), None));
    assert_eq!(
        number(
            &c,
            "SELECT count(*) FROM notifications WHERE type='monitor.digest'"
        ),
        1
    );
}

#[test]
fn a_heartbeat_late_inside_a_window_is_held_until_its_end() {
    let (c, _) = shop();
    night(&c);
    let target = Target::Heartbeat {
        grace: Duration::from_mins(5),
        slug: None,
    };
    let m = NewMonitor::new("Backup", target, None).unwrap();
    let backup = store::add(&c, 1, &m, 0).unwrap().id;
    store::ping(&c, backup, ms("2026-12-13T01:00:00Z"), false).unwrap();
    sweep(&c, "2026-12-13T02:05:01Z");
    assert_eq!(held(&c), (Some(1), Some(ms("2026-12-13T04:00:00Z"))));
    sweep(&c, "2026-12-13T04:00:00Z");
    assert_eq!(
        sent(&c),
        [format!(
            r#"{{"id":1,"type":"monitor.down","project":"shop","at":"2026-12-13T04:00:00Z","monitor":{{"id":{backup},"name":"Backup"}},"incident":{{"id":1,"reason":"no ping in time","held_by":1,"started_at":"2026-12-13T02:05:01Z"}}}}"#
        )]
    );
}

#[test]
fn a_held_open_and_a_quiet_close_still_move_the_status_page() {
    let (c, api) = shop();
    c.execute_batch(&format!(
        "INSERT INTO status_pages(id,slug,title,feed_tag,created_at,changed_at) VALUES (1,'acme','Acme','acme.com,2026-12-07',0,0);
         INSERT INTO status_components(id,page_id,monitor_id,name,position,history_from,created_at) VALUES (1,1,{api},'API',0,0,0);"
    ))
    .unwrap();
    night(&c);
    let changed = |c: &Connection| number(c, "SELECT changed_at FROM status_pages");
    down(&c, api, "2026-12-13T02:10:00Z");
    assert_eq!(changed(&c), ms("2026-12-13T02:10:00Z"));
    up(&c, api, "2026-12-13T03:00:00Z");
    assert_eq!(changed(&c), ms("2026-12-13T03:00:00Z"));
    assert_eq!(types(&c), Vec::<String>::new());
}
