use super::*;
use crate::{
    ledger::Who,
    monitor::{CheckUrl, Expect, NewMonitor, Target, store as monitors},
    status::{
        DAY_MS, Impact, Kind, NoticeState, Slug, Text,
        rollup::{CLOSE_MS, roll},
        store::{
            NewComponent, NewNotice, NewPage, NewUpdate, add_component, add_page, draft_notice,
            draft_update, publish,
        },
    },
};
use rusqlite::params;
use std::time::Duration;

/// 2026-12-07T13:00:00Z, day 20,794.
const NOW: i64 = 1_796_648_400_000;
const TODAY: i64 = 20_794;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

/// A store at the newest schema with the project `shop`, id 1, and the
/// page `acme`, made 40 days ago.
fn memory() -> (Connection, i64) {
    let mut c = Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let p = NewPage {
        slug: Slug::parse("acme").unwrap(),
        title: Text::parse("Acme").unwrap(),
        host: None,
    };
    let page = add_page(&c, NOW - 40 * DAY_MS, "davy.acme.com", &p)
        .unwrap()
        .unwrap();
    (c, page)
}

/// An HTTP monitor of project `project` checked every 10 minutes, made
/// 40 days ago, in state `state`.
fn monitor(c: &Connection, project: i64, name: &str, state: &str) -> i64 {
    let target = Target::Http(crate::monitor::http::HttpTarget::get(
        CheckUrl::parse("https://shop.example/health").unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    let m = NewMonitor::new(name, target, Some(Duration::from_mins(10))).unwrap();
    let id = monitors::add(c, project, &m, NOW - 40 * DAY_MS).unwrap().id;
    c.execute(
        "UPDATE monitors SET state=?2 WHERE id=?1",
        params![id, state],
    )
    .unwrap();
    id
}

/// Monitor `monitor` as component `name` of `acme`, added at `added`.
fn component(c: &Connection, monitor: i64, name: &str, added: i64, with_history: bool) -> i64 {
    let n = NewComponent {
        page: Slug::parse("acme").unwrap(),
        monitor,
        name: Text::parse(name).unwrap(),
        group: None,
        description: None,
        position: None,
        with_history,
    };
    add_component(c, added, &n).unwrap().unwrap()
}

/// Passed checks of `monitor` every 10 minutes from 5 past `from` to `to`.
fn checks(c: &Connection, monitor: i64, from: i64, to: i64) {
    c.execute(
        "WITH RECURSIVE t(at) AS (SELECT ?2 UNION ALL SELECT at+?4 FROM t WHERE at+?4<?3)
         INSERT INTO checks(monitor_id,at,ok) SELECT ?1, at, 1 FROM t",
        params![monitor, from + 5 * MIN, to, 10 * MIN],
    )
    .unwrap();
    c.execute(
        "UPDATE monitors SET first_check_at=min(coalesce(first_check_at,?2),?2) WHERE id=?1",
        params![monitor, from + 5 * MIN],
    )
    .unwrap();
}

fn incident(c: &Connection, monitor: i64, from: i64, to: Option<i64>) {
    c.execute(
        "INSERT INTO incidents(monitor_id,started_at,resolved_at,reason) VALUES(?1,?2,?3,'status 500')",
        params![monitor, from, to],
    )
    .unwrap();
}

fn ana() -> Who {
    Who::Person("ana@acme.com".to_owned())
}

fn notice(kind: Kind, title: &str, components: Vec<(i64, Effect)>) -> NewNotice {
    NewNotice {
        page: Slug::parse("acme").unwrap(),
        kind,
        title: Text::parse(title).unwrap(),
        impact: Impact::Minor,
        components,
        state: match kind {
            Kind::Incident => NoticeState::Investigating,
            Kind::Maintenance => NoticeState::Scheduled,
        },
        body: Text::parse("We are on it.").unwrap(),
        window: None,
        started: None,
    }
}

/// Publishes `n` as Ana at `at` and returns the notice's id.
fn published(c: &Connection, n: &NewNotice, at: i64) -> i64 {
    let p = draft_notice(c, &ana(), at, n).unwrap().unwrap();
    publish(c, &ana(), at, p.draft, &p.digest, false)
        .unwrap()
        .unwrap()
        .notice
}

fn resolved(c: &Connection, notice: i64, at: i64) {
    let u = NewUpdate {
        notice,
        state: NoticeState::Resolved,
        body: Text::parse("Fixed.").unwrap(),
        change: crate::status::Change::default(),
    };
    let p = draft_update(c, &ana(), at, &u).unwrap().unwrap();
    publish(c, &ana(), at, p.draft, &p.digest, false)
        .unwrap()
        .unwrap();
}

fn seen(c: &Connection, page: i64, now: i64) -> View {
    view(c, page, now).unwrap().unwrap()
}

/// The bar letters of a component, oldest first, from day `from` on.
fn letters(s: &Shown, from: i64) -> String {
    s.bars
        .iter()
        .filter(|b| b.day.0 >= from)
        .map(|b| b.letter.as_char())
        .collect()
}

#[test]
fn drafts_never_show() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let api = component(&c, m, "API", NOW - 2 * HOUR, false);
    checks(&c, m, Day(TODAY).start(), NOW);
    let major = notice(Kind::Incident, "Down", vec![(api, Effect::MajorOutage)]);
    draft_notice(&c, &ana(), NOW, &major).unwrap().unwrap();
    let v = seen(&c, page, NOW);
    assert_eq!(v.state, ComponentState::Operational);
    assert_eq!(letters(&v.components[0], TODAY), "u");
    assert_eq!((v.notices.len(), v.feed.len()), (0, 0));
    let slow = notice(
        Kind::Incident,
        "Slow",
        vec![(api, Effect::DegradedPerformance)],
    );
    let id = published(&c, &slow, NOW - HOUR);
    let u = NewUpdate {
        notice: id,
        state: NoticeState::Resolved,
        body: Text::parse("Fixed.").unwrap(),
        change: crate::status::Change::default(),
    };
    draft_update(&c, &ana(), NOW, &u).unwrap().unwrap();
    let v = seen(&c, page, NOW);
    assert_eq!(v.state, ComponentState::DegradedPerformance);
    let titles: Vec<&str> = v.notices.iter().map(|n| n.title.as_str()).collect();
    assert_eq!(titles, ["Slow"]);
    assert_eq!(v.notices[0].state, NoticeState::Investigating);
    assert_eq!(
        (v.notices[0].updates.len(), v.notices[0].updates_total),
        (1, 1)
    );
    assert_eq!(v.feed.len(), 1);
    assert_eq!(v.updated, NOW - HOUR);
}

#[test]
fn each_monitor_state_gives_its_component_state() {
    let (c, page) = memory();
    for state in ["pending", "up", "failing", "down"] {
        let m = monitor(&c, 1, state, state);
        component(&c, m, state, NOW, false);
    }
    let v = seen(&c, page, NOW);
    let states: Vec<ComponentState> = v.components.iter().map(|s| s.state).collect();
    assert_eq!(
        states,
        [
            ComponentState::NoData,
            ComponentState::Operational,
            ComponentState::Operational,
            ComponentState::MajorOutage
        ]
    );
    assert_eq!(v.state, ComponentState::MajorOutage);
}

#[test]
fn the_page_state_gives_its_words_and_indicator() {
    use ComponentState as S;
    let cases: [(&[S], &str, &str); 7] = [
        (&[], "No data yet", "none"),
        (&[S::NoData, S::NoData], "No data yet", "none"),
        (
            &[S::NoData, S::Operational],
            "All systems operational",
            "none",
        ),
        (
            &[S::Operational, S::UnderMaintenance],
            "Under maintenance",
            "maintenance",
        ),
        (
            &[S::UnderMaintenance, S::DegradedPerformance],
            "Degraded performance",
            "minor",
        ),
        (
            &[S::PartialOutage, S::DegradedPerformance],
            "Partial outage",
            "major",
        ),
        (
            &[S::MajorOutage, S::PartialOutage, S::NoData],
            "Major outage",
            "critical",
        ),
    ];
    for (states, words, indicator) in cases {
        let s = page_state(states.iter().copied());
        assert_eq!((s.words(), s.indicator()), (words, indicator), "{states:?}");
    }
}

#[test]
fn a_slug_by_hand_an_sdk_monitor_and_a_project_going_show_no_data() {
    let (c, page) = memory();
    crate::store::create_project(&c, "old").unwrap();
    let ms = [
        monitor(&c, 1, "jobs", "down"),
        monitor(&c, 1, "web", "down"),
        monitor(&c, 2, "old", "down"),
    ];
    for (i, m) in ms.iter().enumerate() {
        component(&c, *m, &format!("C{i}"), NOW - 2 * HOUR, false);
        checks(&c, *m, Day(TODAY).start(), NOW);
        incident(&c, *m, NOW - HOUR, None);
    }
    c.execute_batch(&format!(
        "UPDATE monitors SET slug='jobs' WHERE id={};
         UPDATE monitors SET source='sdk' WHERE id={};
         INSERT INTO removed_projects(id,slug,removed_at) VALUES(2,'old',{NOW});",
        ms[0], ms[1]
    ))
    .unwrap();
    let v = seen(&c, page, NOW);
    let states: Vec<ComponentState> = v.components.iter().map(|s| s.state).collect();
    assert_eq!(states, [ComponentState::NoData; 3]);
    assert_eq!(v.state, ComponentState::NoData);
    for open in &v.components[..2] {
        assert!(open.bars.iter().all(|b| b.letter == Letter::Nothing));
        assert_eq!((open.bars.len(), open.uptime), (90, None));
    }
    // A project going keeps the bars its checks drew.
    assert_eq!(letters(&v.components[2], TODAY), "M");
    // Down 60 of the 775 minutes seen, the 5 before the first check unseen.
    assert_eq!(v.components[2].uptime, Some(9225));
    // Nothing those monitors did moves the time the page changed.
    assert_eq!(v.updated, NOW - 2 * HOUR);
}

#[test]
fn a_running_maintenance_shows_over_a_down_monitor_and_an_incident_over_it() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "down");
    let api = component(&c, m, "API", NOW - 2 * HOUR, false);
    let mut work = notice(
        Kind::Maintenance,
        "Upgrade",
        vec![(api, Effect::UnderMaintenance)],
    );
    work.window = Some((NOW - HOUR, NOW + HOUR));
    published(&c, &work, NOW - 2 * HOUR);
    let v = seen(&c, page, NOW);
    assert_eq!(v.state, ComponentState::UnderMaintenance);
    assert_eq!(v.notices[0].state, NoticeState::InProgress);
    assert_eq!(
        seen(&c, page, NOW - 90 * MIN).notices[0].state,
        NoticeState::Scheduled
    );
    assert_eq!(
        seen(&c, page, NOW + HOUR).notices[0].state,
        NoticeState::Completed
    );
    assert_eq!(
        seen(&c, page, NOW + HOUR).state,
        ComponentState::MajorOutage
    );
    let slow = notice(Kind::Incident, "Slow", vec![(api, Effect::PartialOutage)]);
    published(&c, &slow, NOW);
    assert_eq!(seen(&c, page, NOW).state, ComponentState::PartialOutage);
}

#[test]
fn an_incident_colors_the_days_it_was_open_and_no_percentage() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let api = component(&c, m, "API", NOW, true);
    checks(&c, m, Day(TODAY - 4).start(), NOW);
    let mut cut = notice(Kind::Incident, "Cut", vec![(api, Effect::PartialOutage)]);
    cut.started = Some(Day(TODAY - 2).start() + HOUR);
    let id = published(&c, &cut, Day(TODAY - 2).start() + 2 * HOUR);
    let v = seen(&c, page, NOW);
    assert_eq!(v.components[0].state, ComponentState::PartialOutage);
    assert_eq!(letters(&v.components[0], TODAY - 4), "uuMMM");
    assert_eq!(v.components[0].uptime, Some(10_000));
    resolved(&c, id, Day(TODAY - 1).start() + 2 * HOUR);
    let v = seen(&c, page, NOW);
    assert_eq!(v.components[0].state, ComponentState::Operational);
    assert_eq!(letters(&v.components[0], TODAY - 4), "uuMMu");
    assert_eq!(v.notices[0].state, NoticeState::Resolved);
}

#[test]
fn a_page_shows_open_notices_first_then_those_closed_in_14_days() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let api = component(&c, m, "API", NOW - 30 * DAY_MS, false);
    let open = |title: &str, at: i64| {
        let n = notice(
            Kind::Incident,
            title,
            vec![(api, Effect::DegradedPerformance)],
        );
        published(&c, &n, at)
    };
    let old = open("Old", NOW - 20 * DAY_MS);
    resolved(&c, old, NOW - 15 * DAY_MS);
    let week = open("Last week", NOW - 10 * DAY_MS);
    resolved(&c, week, NOW - 9 * DAY_MS);
    open("Still open", NOW - 5 * DAY_MS);
    let blip = open("Blip", NOW - HOUR);
    resolved(&c, blip, NOW - MIN);
    let v = seen(&c, page, NOW);
    let titles: Vec<&str> = v.notices.iter().map(|n| n.title.as_str()).collect();
    assert_eq!(titles, ["Still open", "Blip", "Last week"]);
    let feed: Vec<(&str, NoticeState)> = v
        .feed
        .iter()
        .map(|f| (f.title.as_str(), f.said.state))
        .take(3)
        .collect();
    assert_eq!(
        feed,
        [
            ("Blip", NoticeState::Resolved),
            ("Blip", NoticeState::Investigating),
            ("Still open", NoticeState::Investigating)
        ]
    );
    assert_eq!(v.feed.len(), 7);
    assert_eq!(v.updated, NOW - MIN);
}

#[test]
fn a_day_without_a_row_or_marked_again_is_read_live_never_as_up() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    component(&c, m, "API", NOW, true);
    checks(&c, m, Day(TODAY - 4).start(), NOW);
    incident(
        &c,
        m,
        Day(TODAY - 2).start() + HOUR,
        Some(Day(TODAY - 2).start() + 3 * HOUR),
    );
    incident(
        &c,
        m,
        Day(TODAY - 3).start() + HOUR,
        Some(Day(TODAY - 3).start() + 2 * HOUR),
    );
    // Rows that say up: TODAY-3 marked to roll again, TODAY-2 missing.
    c.execute_batch(&format!(
        "INSERT INTO status_daily VALUES({m},{},0,0),({m},{},0,0),({m},{},0,0);
         INSERT INTO status_reroll VALUES({m},{});",
        TODAY - 4,
        TODAY - 3,
        TODAY - 1,
        TODAY - 3
    ))
    .unwrap();
    let v = seen(&c, page, NOW);
    let api = &v.components[0];
    assert_eq!(letters(api, TODAY - 4), "uMMuu");
    let down: Vec<i64> = api.bars[85..].iter().map(Bar::down_min).collect();
    assert_eq!(down, [0, 60, 120, 0, 0]);
}

#[test]
fn a_day_all_maintenance_shows_w_and_counts_in_no_uptime() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let api = component(&c, m, "API", NOW, true);
    checks(&c, m, Day(TODAY - 3).start(), NOW);
    let day = Day(TODAY - 2);
    incident(&c, m, day.start() + HOUR, Some(day.start() + 5 * HOUR));
    let mut work = notice(
        Kind::Maintenance,
        "Move",
        vec![(api, Effect::UnderMaintenance)],
    );
    work.window = Some((day.start(), day.end()));
    published(&c, &work, NOW);
    let v = seen(&c, page, NOW);
    assert_eq!(letters(&v.components[0], TODAY - 3), "uwuu");
    assert_eq!(v.components[0].bars[87].down_min(), 240);
    assert_eq!(v.components[0].uptime, Some(10_000));
}

#[test]
fn the_value_at_23_59_equals_the_row_stored_after_midnight() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let day = Day(TODAY - 1);
    component(&c, m, "API", day.start(), false);
    checks(&c, m, day.start(), NOW);
    incident(&c, m, day.start() + HOUR, Some(day.start() + 2 * HOUR));
    let before = seen(&c, page, day.end() - 1).components[0].bars[89];
    let after_midnight = day.end() + CLOSE_MS + MIN;
    roll(&c, after_midnight, Duration::from_hours(1)).unwrap();
    let row: (i64, i64) = c
        .query_row(
            "SELECT unseen_ms, down_ms FROM status_daily WHERE monitor_id=?1 AND day=?2",
            params![m, day.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // The 5 minutes before the first check are unseen.
    assert_eq!(row, (5 * MIN, HOUR));
    let after = seen(&c, page, after_midnight).components[0].bars[88];
    assert_eq!(after.day, before.day);
    assert_eq!(
        (before.letter, before.down_min(), uptime(&[before])),
        (Letter::Major, 60, Some(9581))
    );
    assert_eq!(
        (after.letter, after.down_min(), uptime(&[after])),
        (before.letter, before.down_min(), uptime(&[before]))
    );
}

/// Ten windows planned ahead are open and start later than any incident,
/// and an open incident still shows.
#[test]
fn ten_scheduled_maintenances_leave_an_open_incident_on_the_page() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let api = component(&c, m, "API", NOW - 30 * DAY_MS, false);
    for week in 1..=10 {
        let mut work = notice(
            Kind::Maintenance,
            &format!("Window {week}"),
            vec![(api, Effect::UnderMaintenance)],
        );
        let from = NOW + week * 7 * DAY_MS;
        work.window = Some((from, from + HOUR));
        published(&c, &work, NOW - DAY_MS);
    }
    let n = notice(
        Kind::Incident,
        "Checkout is failing",
        vec![(api, Effect::MajorOutage)],
    );
    published(&c, &n, NOW - HOUR);
    let v = seen(&c, page, NOW);
    assert_eq!(v.state, ComponentState::MajorOutage);
    let titles: Vec<&str> = v.notices.iter().map(|n| n.title.as_str()).collect();
    assert_eq!(
        titles,
        [
            "Checkout is failing",
            "Window 1",
            "Window 2",
            "Window 3",
            "Window 4",
            "Window 5",
            "Window 6",
            "Window 7",
            "Window 8",
            "Window 9"
        ]
    );
}

/// Of eleven windows planned ahead, the one cut is the furthest away, and
/// the running one comes first.
#[test]
fn the_next_maintenance_is_shown_before_later_ones() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let api = component(&c, m, "API", NOW - 30 * DAY_MS, false);
    for week in 0..=10 {
        let mut work = notice(
            Kind::Maintenance,
            &format!("Window {week}"),
            vec![(api, Effect::UnderMaintenance)],
        );
        let from = NOW - HOUR + week * 7 * DAY_MS;
        work.window = Some((from, from + 2 * HOUR));
        published(&c, &work, NOW - DAY_MS);
    }
    let v = seen(&c, page, NOW);
    let titles: Vec<String> = v.notices.iter().map(|n| n.title.clone()).collect();
    let expected: Vec<String> = (0..10).map(|w| format!("Window {w}")).collect();
    assert_eq!(titles, expected);
}

#[path = "view_kept_tests.rs"]
mod kept;
