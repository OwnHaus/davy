//! The resolves Davy owes PagerDuty when a monitor or project goes with an
//! incident open there, or a pause or test finds the outbox full: what is
//! queued, to which channels, what a project's removal keeps, what is
//! dropped and said, and the plans of their reads.

use super::{
    Destination, Kind, Notice, Secret,
    pagerduty::Region,
    resolves, store,
    tests::{channel, memory},
};
use crate::{removal, rules};
use rusqlite::{Connection, params};

const AT: i64 = 1_795_164_121_000;
const STARTED: i64 = 1_795_164_000_000;
const UP: &str = r#"{"event_action":"resolve","dedup":"incident-1-1795164000000"}"#;

/// A confirmed PagerDuty channel of `project` with the key `key`, a letter
/// repeated 32 times.
fn pagerduty(c: &Connection, project: Option<i64>, key: char) -> i64 {
    let to = Destination::PagerDuty {
        region: Region::Us,
        key: Secret::load(key.to_string().repeat(32)),
    };
    store::add(c, project, &to, false, 0).unwrap().id
}

/// Monitor 1 of `project`, made by `source`, with incident 1 open since
/// [`STARTED`].
fn down(c: &Connection, project: i64, source: &str) {
    c.execute(
        "INSERT INTO monitors(id,project_id,name,kind,url,every_s,state,created_at,source)
         VALUES(1,?1,'API','http','https://api.example/',60,'down',0,?2)",
        params![project, source],
    )
    .unwrap();
    c.execute(
        "INSERT INTO incidents(id,monitor_id,started_at,reason) VALUES(1,1,?1,'HTTP 503')",
        [STARTED],
    )
    .unwrap();
}

/// Each waiting row as (channel, project, type, payload), the oldest first.
fn waiting(c: &Connection) -> Vec<(i64, Option<i64>, String, String)> {
    c.prepare(
        "SELECT channel_id,project_id,type,payload FROM notifications
         WHERE sent_at IS NULL AND failed_at IS NULL ORDER BY id",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn up(channel: i64, project: Option<i64>) -> (i64, Option<i64>, String, String) {
    (channel, project, "monitor.up".to_owned(), UP.to_owned())
}

/// Fills the operator class of `channel` with 100 waiting tests.
fn fill(c: &Connection, channel: i64) {
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO notifications(channel_id,type,payload,created_at,next_at)
         SELECT ?1,'test','{}',0,0 FROM n",
        [channel],
    )
    .unwrap();
}

fn dropped(c: &Connection, channel: i64) -> i64 {
    c.query_row("SELECT dropped FROM channels WHERE id=?1", [channel], |r| {
        r.get(0)
    })
    .unwrap()
}

#[test]
fn a_removed_monitor_resolves_its_open_incident_at_each_pagerduty_channel() {
    let c = memory();
    let hook = channel(&c, Some(1), Kind::Webhook);
    let shop = pagerduty(&c, Some(1), 'a');
    let all = pagerduty(&c, None, 'b');
    down(&c, 1, "cli");
    assert_eq!(resolves::monitor_removed(&c, 1, 1, AT).unwrap(), 0);
    assert_eq!(waiting(&c), [up(shop, Some(1)), up(all, Some(1))]);
    assert!(waiting(&c).iter().all(|(id, ..)| *id != hook));
}

#[test]
fn a_monitor_whose_incident_is_held_resolved_or_unsent_owes_nothing() {
    for (source, held, resolved) in [
        ("cli", Some(AT), None),
        ("cli", None, Some(AT)),
        ("sdk", None, None),
    ] {
        let c = memory();
        let shop = pagerduty(&c, Some(1), 'a');
        down(&c, 1, source);
        c.execute(
            "UPDATE incidents SET held_until=?1, resolved_at=?2",
            params![held, resolved],
        )
        .unwrap();
        assert_eq!(resolves::monitor_removed(&c, 1, 1, AT).unwrap(), 0);
        assert_eq!(waiting(&c), [], "{source} {held:?} {resolved:?}");
        assert_eq!(dropped(&c, shop), 0);
    }
}

#[test]
fn a_full_outbox_drops_a_resolve_and_says_how_many() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    down(&c, 1, "cli");
    fill(&c, shop);
    assert_eq!(resolves::monitor_removed(&c, 1, 1, AT).unwrap(), 1);
    assert_eq!(dropped(&c, shop), 1);
    assert_eq!(resolves::dropped(0), None);
    assert_eq!(
        resolves::dropped(1).unwrap(),
        "1 PagerDuty resolve was dropped, as the channel's outbox is full: \
         resolve those incidents in PagerDuty by hand"
    );
    assert!(
        resolves::dropped(2)
            .unwrap()
            .starts_with("2 PagerDuty resolves were")
    );
}

#[test]
fn a_moved_monitor_resolves_at_the_channels_of_its_old_project_only() {
    let c = memory();
    crate::store::create_project(&c, "blog").unwrap();
    let shared = pagerduty(&c, Some(1), 'a');
    let gone = pagerduty(&c, Some(1), 'b');
    pagerduty(&c, Some(2), 'a');
    pagerduty(&c, None, 'c');
    down(&c, 1, "cli");
    assert_eq!(resolves::monitor_moved(&c, 1, 1, 2, AT).unwrap(), 0);
    // `shared` has the key of a channel of blog, which tells the incident
    // still, and the channel of all projects tells it still too.
    assert_ne!(shared, gone);
    assert_eq!(waiting(&c), [up(gone, Some(1))]);
}

#[test]
fn a_removed_project_resolves_at_the_channels_of_all_projects_and_keeps_those() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    let all = pagerduty(&c, None, 'b');
    down(&c, 1, "cli");
    let rule = rules::fixture::rule(
        &c,
        "issue.frequency",
        rules::fixture::frequency(10, "1h"),
        &[shop, all],
        rules::State::Live,
    );
    rules::fixture::issue(&c, 3, "error", AT);
    c.execute(
        "INSERT INTO rule_firings(rule_id,issue_id,opened_at,value,outcome) VALUES(?1,3,?2,10,'sent')",
        params![rule, AT],
    )
    .unwrap();
    // A resolve already waiting on the channel of all projects stays too.
    store::notify(&c, 1, &Notice::MonitorUp(super::tests::incident()), AT).unwrap();
    assert_eq!(removal::remove(&c, 1, "shop", AT).unwrap(), Ok(0));
    let firing = format!(r#"{{"event_action":"resolve","dedup":"firing-{rule}"}}"#);
    let left: Vec<(i64, Option<i64>, String)> = waiting(&c)
        .into_iter()
        .map(|(id, project, kind, _)| (id, project, kind))
        .collect();
    assert_eq!(
        left,
        [
            (all, None, "monitor.up".to_owned()),
            (all, None, "monitor.up".to_owned()),
            (all, None, "rule.resolved".to_owned()),
        ]
    );
    assert_eq!(waiting(&c)[1].3, UP);
    assert_eq!(waiting(&c)[2].3, firing);
}

#[test]
fn a_pagerduty_test_is_refused_when_its_resolve_would_find_no_room() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    fill(&c, shop);
    c.execute("DELETE FROM notifications WHERE id=1", [])
        .unwrap();
    assert_eq!(
        store::test(&c, shop, AT).unwrap(),
        Err(format!(
            "channel {shop} has no room for a test and its resolve, as its outbox is full: \
             try again once it has sent"
        ))
    );
    c.execute("DELETE FROM notifications WHERE id=2", [])
        .unwrap();
    assert_eq!(store::test(&c, shop, AT).unwrap(), Ok(()));
    assert_eq!(dropped(&c, shop), 0);
}

#[test]
fn a_paused_rule_says_how_many_resolves_were_dropped() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    let rule = rules::fixture::rule(
        &c,
        "issue.frequency",
        rules::fixture::frequency(10, "1h"),
        &[shop],
        rules::State::Live,
    );
    rules::fixture::issue(&c, 3, "error", AT);
    c.execute(
        "INSERT INTO rule_firings(rule_id,issue_id,opened_at,value,outcome) VALUES(?1,3,?2,10,'sent')",
        params![rule, AT],
    )
    .unwrap();
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO notifications(channel_id,type,payload,created_at,next_at)
         SELECT ?1,'rule.fired','{}',0,0 FROM n",
        [shop],
    )
    .unwrap();
    let (_, lost) = rules::store::pause(&c, rule, AT).unwrap().unwrap();
    assert_eq!(lost, 1);
    assert_eq!(dropped(&c, shop), 1);
}

#[test]
fn the_reads_of_resolves_use_their_indexes() {
    let c = memory();
    for (sql, index) in [
        (resolves::TOLD, "incidents_monitor"),
        (resolves::CHANNELS, "channels_project"),
        (resolves::TOLD_OF_PROJECT, "monitors_project"),
        (resolves::TOLD_OF_PROJECT, "incidents_monitor"),
        (resolves::RULES, "rules_project"),
        (resolves::KEEP, "notifications_project"),
    ] {
        let plan = rules::fixture::plan(&c, sql);
        assert!(plan.iter().any(|l| l.contains(index)), "{index}: {plan:?}");
        assert!(
            !plan
                .iter()
                .any(|l| l.starts_with("SCAN") && !l.contains("INDEX")),
            "{index}: {plan:?}"
        );
    }
    let plan = rules::fixture::plan(&c, resolves::GLOBAL);
    assert!(
        plan.iter().all(|l| !l.contains("notifications")),
        "{plan:?}"
    );
}
