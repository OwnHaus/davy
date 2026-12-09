//! The end check of the status page plan: the request path of the page,
//! the JSON and the feed reads nothing from the database. The cache's two
//! connections count every step SQLite runs on them, so a read anywhere
//! on that path, from a cached statement or a new one, shows in the
//! count, where `StatusCache::reads` counts only the notice pages.

use super::*;
use crate::{
    ledger::Who,
    monitor::{CheckUrl, Expect, NewMonitor, Target, store as monitors},
    status::{
        DAY_MS, Effect, Impact, Kind, NoticeState, Slug, Text,
        store::{NewComponent, NewNotice, NewPage, add_component, add_page, draft_notice, publish},
    },
    store,
};
use axum::{
    body::{Body, to_bytes},
    http::Request as Http,
};
use rusqlite::Connection;
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tower::ServiceExt;

/// The time the cache reads, fixed.
const NOW: i64 = 1_790_000_000_000;
const MAIN: &str = "davy.example";

/// `data`'s store, adding each SQLite VM step run on it to `steps`.
fn counted(data: &Path, steps: &Arc<AtomicU64>) -> Connection {
    let mut c = store::open(data).unwrap();
    let n = Arc::clone(steps);
    let count = move || {
        n.fetch_add(1, Ordering::Relaxed);
        false
    };
    c.progress_handler(1, Some(count)).unwrap();
    c
}

/// Page `acme` with one component and one published incident, whose ID
/// it returns.
fn seed(c: &Connection) -> i64 {
    store::create_project(c, "shop").unwrap();
    let target = Target::Http(crate::monitor::http::HttpTarget::get(
        CheckUrl::parse("https://shop.example/health").unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    let m = NewMonitor::new("shop health", target, Some(Duration::from_mins(1))).unwrap();
    let monitor = monitors::add(c, 1, &m, NOW - 2 * DAY_MS).unwrap().id;
    let page = NewPage {
        slug: Slug::parse("acme").unwrap(),
        title: Text::parse("Acme").unwrap(),
        host: None,
    };
    add_page(c, NOW - DAY_MS, MAIN, &page).unwrap().unwrap();
    let n = NewComponent {
        page: Slug::parse("acme").unwrap(),
        monitor,
        name: Text::parse("Checkout").unwrap(),
        group: None,
        description: None,
        position: None,
        with_history: true,
    };
    let component = add_component(c, NOW - DAY_MS, &n).unwrap().unwrap();
    let notice = NewNotice {
        page: Slug::parse("acme").unwrap(),
        kind: Kind::Incident,
        title: Text::parse("Slow checkout").unwrap(),
        impact: Impact::Minor,
        components: vec![(component, Effect::DegradedPerformance)],
        state: NoticeState::Investigating,
        body: Text::parse("Looking.").unwrap(),
        window: None,
        started: None,
    };
    let who = Who::Person("ann@acme.com".to_owned());
    let d = draft_notice(c, &who, NOW - 60_000, &notice)
        .unwrap()
        .unwrap();
    publish(c, &who, NOW - 60_000, d.draft, &d.digest, false)
        .unwrap()
        .unwrap();
    d.notice
}

/// Sends `method path` with `headers` and returns the status, the body
/// read to its end.
async fn send(app: &Router, method: &str, path: &str, headers: &[(&str, &str)]) -> u16 {
    let mut request = Http::builder()
        .method(method)
        .uri(path)
        .header("host", MAIN);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    to_bytes(response.into_body(), usize::MAX).await.unwrap();
    status
}

#[tokio::test]
async fn the_page_the_json_and_the_feed_read_nothing_from_the_database() {
    let data = crate::test_support::scratch("status-reads");
    let db = store::open(&data).unwrap();
    let notice = seed(&db);
    let steps = Arc::new(AtomicU64::new(0));
    let public = url::Url::parse(&format!("https://{MAIN}/")).unwrap();
    let (pages, notices) = (counted(&data, &steps), counted(&data, &steps));
    let cache = StatusCache::new(pages, notices, public, Box::new(|| NOW));
    cache.refresh().await.unwrap();
    // Behind the layer, a request that reaches the router answers 418.
    let teapot = Router::new().fallback(|| async { StatusCode::IM_A_TEAPOT });
    let app = layer(teapot, Arc::clone(&cache));
    let served = cache.on_slug("acme").unwrap().unwrap();
    let r = &served.rendered;
    let before = steps.load(Ordering::Relaxed);
    assert!(before > 0, "the count counts the refresh");
    for (path, body) in [
        ("/status/acme", &r.html),
        ("/status/acme/status.json", &r.json),
        ("/status/acme/feed.atom", &r.feed),
    ] {
        for (method, headers, status) in [
            ("GET", vec![("accept-encoding", "gzip")], 200),
            ("GET", vec![], 200),
            ("GET", vec![("accept-encoding", "br, gzip;q=0.5")], 200),
            ("HEAD", vec![("accept-encoding", "gzip")], 200),
            ("HEAD", vec![], 200),
            (
                "GET",
                vec![
                    ("accept-encoding", "gzip"),
                    ("if-none-match", body.etag_gz.as_str()),
                ],
                304,
            ),
            ("GET", vec![("if-none-match", body.etag.as_str())], 304),
            ("GET", vec![("if-none-match", "\"stale\"")], 200),
        ] {
            let got = send(&app, method, path, &headers).await;
            assert_eq!(got, status, "{method} {path} {headers:?}");
        }
    }
    assert_eq!(
        steps.load(Ordering::Relaxed),
        before,
        "the page, the JSON and the feed ran SQLite"
    );
    assert_eq!(cache.reads(), 0);
    // The count sees reads: a notice page reads its notice once.
    let path = format!("/status/acme/incidents/{notice}");
    assert_eq!(send(&app, "GET", &path, &[]).await, 200);
    let read = steps.load(Ordering::Relaxed);
    assert!(read > before, "a notice page reads the database");
    assert_eq!(cache.reads(), 1);
    assert_eq!(send(&app, "GET", &path, &[]).await, 200);
    assert_eq!(steps.load(Ordering::Relaxed), read, "the notice is kept");
}
