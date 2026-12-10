use super::*;
use crate::status::DAY_MS;
use crate::{
    monitor::{
        CheckUrl, Expect, NewMonitor, Outcome, Target, cert::Certificate, check::Checked,
        retention, store as monitors,
    },
    status::{
        Slug, Text,
        store::{NewComponent, NewPage, add_component, add_page},
    },
};
use std::collections::HashMap;

/// 2026-12-07T13:00:00Z, day 20,794.
const NOW: i64 = 1_796_648_400_000;
const TODAY: i64 = 20_794;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
/// A budget no test spends.
const AMPLE: Duration = Duration::from_hours(1);

/// A store at the newest schema with the project `shop`, id 1.
fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    c
}

/// Page `slug`, with its id.
fn page(c: &Connection, slug: &str) -> i64 {
    let p = NewPage {
        slug: Slug::parse(slug).unwrap(),
        title: Text::parse("Acme").unwrap(),
        host: None,
    };
    add_page(c, NOW, "davy.acme.com", &p).unwrap().unwrap()
}

/// An HTTP monitor of project 1 checked each `every` minutes, made at
/// `made`.
fn monitor(c: &Connection, name: &str, every: u64, made: i64) -> i64 {
    let target = Target::Http(crate::monitor::http::HttpTarget::get(
        CheckUrl::parse("https://shop.example/health").unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    let m = NewMonitor::new(name, target, Some(Duration::from_mins(every))).unwrap();
    monitors::add(c, 1, &m, made).unwrap().id
}

/// Monitor `monitor` as a component of page `page`, added at `added`.
fn component(c: &Connection, page: &str, monitor: i64, added: i64, with_history: bool) -> i64 {
    let n = NewComponent {
        page: Slug::parse(page).unwrap(),
        monitor,
        name: Text::parse(&format!("m{monitor}")).unwrap(),
        group: None,
        description: None,
        position: None,
        with_history,
    };
    add_component(c, added, &n).unwrap().unwrap()
}

/// Checks of `monitor` each `step` from half a step past `from` to `to`.
fn checks(c: &Connection, monitor: i64, from: i64, to: i64, step: i64) {
    c.execute(
        "WITH RECURSIVE t(at) AS (SELECT ?2 UNION ALL SELECT at+?4 FROM t WHERE at+?4<?3)
         INSERT INTO checks(monitor_id,at,ok) SELECT ?1, at, 1 FROM t",
        params![monitor, from + step / 2, to, step],
    )
    .unwrap();
    c.execute(
        "UPDATE monitors SET first_check_at=min(coalesce(first_check_at,?2),?2) WHERE id=?1",
        params![monitor, from + step / 2],
    )
    .unwrap();
}

/// A TCP monitor of project 1 checked each `every` minutes, made at
/// `made`.
fn tcp_monitor(c: &Connection, name: &str, every: u64, made: i64) -> i64 {
    let target = Target::Tcp {
        host: crate::monitor::name::Host::parse("db.shop.example").unwrap(),
        port: 5432,
        tls: false,
        timeout: Duration::from_secs(10),
    };
    let m = NewMonitor::new(name, target, Some(Duration::from_mins(every))).unwrap();
    monitors::add(c, 1, &m, made).unwrap().id
}

/// A DNS monitor of project 1 checked each `every` minutes, made at
/// `made`.
fn dns_monitor(c: &Connection, name: &str, every: u64, made: i64) -> i64 {
    let target = Target::Dns {
        name: crate::monitor::name::DnsName::parse("shop.example").unwrap(),
        record: crate::monitor::dns::RecordType::A,
        expect: vec![],
        resolver: None,
        timeout: Duration::from_secs(10),
    };
    let m = NewMonitor::new(name, target, Some(Duration::from_mins(every))).unwrap();
    monitors::add(c, 1, &m, made).unwrap().id
}

/// A heartbeat of project 1 expected each hour, made at `made`.
fn heartbeat(c: &Connection, name: &str, made: i64) -> i64 {
    let target = Target::Heartbeat {
        grace: Duration::from_mins(1),
        slug: None,
    };
    let m = NewMonitor::new(name, target, Some(Duration::from_hours(1))).unwrap();
    monitors::add(c, 1, &m, made).unwrap().id
}

fn up(c: &Connection, monitor: i64, at: i64) {
    let ok = Checked {
        outcome: Outcome::Up,
        status: Some(200),
        ms: 20,
        certificate: Certificate::None,
        url: None,
    };
    assert!(monitors::checked(c, monitor, at, &ok, false).unwrap());
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// The rows of `monitor`, `(day, unseen_ms, down_ms)`, oldest first.
fn rows(c: &Connection, monitor: i64) -> Vec<(i64, i64, i64)> {
    c.prepare("SELECT day, unseen_ms, down_ms FROM status_daily WHERE monitor_id=?1 ORDER BY day")
        .unwrap()
        .query_map([monitor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn marks(c: &Connection) -> Vec<(i64, i64)> {
    c.prepare("SELECT monitor_id, day FROM status_reroll ORDER BY monitor_id, day")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// How many checks of `monitor` fall in day `day`.
fn checks_in(c: &Connection, monitor: i64, day: i64) -> i64 {
    c.query_row(
        "SELECT count(*) FROM checks WHERE monitor_id=?1 AND at>=?2 AND at<?3",
        params![monitor, Day(day).start(), Day(day).end()],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn a_spent_budget_still_rolls_one_batch_oldest_first() {
    let c = memory();
    page(&c, "status");
    for i in 0..12 {
        let m = monitor(&c, &format!("api {i}"), 1, NOW - 4 * DAY_MS);
        component(&c, "status", m, NOW - 3 * DAY_MS, false);
    }
    roll(&c, NOW, Duration::ZERO).unwrap();
    let day = |d: i64| {
        count(
            &c,
            &format!("SELECT count(*) FROM status_daily WHERE day={d}"),
        )
    };
    assert_eq!((day(TODAY - 3), day(TODAY - 2)), (10, 0));
    roll(&c, NOW, Duration::ZERO).unwrap();
    assert_eq!((day(TODAY - 3), day(TODAY - 2)), (12, 8));
    roll(&c, NOW, AMPLE).unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM status_daily"), 36);
    assert_eq!(oldest_due(&c, NOW).unwrap(), None);
}

#[test]
fn a_day_at_the_edge_is_rolled_before_its_rows_go() {
    let c = memory();
    page(&c, "status");
    let monitors: Vec<i64> = (0..11)
        .map(|i| monitor(&c, &format!("api {i}"), 10, NOW - 40 * DAY_MS))
        .collect();
    for m in &monitors {
        component(&c, "status", *m, NOW, true);
    }
    let last = monitors[10];
    checks(&c, last, Day(TODAY - 30).start(), NOW + DAY_MS, 10 * MIN);
    // A day later the rows of day TODAY-29 before 13:00 are past the 30
    // days, and one batch leaves that day of the last monitor unrolled.
    let at = NOW + DAY_MS;
    let held = roll(&c, at, Duration::ZERO).unwrap();
    // The deletes keep the last check before that day, at 23:55.
    assert_eq!(held, Day(TODAY - 29).start() - 5 * MIN);
    retention::prune(&c, at, held, AMPLE).unwrap();
    assert_eq!(checks_in(&c, last, TODAY - 30), 1);
    assert_eq!(checks_in(&c, last, TODAY - 29), 144);
    let held = roll(&c, at, AMPLE).unwrap();
    assert_eq!(held, at - KEEP_MS);
    assert_eq!(rows(&c, last)[0], (TODAY - 29, 0, 0));
    retention::prune(&c, at, held, AMPLE).unwrap();
    // The checks from 00:05 to 12:55 went, and the row stays as it was.
    assert_eq!(checks_in(&c, last, TODAY - 29), 144 - 78);
    roll(&c, at, AMPLE).unwrap();
    assert_eq!(rows(&c, last)[0], (TODAY - 29, 0, 0));
}

#[test]
fn a_stop_longer_than_29_days_rolls_every_day_of_it() {
    let c = memory();
    page(&c, "status");
    let m = monitor(&c, "api", 10, NOW - DAY_MS);
    component(&c, "status", m, NOW, false);
    checks(&c, m, Day(TODAY).start(), NOW, 10 * MIN);
    c.execute(
        "INSERT INTO incidents(monitor_id,started_at,reason) VALUES(?1,?2,'status 500')",
        params![m, NOW - HOUR],
    )
    .unwrap();
    // Davy stops at 13:00 with the incident open and starts 40 days later.
    let at = NOW + 40 * DAY_MS;
    let held = roll(&c, at, Duration::ZERO).unwrap();
    // The last check before the oldest day still to roll, at 12:55.
    assert_eq!(held, NOW - 5 * MIN);
    roll(&c, at, AMPLE).unwrap();
    let rolled = rows(&c, m);
    assert_eq!(rolled.len(), 40);
    // Unseen to the first check at 00:05, down from 12:00 to 13:05, a
    // check interval past the last check at 12:55, and unseen from there,
    // open incident or not.
    assert_eq!(rolled[0], (TODAY, 660 * MIN, 65 * MIN));
    assert!(rolled[1..].iter().all(|r| (r.1, r.2) == (DAY_MS, 0)));
    assert_eq!(rolled[39].0, TODAY + 39);
}

#[test]
fn a_forty_day_stop_with_sixty_monitors_loses_no_row_before_its_day_is_rolled() {
    let c = memory();
    page(&c, "status");
    let monitors: Vec<i64> = (0..60)
        .map(|i| monitor(&c, &format!("api {i}"), 60, NOW - 6 * DAY_MS))
        .collect();
    for m in &monitors {
        component(&c, "status", *m, NOW - 5 * DAY_MS, false);
        checks(&c, *m, NOW - 6 * DAY_MS, NOW, HOUR);
    }
    let per_day = |c: &Connection| -> HashMap<(i64, i64), i64> {
        c.prepare("SELECT monitor_id, at/86400000, count(*) FROM checks GROUP BY 1, 2")
            .unwrap()
            .query_map([], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let before = per_day(&c);
    let mut at = NOW + 40 * DAY_MS;
    let mut sweeps = 0;
    while oldest_due(&c, at).unwrap().is_some() {
        let held = roll(&c, at, Duration::ZERO).unwrap();
        retention::prune(&c, at, held, AMPLE).unwrap();
        let now = per_day(&c);
        for (&(m, day), n) in &before {
            let rolled = count(
                &c,
                &format!("SELECT count(*) FROM status_daily WHERE monitor_id={m} AND day={day}"),
            );
            if day >= TODAY - 5 && rolled == 0 {
                assert_eq!(now.get(&(m, day)), Some(n), "monitor {m} day {day}");
            }
        }
        at += 10_000;
        sweeps += 1;
    }
    // 45 days of 60 monitors in batches of 10.
    assert_eq!(sweeps, 270);
    // Each monitor keeps its last check before the oldest day whose
    // checks are kept, the one at 12:30 of TODAY.
    assert_eq!(count(&c, "SELECT count(*) FROM checks"), 60);
    assert_eq!(count(&c, "SELECT count(DISTINCT at) FROM checks"), 1);
    for m in &monitors {
        let r = rows(&c, *m);
        assert_eq!(r.len(), 45);
        assert!(r[..5].iter().all(|r| (r.1, r.2) == (0, 0)), "{r:?}");
        assert_eq!(r[5], (TODAY, 10 * HOUR + 30 * MIN, 0));
        assert!(r[6..].iter().all(|r| (r.1, r.2) == (DAY_MS, 0)));
    }
}

#[test]
fn a_check_stamped_at_23_59_50_and_stored_at_00_00_20_lands_in_its_day() {
    let c = memory();
    page(&c, "status");
    let (start, end) = (Day(TODAY).start(), Day(TODAY).end());
    let m = monitor(&c, "api", 1, start);
    component(&c, "status", m, start, false);
    up(&c, m, end - 10_000);
    roll(&c, end + 20_000, AMPLE).unwrap();
    assert_eq!(rows(&c, m), []);
    roll(&c, end + CLOSE_MS, AMPLE).unwrap();
    // Unseen until the check, the monitor's first.
    assert_eq!(rows(&c, m), [(TODAY, DAY_MS - 10_000, 0)]);
}

#[test]
fn a_check_in_a_day_rolled_early_marks_it_to_roll_again_once_closed() {
    let c = memory();
    page(&c, "status");
    let m = monitor(&c, "api", 1, NOW - 3 * DAY_MS);
    component(&c, "status", m, NOW - 2 * DAY_MS, false);
    checks(&c, m, Day(TODAY - 2).start(), NOW, MIN);
    // A clock two days ahead rolls today and tomorrow early.
    roll(&c, NOW + 2 * DAY_MS, AMPLE).unwrap();
    assert_eq!(rows(&c, m)[2], (TODAY, 11 * HOUR - MIN / 2, 0));
    assert_eq!(rows(&c, m)[3], (TODAY + 1, DAY_MS, 0));
    // Back on time, the writer marks the days it stores checks in.
    up(&c, m, NOW + MIN / 2);
    assert_eq!(marks(&c), [(m, TODAY)]);
    roll(&c, NOW + MIN, AMPLE).unwrap();
    assert_eq!(marks(&c), [(m, TODAY)]);
    let end = Day(TODAY).end();
    checks(&c, m, NOW + MIN, end + 2 * MIN, MIN);
    up(&c, m, end + 2 * MIN + MIN / 2);
    roll(&c, end + CLOSE_MS, AMPLE).unwrap();
    assert_eq!(rows(&c, m)[2], (TODAY, 0, 0));
    assert_eq!(marks(&c), [(m, TODAY + 1)]);
}

#[test]
fn marks_older_than_the_rows_kept_are_dropped_and_their_days_stay() {
    let c = memory();
    page(&c, "status");
    let m = monitor(&c, "api", 1, NOW - 40 * DAY_MS);
    component(&c, "status", m, NOW, true);
    c.execute_batch(&format!(
        "INSERT INTO status_daily VALUES({m},{},7,0),({m},{},7,0);
         INSERT INTO status_reroll VALUES({m},{}),({m},{});",
        TODAY - 30,
        TODAY - 29,
        TODAY - 30,
        TODAY - 29
    ))
    .unwrap();
    roll(&c, NOW, AMPLE).unwrap();
    assert_eq!(marks(&c), []);
    let r = rows(&c, m);
    // No check of the monitor is kept, so each day is unseen.
    assert_eq!(r[..2], [(TODAY - 30, 7, 0), (TODAY - 29, DAY_MS, 0)]);
    assert_eq!(r.len(), 30);
}

#[test]
fn one_monitor_on_two_pages_rolls_one_row_and_maintenance_for_one_component() {
    let c = memory();
    let (status, partners) = (page(&c, "status"), page(&c, "partners"));
    let m = monitor(&c, "api", 1, NOW - 3 * DAY_MS);
    let ca = component(&c, "status", m, NOW - 2 * DAY_MS, false);
    let cb = component(&c, "partners", m, NOW - 2 * DAY_MS, false);
    checks(&c, m, NOW - 3 * DAY_MS, NOW, MIN);
    let s = Day(TODAY - 1).start();
    c.execute_batch(&format!(
        "INSERT INTO incidents(monitor_id,started_at,resolved_at,reason)
           VALUES({m},{},{},'status 500');
         INSERT INTO status_notices(page_id,kind,title,impact,starts_at,ends_at,published_at,created_at)
           VALUES({status},'maintenance','Database','none',{},{},{NOW},{NOW}),
                 ({partners},'maintenance','Database','none',{},{},NULL,{NOW});
         INSERT INTO status_notice_components VALUES(1,{ca},'under_maintenance'),
           (2,{cb},'under_maintenance');",
        s + 2 * HOUR,
        s + 4 * HOUR,
        s + HOUR,
        s + 3 * HOUR,
        s + HOUR,
        s + 3 * HOUR
    ))
    .unwrap();
    roll(&c, NOW, AMPLE).unwrap();
    assert_eq!(rows(&c, m)[1], (TODAY - 1, 0, 2 * HOUR));
    let maintained: Vec<(i64, i64, i64, i64)> = c
        .prepare("SELECT * FROM status_component_daily")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(maintained, [(ca, TODAY - 1, 2 * HOUR, HOUR)]);
    // The view's fold of today reads the same windows.
    let today = read(&c, m, Day(TODAY), NOW).unwrap();
    assert_eq!((today.unseen_ms, today.down_ms), (0, 0));
    assert_eq!(today.components.len(), 2);
}

#[test]
fn the_sweep_expires_rollups_closed_notices_drafts_and_old_intervals() {
    let c = memory();
    let p = page(&c, "status");
    let m = monitor(&c, "api", 1, NOW - 500 * DAY_MS);
    let k = component(&c, "status", m, NOW, false);
    let (old, kept) = (NOW - 400 * DAY_MS - 1, NOW - 400 * DAY_MS + 1);
    let (stale, fresh) = (NOW - 7 * DAY_MS - 1, NOW - 7 * DAY_MS + 1);
    c.execute_batch(&format!(
        "INSERT INTO status_daily VALUES({m},{d1},0,0),({m},{d0},0,0);
         INSERT INTO status_component_daily VALUES({k},{d1},1,0),({k},{d0},1,0);
         INSERT INTO status_notices(id,page_id,kind,title,impact,starts_at,ends_at,published_at,created_at) VALUES
           (1,{p},'incident','Closed long ago','minor',{old},{old},{old},{old}),
           (2,{p},'incident','Closed lately','minor',{old},{kept},{old},{old}),
           (3,{p},'incident','Still open','minor',{old},NULL,{old},{old}),
           (4,{p},'incident','A stale draft','minor',{stale},NULL,NULL,{stale}),
           (5,{p},'incident','A fresh draft','minor',{fresh},NULL,NULL,{fresh});
         INSERT INTO status_updates(id,notice_id,state,body,author_kind,author,created_at,published_at) VALUES
           (1,1,'resolved','Fixed.','person','ana',{old},{old}),
           (2,2,'resolved','Fixed.','person','ana',{old},{old}),
           (3,2,'resolved','A stale draft.','person','ana',{stale},NULL),
           (4,3,'investigating','Looking.','person','ana',{old},{old}),
           (5,3,'identified','A fresh draft.','person','ana',{fresh},NULL),
           (6,4,'investigating','Stale.','person','ana',{stale},NULL),
           (7,5,'investigating','Fresh.','person','ana',{fresh},NULL);
         DELETE FROM monitor_every;
         INSERT INTO monitor_every VALUES({m},0,60),({m},{},120),({m},{},300);",
        NOW - 31 * DAY_MS,
        NOW - 29 * DAY_MS,
        d1 = TODAY - 401,
        d0 = TODAY - 400,
    ))
    .unwrap();
    checks(&c, m, NOW - 35 * DAY_MS, NOW - 35 * DAY_MS + MIN, MIN);
    // Held back to 40 days ago, the checks and intervals stay.
    retention::prune(&c, NOW, NOW - 40 * DAY_MS, AMPLE).unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM checks"), 1);
    assert_eq!(count(&c, "SELECT count(*) FROM monitor_every"), 3);
    // Not held back, the check stays too, as it is the monitor's last
    // before the oldest day whose checks are kept, and the interval in
    // force at it with it.
    retention::prune(&c, NOW, i64::MAX, AMPLE).unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM checks"), 1);
    let ids = |sql: &str| -> Vec<i64> {
        c.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(ids("SELECT day FROM status_daily"), [TODAY - 400]);
    assert_eq!(ids("SELECT day FROM status_component_daily"), [TODAY - 400]);
    assert_eq!(ids("SELECT id FROM status_notices ORDER BY id"), [2, 3, 5]);
    assert_eq!(
        ids("SELECT id FROM status_updates ORDER BY id"),
        [2, 4, 5, 7]
    );
    assert_eq!(
        ids("SELECT every_s FROM monitor_every ORDER BY since"),
        [60, 120, 300]
    );
    // A newer check takes its place, and the intervals before it go.
    c.execute(
        "INSERT INTO checks(monitor_id,at,ok) VALUES(?1,?2,1)",
        rusqlite::params![m, NOW - 30 * DAY_MS - HOUR],
    )
    .unwrap();
    retention::prune(&c, NOW, i64::MAX, AMPLE).unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM checks"), 1);
    assert_eq!(
        ids("SELECT every_s FROM monitor_every ORDER BY since"),
        [120, 300]
    );
}

#[test]
fn a_heartbeat_never_pinged_stays_unseen_past_its_thirtieth_day() {
    let c = memory();
    page(&c, "status");
    let young = heartbeat(&c, "young", NOW - 20 * DAY_MS);
    let old = heartbeat(&c, "old", NOW - 40 * DAY_MS);
    for m in [young, old] {
        component(&c, "status", m, NOW - 2 * DAY_MS, false);
    }
    roll(&c, NOW, AMPLE).unwrap();
    let unseen = [(TODAY - 2, DAY_MS, 0), (TODAY - 1, DAY_MS, 0)];
    assert_eq!(rows(&c, young), unseen);
    assert_eq!(rows(&c, old), unseen);
}

#[test]
fn a_heartbeat_is_unseen_until_its_first_ping_and_a_later_reroll_keeps_it() {
    let c = memory();
    page(&c, "status");
    let m = heartbeat(&c, "backup", NOW - 29 * DAY_MS);
    component(&c, "status", m, NOW - 2 * DAY_MS, false);
    assert!(monitors::ping(&c, m, Day(TODAY - 1).start() + 18 * HOUR, false).unwrap());
    roll(&c, NOW, AMPLE).unwrap();
    assert_eq!(
        rows(&c, m),
        [(TODAY - 2, DAY_MS, 0), (TODAY - 1, 18 * HOUR, 0)]
    );
    // Rolled again three days on, when the monitor is 32 days old.
    c.execute(
        "INSERT INTO status_reroll(monitor_id,day) VALUES(?1,?2)",
        params![m, TODAY - 2],
    )
    .unwrap();
    roll(&c, NOW + 3 * DAY_MS, AMPLE).unwrap();
    assert_eq!(
        rows(&c, m),
        [
            (TODAY - 2, DAY_MS, 0),
            (TODAY - 1, 18 * HOUR, 0),
            (TODAY, 0, 0),
            (TODAY + 1, 0, 0),
            (TODAY + 2, 0, 0)
        ]
    );
    assert_eq!(marks(&c), []);
}

#[test]
fn the_sweep_bumps_each_page_that_loses_a_notice_or_a_draft() {
    let c = memory();
    let pages = [page(&c, "closed"), page(&c, "drafted"), page(&c, "quiet")];
    let old = NOW - 400 * DAY_MS - 1;
    let stale = NOW - 7 * DAY_MS - 1;
    c.execute_batch(&format!(
        "UPDATE status_pages SET version=10;
         INSERT INTO status_notices(id,page_id,kind,title,impact,starts_at,ends_at,published_at,created_at) VALUES
           (1,{a},'incident','Closed long ago','minor',{old},{old},{old},{old}),
           (2,{b},'incident','Still open','minor',{old},NULL,{old},{old}),
           (3,{c},'incident','Still open','minor',{old},NULL,{old},{old});
         INSERT INTO status_updates(id,notice_id,state,body,author_kind,author,created_at,published_at) VALUES
           (1,1,'resolved','Fixed.','person','ana',{old},{old}),
           (2,2,'investigating','Looking.','person','ana',{old},{old}),
           (3,2,'identified','A stale draft.','person','ana',{stale},NULL),
           (4,3,'investigating','Looking.','person','ana',{old},{old});",
        a = pages[0],
        b = pages[1],
        c = pages[2],
    ))
    .unwrap();
    retention::prune(&c, NOW, i64::MAX, AMPLE).unwrap();
    let versions: Vec<(i64, i64)> = c
        .prepare("SELECT id, version FROM status_pages ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(versions, [(pages[0], 11), (pages[1], 11), (pages[2], 10)]);
    assert_eq!(count(&c, "SELECT count(*) FROM status_updates"), 2);
}

#[test]
fn a_component_with_history_fills_the_days_below_the_oldest_row_without_a_gap() {
    let c = memory();
    page(&c, "status");
    page(&c, "partners");
    let m = monitor(&c, "api", 60, NOW - 40 * DAY_MS);
    checks(&c, m, NOW - 40 * DAY_MS, NOW, HOUR);
    component(&c, "status", m, NOW - 2 * DAY_MS, false);
    roll(&c, NOW, AMPLE).unwrap();
    assert_eq!(rows(&c, m), [(TODAY - 2, 0, 0), (TODAY - 1, 0, 0)]);
    // A component with history moves the start 27 days earlier. One batch
    // fills the ten days below the oldest row, newest first, and the
    // deletes keep 30 days, which reach before the oldest day to roll.
    component(&c, "partners", m, NOW, true);
    let held = roll(&c, NOW, Duration::ZERO).unwrap();
    assert_eq!(held, NOW - KEEP_MS);
    assert_eq!(rows(&c, m)[0].0, TODAY - 12);
    assert_eq!(rows(&c, m).len(), 12);
    assert_eq!(oldest_due(&c, NOW).unwrap(), Some(Day(TODAY - 29)));
    roll(&c, NOW, AMPLE).unwrap();
    let r = rows(&c, m);
    assert_eq!((r.len(), r[0].0), (29, TODAY - 29));
    assert!(r.iter().all(|r| (r.1, r.2) == (0, 0)), "{r:?}");
    assert_eq!(oldest_due(&c, NOW).unwrap(), None);
}

#[test]
fn a_failed_rollup_is_undone_and_the_sweep_goes_on() {
    let c = memory();
    page(&c, "status");
    let m = monitor(&c, "api", 60, NOW - 40 * DAY_MS);
    component(&c, "status", m, NOW - 2 * DAY_MS, false);
    checks(&c, m, NOW - 40 * DAY_MS, NOW, HOUR);
    let h = heartbeat(&c, "backup", NOW - 40 * DAY_MS);
    monitors::ping(&c, h, NOW - 2 * HOUR, false).unwrap();
    c.execute_batch(&format!(
        "INSERT INTO status_reroll VALUES({m},{});
         CREATE TRIGGER no_rows BEFORE INSERT ON status_daily
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        TODAY - 35
    ))
    .unwrap();
    monitors::sweep(&c, NOW).unwrap();
    // The rollup's delete of the old mark is undone, the late heartbeat
    // has its incident, and no check went, not even past 30 days.
    assert_eq!(marks(&c), [(m, TODAY - 35)]);
    assert_eq!(count(&c, "SELECT count(*) FROM status_daily"), 0);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM incidents WHERE resolved_at IS NULL"
        ),
        1
    );
    assert_eq!(count(&c, "SELECT count(*) FROM checks"), 40 * 24 + 2);
}

#[test]
fn a_resolved_incident_marks_each_day_it_spans_that_rolled_early() {
    let c = memory();
    page(&c, "status");
    let h = heartbeat(&c, "backup", NOW - 3 * DAY_MS);
    component(&c, "status", h, NOW - 2 * DAY_MS, false);
    monitors::ping(&c, h, NOW - 2 * DAY_MS, false).unwrap();
    // A clock two days ahead rolls today and tomorrow early, with no
    // incident.
    roll(&c, NOW + 2 * DAY_MS, AMPLE).unwrap();
    assert_eq!(rows(&c, h)[2..], [(TODAY, 0, 0), (TODAY + 1, 0, 0)]);
    // Back on time, the heartbeat is late at 14:00 and pinged again on
    // the day after tomorrow at 06:00, with no ping in between.
    monitors::sweep(&c, NOW + HOUR).unwrap();
    assert_eq!(marks(&c), [(h, TODAY)]);
    let six = Day(TODAY + 2).start() + 6 * HOUR;
    monitors::ping(&c, h, six, false).unwrap();
    assert_eq!(marks(&c), [(h, TODAY), (h, TODAY + 1)]);
    roll(&c, Day(TODAY + 2).end() + CLOSE_MS, AMPLE).unwrap();
    assert_eq!(
        rows(&c, h)[2..],
        [
            (TODAY, 0, 10 * HOUR),
            (TODAY + 1, 0, DAY_MS),
            (TODAY + 2, 0, 6 * HOUR)
        ]
    );
    assert_eq!(marks(&c), []);
}

#[path = "rollup_live_tests.rs"]
mod live;

#[test]
fn a_component_over_a_tcp_or_dns_monitor_counts_its_gaps_as_an_http_one_does() {
    let c = memory();
    page(&c, "status");
    let http = monitor(&c, "api", 10, NOW - 3 * DAY_MS);
    let tcp = tcp_monitor(&c, "db", 10, NOW - 3 * DAY_MS);
    let dns = dns_monitor(&c, "dns", 10, NOW - 3 * DAY_MS);
    for m in [http, tcp, dns] {
        component(&c, "status", m, NOW - 2 * DAY_MS, false);
        // Checked through yesterday's morning, then nothing until now.
        checks(
            &c,
            m,
            Day(TODAY - 2).start(),
            Day(TODAY - 1).start() + 6 * HOUR,
            10 * MIN,
        );
    }
    roll(&c, NOW, AMPLE).unwrap();
    assert_eq!(rows(&c, tcp), rows(&c, http));
    assert_eq!(rows(&c, dns), rows(&c, http));
    // The 5 minutes before the first check at 00:05 are unseen, and
    // yesterday the time from 06:05, one interval past the last check at
    // 05:55, to the end of the day.
    assert_eq!(
        rows(&c, tcp),
        [(TODAY - 2, 5 * MIN, 0), (TODAY - 1, 18 * HOUR - 5 * MIN, 0)]
    );
}
