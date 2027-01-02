//! What a project being removed refuses and stops at once.

use super::testing::{self, Server, cut};
use super::*;
use crate::{
    alert::{self, Notice},
    monitor::{self, HeartbeatToken},
    quota::{self, Crossed},
    store::Job,
    usage::{Count, Signal},
};

/// The rows of project `id` in each table a job of a client's or of a
/// counter adds to.
fn added(c: &Connection, id: i64) -> [i64; 6] {
    [
        "usage_daily",
        "drop_daily",
        "client_reports",
        "refused_requests",
        "quota_alerts",
        "events",
    ]
    .map(|t| {
        c.query_row(
            &format!("SELECT count(*) FROM {t} WHERE project_id=?1"),
            [id],
            |r| r.get(0),
        )
        .unwrap()
    })
}

/// A job of each kind that adds rows for `project`.
fn late(project: i64) -> [Job; 4] {
    let day: Date = "2026-12-01".parse().unwrap();
    let count = Count::new(1, 10);
    let drops = vec![(
        crate::drops::Key {
            day,
            rule: 7,
            live: false,
            project,
        },
        count,
    )];
    let alert = quota::Alert {
        day,
        project,
        signal: Signal::Errors,
        crossed: Crossed::Warn,
        used: 80,
        quota: 100,
        warn: 80,
        at: 1,
        resets_at: 2,
    };
    let entry = Entry::of(
        Who::Cli,
        "late",
        What {
            summary: "late".to_owned(),
            ..What::default()
        },
    );
    [
        Job::Usage(vec![crate::usage::Row {
            day,
            project,
            signal: Signal::Logs,
            count,
        }]),
        Job::LogDays(crate::logs::store::log_days::Flush {
            drops,
            ..Default::default()
        }),
        Job::Quota(quota::Flush {
            refused: vec![quota::Refusal {
                day,
                project,
                reason: quota::QUOTA,
                category: "error",
                quantity: 1,
            }],
            requests: vec![quota::Requests {
                day,
                project,
                reason: quota::QUOTA,
                quantity: 1,
            }],
            alerts: vec![alert],
        }),
        Job::Recorded {
            job: Box::new(testing::ingest(project, &["late"])),
            entry,
        },
    ]
}

#[test]
fn jobs_queued_before_the_removal_add_no_rows() {
    let s = Server::new("removal-late-jobs");
    s.remove("shop", true, None).unwrap();
    for project in [1, 2] {
        for job in late(project) {
            s.run(job);
        }
    }
    assert_eq!(added(&s.c, 1), [0, 0, 0, 0, 0, 0]);
    assert_eq!(added(&s.c, 2), [1, 1, 1, 1, 1, 1]);
    assert_eq!(
        s.number("SELECT count(*) FROM ledger WHERE action='late'"),
        1
    );
    // Nor once the project is gone, though `refused_requests` has no key
    // on `projects` to refuse them.
    cut(&s.c, 1);
    s.sweep();
    assert_eq!(s.number("SELECT count(*) FROM projects WHERE id=1"), 0);
    for job in late(1) {
        s.run(job);
    }
    assert_eq!(added(&s.c, 1), [0, 0, 0, 0, 0, 0]);
}

#[test]
fn a_removing_project_takes_no_new_monitor_channel_or_rule() {
    let s = Server::new("removal-refuses");
    s.remove("shop", true, None).unwrap();
    let removing = "project \"shop\" is being removed: a running davy serve finishes within minutes, a stopped one at its next start; run davy project remove shop to see what is left";
    assert_eq!(
        store::live_project(&s.c, "shop").unwrap(),
        Err(removing.to_owned())
    );
    assert_eq!(store::live_project(&s.c, "api").unwrap(), Ok(2));
    assert_eq!(
        store::live_project(&s.c, "nope").unwrap(),
        Err("unknown project \"nope\"".to_owned())
    );
    let change = crate::drops::AgentChange::Remove {
        project: "shop".to_owned(),
        rule: 1,
    };
    assert_eq!(
        crate::drops::apply(&s.c, &change).unwrap(),
        Err(removing.to_owned())
    );
    assert_eq!(
        store::create_project(&s.c, "shop").unwrap_err().to_string(),
        removing
    );
    assert_eq!(s.number("SELECT count(*) FROM projects"), 2);
}

#[test]
fn a_removing_projects_monitors_and_channels_stop_at_once() {
    let s = Server::new("removal-stops");
    let token = "0123456789abcdef0123456789abcdef";
    s.c.execute_batch(&format!(
        "INSERT INTO monitors(project_id, name, kind, every_s, state, created_at, heartbeat_token, due_at)
           VALUES (1, 'cron', 'heartbeat', 60, 'up', 1, '{token}', 1);
         INSERT INTO monitors(project_id, name, kind, url, expect, timeout_s, every_s, state, created_at)
           VALUES (1, 'site', 'http', 'https://example.com', 'status', 5, 60, 'pending', 1);
         INSERT INTO channels(project_id, kind, url, created_at, confirmed_at, feedback)
           VALUES (1, 'webhook', 'https://example.com/1', 1, 1, 1);
         INSERT INTO channels(project_id, kind, url, created_at, confirmed_at)
           VALUES (NULL, 'webhook', 'https://example.com/all', 1, 1);"
    ))
    .unwrap();
    // A notice waiting on its channel, one about it on the channel of all
    // projects, and one about project 2 there, which stays.
    let now = time::now_ms();
    alert::store::notify(&s.c, 1, &Notice::Test, now).unwrap();
    alert::store::notify(&s.c, 2, &Notice::Test, now).unwrap();
    let waiting = "SELECT count(*) FROM notifications WHERE sent_at IS NULL";
    assert_eq!(s.number(waiting), 3);
    let heartbeat = HeartbeatToken::parse(token).unwrap();
    assert_eq!(monitor::store::by_token(&s.c, &heartbeat).unwrap(), Some(1));

    s.remove("shop", true, None).unwrap();
    assert_eq!(s.number(waiting), 1);
    assert_eq!(monitor::store::by_token(&s.c, &heartbeat).unwrap(), None);
    assert!(!monitor::store::ping(&s.c, 1, now, false).unwrap());
    assert_eq!(monitor::store::due(&s.c, now).unwrap().len(), 0);
    monitor::store::sweep(&s.c, now).unwrap();
    assert_eq!(s.number("SELECT count(*) FROM checks"), 0);
    alert::store::notify(&s.c, 1, &Notice::Test, now).unwrap();
    assert_eq!(s.number(waiting), 1);
    assert_eq!(
        alert::store::test(&s.c, 1, now).unwrap(),
        Err("channel 1 belongs to a project being removed".to_owned())
    );
    // A turn of the sweep removes one monitor, and a sweep past its budget
    // gets one turn, so two sweeps remove both whatever the machine's load.
    s.sweep();
    s.sweep();
    assert_eq!(s.number("SELECT count(*) FROM monitors"), 0);
    assert_eq!(s.number("SELECT count(*) FROM channels"), 1);
}

#[test]
fn notices_queued_before_the_upgrade_go_by_the_project_they_name() {
    let s = Server::new("removal-old-notices");
    store::create_project(&s.c, "s&p").unwrap();
    s.c.execute_batch(
        "INSERT INTO channels(project_id, kind, url, created_at, confirmed_at) VALUES
           (NULL, 'webhook', 'https://example.com/all', 1, 1),
           (NULL, 'slack', 'https://hooks.slack.com/services/all', 1, 1),
           (NULL, 'email', 'ops@example.com', 1, 1);",
    )
    .unwrap();
    let now = time::now_ms();
    for project in [1, 2, 3] {
        alert::store::notify(&s.c, project, &Notice::Test, now).unwrap();
    }
    // Migration 32 gave the new column no value.
    s.c.execute("UPDATE notifications SET project_id=NULL", [])
        .unwrap();
    let waiting = "SELECT count(*) FROM notifications WHERE sent_at IS NULL";
    assert_eq!(s.number(waiting), 9);
    s.remove("shop", true, None).unwrap();
    assert_eq!(s.number(waiting), 6);
    assert_eq!(
        s.number("SELECT count(*) FROM notifications WHERE payload LIKE '%shop%'"),
        0
    );
    // It reads the waiting rows alone.
    let plan: String =
        s.c.query_row(
            &format!("EXPLAIN QUERY PLAN {UNSENT_BEFORE}"),
            ["", "", ""],
            |r| r.get(3),
        )
        .unwrap();
    assert_eq!(plan, "SCAN notifications USING INDEX notifications_pending");
    // Slack's text escapes `&`, which the match follows.
    s.remove("s&p", true, None).unwrap();
    assert_eq!(s.number(waiting), 3);
    assert_eq!(
        s.number("SELECT count(*) FROM notifications WHERE payload LIKE '%s&%'"),
        0
    );
}

#[test]
fn the_printed_state_is_removing_until_the_logs_are_cut() {
    let s = Server::new("removal-logs-left");
    s.c.execute(
        "INSERT INTO log_days(day, project_id, records, bytes) VALUES ('2026-12-01', 1, 2, 100)",
        [],
    )
    .unwrap();
    s.remove("shop", true, None).unwrap();
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removing");
    assert_eq!(shown["left"]["rows"], serde_json::json!({"log_days": 1}));
    assert_eq!(
        shown["left"]["hot"],
        serde_json::json!({"records": 2, "bytes": 100})
    );
    // The counted logs are cut, but a log it did not count may be left
    // until a full pass on a later day.
    s.c.execute("UPDATE log_days SET cut=1", []).unwrap();
    testing::pass(&s.c, time::day_of(time::now_ns()));
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removing");
    assert_eq!(shown["left"]["logs_cut"], false);
    cut(&s.c, 1);
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(
        shown,
        serde_json::json!({"id": 1, "project": "shop", "state": "removed"})
    );
}

#[test]
fn a_removed_project_is_forgotten_only_after_a_full_log_and_trace_pass() {
    let s = Server::new("removal-both-passes");
    // A server stored spans here, so the state shows the trace cut.
    std::fs::create_dir_all(crate::traces::store::dir(&s.root)).unwrap();
    s.remove("shop", true, None).unwrap();
    s.sweep();
    let tomorrow = time::day_of(time::now_ns()).tomorrow().unwrap();
    testing::log_pass(&s.c, tomorrow);
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removing");
    assert_eq!(
        (&shown["left"]["logs_cut"], &shown["left"]["traces_cut"]),
        (&serde_json::json!(true), &serde_json::json!(false))
    );
    testing::trace_pass(&s.c, tomorrow);
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(
        shown,
        serde_json::json!({"id": 1, "project": "shop", "state": "removed"})
    );
}

#[test]
fn a_trace_pass_alone_does_not_forget_a_removed_project() {
    let s = Server::new("removal-trace-pass-alone");
    s.remove("shop", true, None).unwrap();
    s.sweep();
    testing::trace_pass(&s.c, time::day_of(time::now_ns()).tomorrow().unwrap());
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removing");
    // No server stored spans here, so the state says nothing of them.
    assert_eq!(shown["left"].get("traces_cut"), None);
}

#[test]
fn a_server_that_stored_metrics_waits_for_a_metric_pass() {
    let s = Server::new("removal-metric-pass");
    std::fs::create_dir_all(crate::metrics::writer::dir(&s.root)).unwrap();
    s.remove("shop", true, None).unwrap();
    s.sweep();
    let tomorrow = time::day_of(time::now_ns()).tomorrow().unwrap();
    testing::log_pass(&s.c, tomorrow);
    testing::trace_pass(&s.c, tomorrow);
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removing");
    assert_eq!(shown["left"]["metrics_cut"], false);
    testing::metric_pass(&s.c, tomorrow);
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(
        shown,
        serde_json::json!({"id": 1, "project": "shop", "state": "removed"})
    );
}

#[test]
fn a_server_that_never_stored_metrics_has_none_to_cut() {
    let s = Server::new("removal-no-metrics");
    s.c.execute(
        "INSERT INTO metric_days(day, project_id, refused) VALUES ('2026-12-01', 1, 4)",
        [],
    )
    .unwrap();
    s.remove("shop", true, None).unwrap();
    let cut: (i64, i64) = s
        .c
        .query_row(
            "SELECT r.metrics_cut, d.cut FROM removed_projects r, metric_days d WHERE r.id=1 AND d.project_id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(cut, (1, 1));
}

#[test]
fn a_server_started_without_a_metric_directory_ends_the_wait_for_metrics() {
    let s = Server::new("removal-metrics-gone");
    let metrics = crate::metrics::writer::dir(&s.root);
    std::fs::create_dir_all(&metrics).unwrap();
    s.remove("shop", true, None).unwrap();
    std::fs::remove_dir_all(&metrics).unwrap();
    let cut = "SELECT metrics_cut FROM removed_projects WHERE id=1";
    let cut = || -> i64 { s.c.query_row(cut, [], |r| r.get(0)).unwrap() };
    assert_eq!(cut(), 0);
    let lock = crate::retention::MetricLock::default();
    let defaults = crate::retention::Defaults::default();
    let flags = crate::http::metrics::start::Flags {
        on: false,
        series: 0,
        days: crate::retention::Days::new(400).unwrap(),
    };
    let (none, running) =
        crate::http::metrics::start::on_serve(&s.root, defaults, lock, flags).unwrap();
    assert!(none.is_none());
    running.finish().unwrap();
    assert_eq!(cut(), 1);
    assert!(!metrics.exists(), "a server without the flag makes none");
}
