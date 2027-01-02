//! The resolves Davy owes PagerDuty when a monitor, project or issue goes
//! with an incident open there, or a pause or test finds the outbox full:
//! what is queued, to which channels, what a project's removal keeps and
//! sends after a restart, what is dropped and said, and the plans of their
//! reads.

use super::{
    Destination, Kind, Notice, Secret, fake,
    pagerduty::Region,
    pagerduty_tests::{flush, through},
    resolves, store,
    tests::{channel, memory},
};
use crate::{removal, retention, rules};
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

/// A live frequency rule of shop telling `targets`, with a firing about
/// issue `issue` open since [`AT`] with `outcome`, and the ids of both.
fn firing(c: &Connection, targets: &[i64], issue: i64, outcome: &str) -> (i64, i64) {
    let rule = rules::fixture::rule(
        c,
        "issue.frequency",
        rules::fixture::frequency(10, "1h"),
        targets,
        rules::State::Live,
    );
    (rule, open(c, rule, issue, outcome))
}

/// A firing of `rule` about issue `issue`, open since [`AT`] with
/// `outcome`.
fn open(c: &Connection, rule: i64, issue: i64, outcome: &str) -> i64 {
    rules::fixture::issue(c, issue, "error", AT);
    c.execute(
        "INSERT INTO rule_firings(rule_id,issue_id,opened_at,value,outcome) VALUES(?1,?2,?3,10,?4)",
        params![rule, issue, AT, outcome],
    )
    .unwrap();
    c.last_insert_rowid()
}

fn resolved(firing: i64) -> String {
    format!(r#"{{"event_action":"resolve","dedup":"firing-{firing}"}}"#)
}

#[test]
fn a_removed_project_resolves_at_its_own_and_all_projects_channels_and_keeps_those() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    let all = pagerduty(&c, None, 'b');
    let hook = channel(&c, Some(1), Kind::Webhook);
    down(&c, 1, "cli");
    let (_, fired) = firing(&c, &[shop, all, hook], 3, "sent");
    // A resolve already waiting on each channel stays too, and the
    // webhook's notice and a trigger waiting on shop's channel go.
    store::notify(&c, 1, &Notice::MonitorUp(super::tests::incident()), AT).unwrap();
    store::notify(&c, 1, &Notice::MonitorDown(super::tests::incident()), AT).unwrap();
    assert_eq!(removal::remove(&c, 1, "shop", AT).unwrap(), Ok(0));
    let left: Vec<(i64, Option<i64>, String)> = waiting(&c)
        .into_iter()
        .map(|(id, project, kind, _)| (id, project, kind))
        .collect();
    let row = |id: i64, kind: &str| (id, None, kind.to_owned());
    assert_eq!(
        left,
        [
            row(shop, "monitor.up"),
            row(all, "monitor.up"),
            row(shop, "monitor.up"),
            row(all, "monitor.up"),
            row(shop, "rule.resolved"),
            row(all, "rule.resolved"),
        ]
    );
    assert_eq!(waiting(&c)[2].3, UP);
    assert_eq!(waiting(&c)[4].3, resolved(fired));
}

/// Removes shop with a sent firing open at its own PagerDuty channel,
/// opens the store again as a restart does, and sends to the fake: the
/// channel stays through the removal's sweeps until it sent the resolve,
/// and goes at the next.
#[tokio::test]
async fn a_removed_projects_own_channel_sends_its_resolves_after_a_restart_then_goes() {
    let fake = fake::pagerduty::start().await;
    let root = crate::test_support::scratch("removed-pagerduty");
    let c = crate::store::open(&root).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let shop = channel(&c, Some(1), Kind::PagerDuty);
    let (_, fired) = firing(&c, &[shop], 3, "sent");
    assert_eq!(removal::remove(&c, 1, "shop", AT).unwrap(), Ok(0));
    drop(c);
    let c = crate::store::open(&root).unwrap();
    let channels = "SELECT count(*) FROM channels";
    let count = |c: &Connection| c.query_row(channels, [], |r| r.get::<_, i64>(0)).unwrap();
    removal::sweep(&c, AT).unwrap();
    assert_eq!(count(&c), 1);
    assert_eq!(flush(&c, &through(&fake), AT).await, [Ok(None)]);
    let bodies: Vec<String> = fake.seen().into_iter().map(|r| r.body).collect();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0].contains(r#""event_action":"resolve""#)
            && bodies[0].ends_with(&format!(r#"-firing-{fired}"}}"#)),
        "{bodies:?}"
    );
    removal::sweep(&c, AT).unwrap();
    assert_eq!(count(&c), 0);
    drop(c);
    drop(std::fs::remove_dir_all(&root));
}

#[test]
fn an_issue_retention_deletes_resolves_its_sent_firings_at_pagerduty_targets() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    let hook = channel(&c, Some(1), Kind::Webhook);
    let (rule, fired) = firing(&c, &[shop, hook], 3, "sent");
    // An open firing past the cap sent nothing, so it owes nothing.
    open(&c, rule, 4, "suppressed");
    let old = AT - 100 * retention::DAY_MS;
    rules::fixture::events(&c, 3, &[old]);
    rules::fixture::events(&c, 4, &[old]);
    let days = retention::Days::new(90).unwrap().into();
    retention::errors::sweep(&c, AT, days, retention::errors::BUDGET).unwrap();
    let issues = "SELECT count(*) FROM issues";
    assert_eq!(c.query_row(issues, [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(
        waiting(&c),
        [(shop, Some(1), "rule.resolved".to_owned(), resolved(fired))]
    );
}

#[test]
fn an_issue_kept_or_of_a_removed_project_queues_no_resolve_when_forgotten() {
    // A row of another table keeps the issue, so its firing stays open.
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    firing(&c, &[shop], 3, "sent");
    c.execute_batch("CREATE TABLE pins(issue_id INTEGER NOT NULL REFERENCES issues(id)); INSERT INTO pins VALUES (3);")
        .unwrap();
    retention::errors::forget(&c, 3, AT).unwrap();
    assert_eq!(waiting(&c), []);
    let firings = "SELECT count(*) FROM rule_firings WHERE closed_at IS NULL";
    assert_eq!(c.query_row(firings, [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    // The removal of the project resolved it already, once.
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    firing(&c, &[shop], 3, "sent");
    assert_eq!(removal::remove(&c, 1, "shop", AT).unwrap(), Ok(0));
    retention::errors::forget(&c, 3, AT).unwrap();
    assert_eq!(waiting(&c).len(), 1);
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
    full(&c, shop);
    let (_, lost) = rules::store::pause(&c, rule, AT).unwrap().unwrap();
    assert_eq!(lost, 1);
    assert_eq!(dropped(&c, shop), 1);
}

/// Removes shop with a sent firing open at its own PagerDuty channel, and
/// PagerDuty refuses the resolve with a 400: the row fails for good at
/// once, the next sweep deletes the channel, and the project goes once
/// its logs and spans were cut.
#[tokio::test]
async fn a_resolve_pagerduty_refuses_fails_for_good_and_lets_the_project_go() {
    let fake = fake::pagerduty::start().await;
    fake.answer(&[400]);
    let root = crate::test_support::scratch("removed-pagerduty-refused");
    let c = crate::store::open(&root).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let shop = channel(&c, Some(1), Kind::PagerDuty);
    firing(&c, &[shop], 3, "sent");
    assert_eq!(removal::remove(&c, 1, "shop", AT).unwrap(), Ok(0));
    let refused = "PagerDuty answered 400: it refused the event, which no retry can change";
    assert_eq!(
        flush(&c, &through(&fake), AT).await,
        [Err(super::Failed::for_good(refused))]
    );
    let failed = "SELECT failed_at FROM notifications WHERE channel_id=?1";
    let at: Option<i64> = c.query_row(failed, [shop], |r| r.get(0)).unwrap();
    assert_eq!(at, Some(AT));
    let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    removal::sweep(&c, AT).unwrap();
    assert_eq!(count("SELECT count(*) FROM channels"), 0);
    c.execute_batch("UPDATE removed_projects SET logs_cut=1, traces_cut=1, metrics_cut=1")
        .unwrap();
    assert!(removal::forget(&c, AT).unwrap());
    assert_eq!(count("SELECT count(*) FROM projects WHERE id=1"), 0);
    drop(c);
    drop(std::fs::remove_dir_all(&root));
}

/// The resolves a removal kept say how long they keep the project's own
/// PagerDuty channel at most: six tries, five waits of up to an hour each
/// and a minute per try, one row after another, from the later of now
/// and the next try.
#[test]
fn a_removed_projects_waiting_resolves_say_when_they_are_done_at_the_latest() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    let all = pagerduty(&c, None, 'b');
    assert_eq!(resolves::waiting(&c, 1, AT).unwrap(), None);
    down(&c, 1, "cli");
    firing(&c, &[shop, all], 3, "sent");
    assert_eq!(removal::remove(&c, 1, "shop", AT).unwrap(), Ok(0));
    let row = 5 * 3_600_000 + 6 * 60_000;
    let by = |ms: i64| crate::time::rfc3339_ms(AT + ms);
    // The channel of all projects stays, so its resolves keep nothing.
    assert_eq!(
        resolves::waiting(&c, 1, AT).unwrap(),
        Some(resolves::Waiting {
            count: 2,
            by: by(2 * row)
        })
    );
    // A row tried twice, next due in an hour, has three waits left.
    c.execute(
        "UPDATE notifications SET attempts=2, next_at=?2 WHERE id=(SELECT min(id) FROM notifications WHERE channel_id=?1)",
        params![shop, AT + 3_600_000],
    )
    .unwrap();
    assert_eq!(
        resolves::waiting(&c, 1, AT).unwrap().unwrap().by,
        by(3_600_000 + 3 * 3_600_000 + 4 * 60_000 + row)
    );
}

/// The resolve of a `davy channel test` is kept with the project's other
/// resolves, so the test's incident closes, and the resolves of a channel
/// not confirmed are not, as such a channel opened nothing.
#[test]
fn a_removal_keeps_a_tests_resolve_and_nothing_on_an_unconfirmed_channel() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    store::test(&c, shop, AT).unwrap().unwrap();
    let unconfirmed = pagerduty(&c, Some(1), 'b');
    c.execute(
        "UPDATE channels SET confirmed_at=NULL WHERE id=?1",
        [unconfirmed],
    )
    .unwrap();
    c.execute(
        "INSERT INTO notifications(channel_id,project_id,type,payload,created_at,next_at)
         VALUES(?1,1,'monitor.up',?2,0,0)",
        params![unconfirmed, UP],
    )
    .unwrap();
    assert_eq!(removal::remove(&c, 1, "shop", AT).unwrap(), Ok(0));
    let left: Vec<(i64, Option<i64>, String)> = waiting(&c)
        .into_iter()
        .map(|(id, project, kind, _)| (id, project, kind))
        .collect();
    assert_eq!(left, [(shop, None, "test".to_owned())]);
    assert!(waiting(&c)[0].3.contains(r#""event_action":"resolve""#));
}

/// Fills the rule class of `channel` with 100 waiting firings.
fn full(c: &Connection, channel: i64) {
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO notifications(channel_id,type,payload,created_at,next_at)
         SELECT ?1,'rule.fired','{}',0,0 FROM n",
        [channel],
    )
    .unwrap();
}

/// Error retention and `davy discard --undo` count the resolves a full
/// outbox dropped, for the sweep's warning and the command's stderr.
#[test]
fn deleting_an_issue_counts_the_resolves_a_full_outbox_dropped() {
    let c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    firing(&c, &[shop], 3, "sent");
    full(&c, shop);
    let old = AT - 100 * retention::DAY_MS;
    rules::fixture::events(&c, 3, &[old]);
    let days = retention::Days::new(90).unwrap().into();
    let lost = retention::errors::sweep(&c, AT, days, retention::errors::BUDGET).unwrap();
    assert_eq!((lost, dropped(&c, shop)), (1, 1));
    let mut c = memory();
    let shop = pagerduty(&c, Some(1), 'a');
    firing(&c, &[shop], 3, "sent");
    full(&c, shop);
    let undone = crate::discard::set(&mut c, 3, true, AT).unwrap();
    assert_eq!((undone.dropped, dropped(&c, shop)), (1, 1));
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
        (resolves::WAITING, "channels_project"),
        (resolves::OPEN_OF_ISSUE, "rule_firings_issue"),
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
}
