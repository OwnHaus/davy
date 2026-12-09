use super::*;
use crate::{
    ledger::Who,
    monitor::{
        CheckUrl, Expect, NewMonitor, Target,
        checkin::MonitorSlug,
        edit::{self, Edit},
        store as monitors,
    },
    status::{Effect, Impact, Kind, NoticeState},
};
use std::time::Duration;

/// 2026-12-07T13:00:00Z, day 20,794.
pub(super) const NOW: i64 = 1_796_648_400_000;
pub(super) const TODAY: i64 = 20_794;
pub(super) const PUBLIC: &str = "davy.acme.com";

/// A store at the newest schema with the project `shop`, id 1.
pub(super) fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    c
}

pub(super) fn slug(s: &str) -> Slug {
    Slug::parse(s).unwrap()
}

pub(super) fn text<const N: usize>(s: &str) -> Text<N> {
    Text::parse(s).unwrap()
}

pub(super) fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// An HTTP monitor of project 1 checked every minute, made at `now`.
pub(super) fn http(c: &Connection, name: &str, now: i64) -> i64 {
    let target = Target::Http(crate::monitor::http::HttpTarget::get(
        CheckUrl::parse("https://shop.example/health").unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    let m = NewMonitor::new(name, target, Some(Duration::from_mins(1))).unwrap();
    monitors::add(c, 1, &m, now).unwrap().id
}

fn heartbeat(c: &Connection, name: &str, slug: Option<&str>) -> i64 {
    let target = Target::Heartbeat {
        grace: Duration::from_mins(5),
        slug: slug.map(|s| MonitorSlug::parse(s).unwrap()),
    };
    let m = NewMonitor::new(name, target, Some(Duration::from_hours(1))).unwrap();
    monitors::add(c, 1, &m, NOW).unwrap().id
}

pub(super) fn new_page(s: &str) -> NewPage {
    NewPage {
        slug: slug(s),
        title: text("Acme"),
        host: None,
    }
}

/// Page `s` with one component per name, each over a new HTTP monitor.
/// Returns the page's id and the components' ids.
pub(super) fn page_with(c: &Connection, s: &str, names: &[&str]) -> (i64, Vec<i64>) {
    let page = add_page(c, NOW, PUBLIC, &new_page(s)).unwrap().unwrap();
    let components = names
        .iter()
        .map(|name| {
            let monitor = http(c, name, NOW);
            add_component(c, NOW, &component(s, monitor, name))
                .unwrap()
                .unwrap()
        })
        .collect();
    (page, components)
}

pub(super) fn component(page: &str, monitor: i64, name: &str) -> NewComponent {
    NewComponent {
        page: slug(page),
        monitor,
        name: text(name),
        group: None,
        description: None,
        position: None,
        with_history: false,
    }
}

pub(super) fn version(c: &Connection, page: i64) -> i64 {
    c.query_row(
        "SELECT version FROM status_pages WHERE id=?1",
        [page],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn a_page_takes_its_feed_tag_from_its_host_or_the_public_host_once() {
    let c = memory();
    let host = StatusHost::parse("status.acme.com", PUBLIC).unwrap();
    let with_host = NewPage {
        host: Some(host),
        ..new_page("acme")
    };
    add_page(&c, NOW, PUBLIC, &with_host).unwrap().unwrap();
    add_page(&c, NOW, "Davy.Acme.com", &new_page("beta"))
        .unwrap()
        .unwrap();
    let tags: Vec<(String, String)> = pages(&c)
        .unwrap()
        .into_iter()
        .map(|p| (p.slug.as_str().to_owned(), p.feed_tag))
        .collect();
    assert_eq!(
        tags,
        [
            ("acme".to_owned(), "status.acme.com,2026-12-07".to_owned()),
            ("beta".to_owned(), "davy.acme.com,2026-12-07".to_owned()),
        ]
    );
    let moved = PageEdit {
        host: Some(Some(StatusHost::parse("www.acme.com", PUBLIC).unwrap())),
        ..PageEdit::default()
    };
    edit_page(&c, NOW, &slug("acme"), &moved).unwrap().unwrap();
    let acme = &pages(&c).unwrap()[0];
    assert_eq!(acme.host.as_ref().unwrap().as_str(), "www.acme.com");
    assert_eq!(acme.feed_tag, "status.acme.com,2026-12-07");
    assert_eq!(acme.version, 1);
}

#[test]
fn a_data_directory_holds_twenty_pages_each_with_its_own_slug_and_host() {
    let c = memory();
    for i in 0..MAX_PAGES {
        add_page(&c, NOW, PUBLIC, &new_page(&format!("p{i}")))
            .unwrap()
            .unwrap();
    }
    assert_eq!(
        add_page(&c, NOW, PUBLIC, &new_page("more")).unwrap(),
        Err("a data directory holds at most 20 status pages".to_owned())
    );
    c.execute("DELETE FROM status_pages WHERE slug='p0'", [])
        .unwrap();
    assert_eq!(
        add_page(&c, NOW, PUBLIC, &new_page("p1")).unwrap(),
        Err("there is a status page p1 already".to_owned())
    );
    let host = StatusHost::parse("status.acme.com", PUBLIC).unwrap();
    let edit = PageEdit {
        host: Some(Some(host.clone())),
        ..PageEdit::default()
    };
    edit_page(&c, NOW, &slug("p1"), &edit).unwrap().unwrap();
    let taken = NewPage {
        host: Some(host),
        ..new_page("p0")
    };
    assert_eq!(
        add_page(&c, NOW, PUBLIC, &taken).unwrap(),
        Err("status.acme.com shows the page p1 already".to_owned())
    );
    assert_eq!(
        edit_page(&c, NOW, &slug("p2"), &edit).unwrap(),
        Err("status.acme.com shows the page p1 already".to_owned())
    );
    assert_eq!(edit_page(&c, NOW, &slug("p1"), &edit).unwrap(), Ok(()));
    assert_eq!(
        edit_page(&c, NOW, &slug("nope"), &edit).unwrap(),
        Err("no status page nope".to_owned())
    );
}

#[test]
fn two_connections_at_the_page_limit_make_one_page() {
    let data = crate::test_support::scratch("status-limit");
    let c = crate::store::open(&data).unwrap();
    for i in 0..MAX_PAGES - 1 {
        add_page(&c, NOW, PUBLIC, &new_page(&format!("p{i}")))
            .unwrap()
            .unwrap();
    }
    let go = std::sync::Arc::new(std::sync::Barrier::new(2));
    let writers: Vec<_> = ["left", "right"]
        .into_iter()
        .map(|name| {
            let (data, go) = (data.clone(), go.clone());
            std::thread::spawn(move || {
                let c = crate::store::open(&data).unwrap();
                go.wait();
                let what = about_page(&slug(name), "added the page");
                recorded(&c, &Who::Cli, NOW, "status_page_add", what, |c| {
                    add_page(c, NOW, PUBLIC, &new_page(name))
                })
                .unwrap()
            })
        })
        .collect();
    let mut results: Vec<Refused<i64>> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    results.sort_by_key(Result::is_err);
    assert!(results[0].is_ok(), "{results:?}");
    assert_eq!(
        results[1],
        Err("a data directory holds at most 20 status pages".to_owned())
    );
    assert_eq!(count(&c, "SELECT count(*) FROM status_pages"), MAX_PAGES);
    // Both are in the ledger, the refused one as an error.
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM ledger WHERE action='status_page_add' AND outcome='error'"
        ),
        1
    );
}

#[test]
fn a_page_holds_a_hundred_components_each_monitor_once() {
    let c = memory();
    let (page, _) = page_with(&c, "acme", &[]);
    for i in 0..MAX_COMPONENTS {
        let monitor = http(&c, &format!("m{i}"), NOW);
        add_component(&c, NOW, &component("acme", monitor, "API"))
            .unwrap()
            .unwrap();
    }
    let one_more = http(&c, "more", NOW);
    assert_eq!(
        add_component(&c, NOW, &component("acme", one_more, "API")).unwrap(),
        Err("a status page holds at most 100 components".to_owned())
    );
    assert_eq!(
        add_component(&c, NOW, &component("acme", 1, "API again")).unwrap(),
        Err("monitor 1 is on the page acme already, as component 1".to_owned())
    );
    assert_eq!(
        add_component(&c, NOW, &component("acme", 9_999, "API")).unwrap(),
        Err("no monitor 9999".to_owned())
    );
    let positions: Vec<i64> = components(&c, page)
        .unwrap()
        .iter()
        .take(3)
        .map(|k| k.position)
        .collect();
    assert_eq!(positions, [0, 1, 2]);
}

#[test]
fn a_monitor_that_takes_check_ins_cannot_be_a_component() {
    let c = memory();
    page_with(&c, "acme", &[]);
    let refused = |id: i64| {
        format!(
            "monitor {id} takes check-ins from anyone who holds its project's DSN, which ships \
             inside browser bundles, so it cannot be on a status page"
        )
    };
    let slugged = heartbeat(&c, "nightly", Some("nightly"));
    assert_eq!(
        add_component(&c, NOW, &component("acme", slugged, "Jobs")).unwrap(),
        Err(refused(slugged))
    );
    let sdk = heartbeat(&c, "sdk", None);
    c.execute("UPDATE monitors SET source='sdk' WHERE id=?1", [sdk])
        .unwrap();
    assert_eq!(
        add_component(&c, NOW, &component("acme", sdk, "Jobs")).unwrap(),
        Err(refused(sdk))
    );
    let pinged = heartbeat(&c, "backup", None);
    assert!(
        add_component(&c, NOW, &component("acme", pinged, "Backups"))
            .unwrap()
            .is_ok()
    );
    assert_eq!(count(&c, "SELECT count(*) FROM status_components"), 1);
}

#[test]
fn a_component_history_starts_today_or_twenty_nine_days_back() {
    let c = memory();
    page_with(&c, "acme", &[]);
    let (a, b) = (http(&c, "a", NOW), http(&c, "b", NOW));
    add_component(&c, NOW, &component("acme", a, "A"))
        .unwrap()
        .unwrap();
    let older = NewComponent {
        with_history: true,
        position: Some(7),
        group: Some(text("Edge")),
        description: Some(text("What the shop calls")),
        ..component("acme", b, "B")
    };
    add_component(&c, NOW, &older).unwrap().unwrap();
    let rows: Vec<(i64, i64, Option<String>)> = components(&c, 1)
        .unwrap()
        .into_iter()
        .map(|k| {
            (
                k.history_from.0,
                k.position,
                k.group.map(|g| g.as_str().to_owned()),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [(TODAY, 0, None), (TODAY - 29, 7, Some("Edge".to_owned()))]
    );
}

#[test]
fn a_component_edit_keeps_what_it_does_not_name() {
    let c = memory();
    let (page, ids) = page_with(&c, "acme", &["API"]);
    let before = version(&c, page);
    let e = ComponentEdit {
        group: Some(Some(text("Core"))),
        description: Some(Some(text("The public API"))),
        ..ComponentEdit::default()
    };
    edit_component(&c, NOW, ids[0], &e).unwrap().unwrap();
    let e = ComponentEdit {
        name: Some(text("Public API")),
        description: Some(None),
        position: Some(4),
        ..ComponentEdit::default()
    };
    edit_component(&c, NOW, ids[0], &e).unwrap().unwrap();
    let k = &components(&c, page).unwrap()[0];
    assert_eq!(k.name.as_str(), "Public API");
    assert_eq!(k.group.as_ref().map(Text::as_str), Some("Core"));
    assert_eq!(k.description, None);
    assert_eq!(k.position, 4);
    assert_eq!(version(&c, page), before + 2);
    assert_eq!(
        edit_component(&c, NOW, 99, &e).unwrap(),
        Err("no component 99".to_owned())
    );
}

#[test]
fn removing_the_last_component_of_a_monitor_takes_its_history() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    add_page(&c, NOW, PUBLIC, &new_page("beta"))
        .unwrap()
        .unwrap();
    let on_beta = add_component(&c, NOW, &component("beta", 1, "API"))
        .unwrap()
        .unwrap();
    c.execute_batch(
        "INSERT INTO status_daily VALUES(1,20790,0,0),(1,20791,0,0);
         INSERT INTO status_reroll VALUES(1,20790);",
    )
    .unwrap();
    remove_component(&c, NOW, ids[0]).unwrap().unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM status_daily"), 2);
    remove_page(&c, &slug("beta")).unwrap().unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM status_daily"), 0);
    assert_eq!(count(&c, "SELECT count(*) FROM status_reroll"), 0);
    assert_eq!(
        remove_component(&c, NOW, on_beta).unwrap(),
        Err(format!("no component {on_beta}"))
    );
    assert_eq!(
        remove_page(&c, &slug("beta")).unwrap(),
        Err("no status page beta".to_owned())
    );
}

#[test]
fn monitor_add_and_edit_every_write_the_interval_of_their_time() {
    let c = memory();
    let id = http(&c, "API", NOW);
    let every = |c: &Connection| -> Vec<(i64, i64)> {
        c.prepare("SELECT since, every_s FROM monitor_every WHERE monitor_id=?1 ORDER BY since")
            .unwrap()
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(every(&c), [(NOW, 60)]);
    let later = NOW + 3_600_000;
    let slower = Edit {
        every: Some(Duration::from_mins(5)),
        ..Edit::default()
    };
    edit::edit(&c, id, &slower, later).unwrap();
    // The same interval again, or another field, writes no row.
    edit::edit(&c, id, &slower, later + 1).unwrap();
    let renamed = Edit {
        name: Some("Public API".to_owned()),
        ..Edit::default()
    };
    edit::edit(&c, id, &renamed, later + 2).unwrap();
    assert_eq!(every(&c), [(NOW, 60), (later, 300)]);
}

#[test]
fn monitor_edit_refuses_a_slug_for_a_monitor_behind_a_component() {
    let c = memory();
    let id = heartbeat(&c, "backup", None);
    for page in ["acme", "beta"] {
        add_page(&c, NOW, PUBLIC, &new_page(page)).unwrap().unwrap();
        add_component(&c, NOW, &component(page, id, "Backups"))
            .unwrap()
            .unwrap();
    }
    let slugged = Edit {
        slug: Some(Some(MonitorSlug::parse("backup").unwrap())),
        ..Edit::default()
    };
    let refused = edit::edit(&c, id, &slugged, NOW).unwrap_err().to_string();
    assert_eq!(
        refused,
        format!(
            "monitor {id} is a component of the status pages acme, beta, and a monitor with a \
             slug takes check-ins from anyone who holds its project's DSN. Remove the \
             components first"
        )
    );
    let other = heartbeat(&c, "other", None);
    assert!(edit::edit(&c, other, &slugged, NOW).is_ok());
}

#[test]
fn every_write_is_in_the_ledger_with_its_author() {
    let c = memory();
    let what = about_page(&slug("acme"), "added the page");
    recorded(&c, &Who::Cli, NOW, "status_page_add", what, |c| {
        add_page(c, NOW, PUBLIC, &new_page("acme"))
    })
    .unwrap()
    .unwrap();
    let what = about_page(&slug("acme"), "added the page");
    let refused = recorded(&c, &Who::Cli, NOW, "status_page_add", what, |c| {
        add_page(c, NOW, PUBLIC, &new_page("acme"))
    })
    .unwrap();
    assert_eq!(
        refused,
        Err("there is a status page acme already".to_owned())
    );
    let rows: Vec<(i64, String, String, String, String)> = c
        .prepare("SELECT at, actor_kind, target, outcome, summary FROM ledger ORDER BY id")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let target = "status page acme".to_owned();
    assert_eq!(
        rows,
        [
            (
                NOW,
                "cli".to_owned(),
                target.clone(),
                "done".to_owned(),
                "added the page".to_owned()
            ),
            (
                NOW,
                "cli".to_owned(),
                target,
                "error".to_owned(),
                "added the page; there is a status page acme already".to_owned()
            ),
        ]
    );
    assert_eq!(quoted(&"x".repeat(50)), format!("\"{}…\"", "x".repeat(39)));
}

#[test]
fn a_refused_draft_leaves_no_row_behind() {
    let c = memory();
    let (page, ids) = page_with(&c, "acme", &["API"]);
    let before = version(&c, page);
    let n = NewNotice {
        page: slug("acme"),
        kind: Kind::Incident,
        title: text("Slow API"),
        impact: Impact::Minor,
        components: vec![
            (ids[0], Effect::DegradedPerformance),
            (999, Effect::MajorOutage),
        ],
        state: NoticeState::Investigating,
        body: text("We are looking into it."),
        window: None,
        started: None,
    };
    let what = about_page(&slug("acme"), "drafted an incident");
    let refused = recorded(&c, &Who::Cli, NOW, "status_draft", what, |c| {
        draft_notice(c, &Who::Cli, NOW, &n)
    })
    .unwrap();
    assert_eq!(refused, Err("component 999 is not on this page".to_owned()));
    assert_eq!(count(&c, "SELECT count(*) FROM status_notices"), 0);
    assert_eq!(count(&c, "SELECT count(*) FROM status_updates"), 0);
    assert_eq!(version(&c, page), before);
    assert_eq!(count(&c, "SELECT count(*) FROM ledger"), 1);
}
