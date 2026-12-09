use super::*;
use crate::{
    ledger::Who,
    monitor::{CheckUrl, Expect, NewMonitor, Target, store as monitors},
    status::{
        DAY_MS, Effect, Impact, Kind, NoticeState, Slug, Text, fixture,
        json::base,
        store::{
            NewComponent, NewNotice, NewPage, NewUpdate, add_component, add_page, draft_notice,
            draft_update, publish,
        },
        view,
    },
};
use rusqlite::{Connection, params};
use std::time::Duration;
use url::Url;

const NOW: i64 = fixture::NOW;
const MIN: i64 = fixture::MIN;

#[test]
fn the_usual_page_stays_in_its_budget() {
    let v = fixture::usual();
    let r = Rendered::build(&v, &base(v.host.as_deref(), &v.slug, None).unwrap()).unwrap();
    assert!(r.html.gzip.len() < 15 * 1024, "{}", r.html.gzip.len());
    assert!(r.bytes() < 300 * 1024, "{}", r.bytes());
}

#[test]
fn a_page_at_every_limit_stays_in_its_budget() {
    let v = fixture::bounds();
    assert_eq!(v.components.len(), 100);
    let r = Rendered::build(&v, &base(v.host.as_deref(), &v.slug, None).unwrap()).unwrap();
    assert!(
        r.html.plain.len() > 2_000_000,
        "the fixture is at the bounds"
    );
    assert!(r.bytes() < 7_500_000, "{}", r.bytes());
}

#[test]
fn a_body_has_a_strong_etag_per_encoding() {
    let b = Body::new(b"hello".to_vec()).unwrap();
    let hex = blake3::hash(b"hello").to_hex();
    assert_eq!(b.etag, format!("\"{}\"", &hex[..16]));
    assert_eq!(b.etag_gz, format!("\"{}-gz\"", &hex[..16]));
    let mut plain = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&b.gzip[..]), &mut plain).unwrap();
    assert_eq!(plain, b"hello");
    assert_eq!(b.bytes(), 5 + b.gzip.len() + 18 + 21);
    assert_ne!(Body::new(b"hellp".to_vec()).unwrap().etag, b.etag);
}

const MARKERS: [&str; 6] = [
    "mon-name-q7",
    "url-host-q7",
    "reason-q7",
    "draft-title-q7",
    "draft-body-q7",
    "author-q7",
];

fn who() -> Who {
    Who::Person("author-q7@acme.com".to_owned())
}

/// A store with page `acme`: one component over a monitor whose name, URL
/// and incident reason hold markers, a published incident, a draft
/// notice and a draft update on the published one.
fn leaky() -> (Connection, i64, i64, i64) {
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
    let target = Target::Http(crate::monitor::http::HttpTarget::get(
        CheckUrl::parse("https://url-host-q7.example/health?k=url-host-q7").unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    let m = NewMonitor::new("mon-name-q7", target, Some(Duration::from_mins(10))).unwrap();
    let m = monitors::add(&c, 1, &m, NOW - 40 * DAY_MS).unwrap().id;
    c.execute(
        "UPDATE monitors SET state='down', first_check_at=?2 WHERE id=?1",
        params![m, NOW - 2 * DAY_MS],
    )
    .unwrap();
    c.execute(
        "INSERT INTO incidents(monitor_id,started_at,reason) VALUES(?1,?2,'reason-q7 status 500')",
        params![m, NOW - 30 * MIN],
    )
    .unwrap();
    let n = NewComponent {
        page: Slug::parse("acme").unwrap(),
        monitor: m,
        name: Text::parse("API").unwrap(),
        group: None,
        description: None,
        position: None,
        with_history: false,
    };
    let api = add_component(&c, NOW - DAY_MS, &n).unwrap().unwrap();
    let (open, draft) = notices(&c, api);
    (c, page, open, draft)
}

fn incident(title: &str, body: &str, api: i64) -> NewNotice {
    NewNotice {
        page: Slug::parse("acme").unwrap(),
        kind: Kind::Incident,
        title: Text::parse(title).unwrap(),
        impact: Impact::Major,
        components: vec![(api, Effect::MajorOutage)],
        state: NoticeState::Investigating,
        body: Text::parse(body).unwrap(),
        window: None,
        started: None,
    }
}

/// The published incident and the draft notice, and a draft update on
/// the first.
fn notices(c: &Connection, api: i64) -> (i64, i64) {
    let p = draft_notice(
        c,
        &who(),
        NOW - 20 * MIN,
        &incident("API down", "Looking.", api),
    )
    .unwrap()
    .unwrap();
    let open = publish(c, &who(), NOW - 20 * MIN, p.draft, &p.digest, false)
        .unwrap()
        .unwrap()
        .notice;
    let u = NewUpdate {
        notice: open,
        state: NoticeState::Identified,
        body: Text::parse("draft-body-q7").unwrap(),
        change: crate::status::Change::default(),
    };
    draft_update(c, &who(), NOW - 10 * MIN, &u)
        .unwrap()
        .unwrap();
    let hidden = incident("draft-title-q7", "draft-body-q7", api);
    let d = draft_notice(c, &who(), NOW - 5 * MIN, &hidden)
        .unwrap()
        .unwrap();
    (open, d.notice)
}

#[test]
fn no_body_of_a_status_route_leaks_a_monitor_or_a_draft() {
    let (c, page, open, draft) = leaky();
    let v = view::view(&c, page, NOW).unwrap().unwrap();
    assert_eq!(v.notices.len(), 1, "the published incident is shown");
    let public = Url::parse("https://davy.acme.com").unwrap();
    let links = base(v.host.as_deref(), &v.slug, Some(&public)).unwrap();
    let rendered = Rendered::build(&v, &links).unwrap();
    let own = view::notice(&c, page, open, NOW).unwrap().unwrap();
    assert!(view::notice(&c, page, draft, NOW).unwrap().is_none());
    let mut bodies = vec![html::notice_page(&v, &own, &links).unwrap()];
    for body in [&rendered.html, &rendered.json, &rendered.feed] {
        bodies.push(String::from_utf8(body.plain.to_vec()).unwrap());
    }
    for body in &bodies {
        assert!(body.contains("API down"));
        for marker in MARKERS {
            assert!(!body.contains(marker), "{marker} leaked");
        }
    }
}
