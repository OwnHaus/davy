//! The status routes, sent through the whole server router with the web
//! UI, `/healthz` and ingest behind the layer, as `davy serve` builds it.

use super::*;
use crate::{
    accounts::{Email, Secret, hash_password, store as accounts},
    http::{App, Keys, body::Budget, health},
    ledger::Who,
    logs::store::LogQueue,
    monitor::{CheckUrl, Expect, NewMonitor, Target, store as monitors},
    status::{
        DAY_MS, Effect, Impact, Kind as Notice, NoticeState, Slug, StatusHost, Text,
        store::{
            NewComponent, NewNotice, NewPage, PageEdit, add_component, add_page, draft_notice,
            edit_page, publish,
        },
    },
    store,
};
use axum::{
    body::{Body, to_bytes},
    http::Request as Http,
    routing::any,
};
use rusqlite::{Connection, params};
use std::{
    sync::atomic::{AtomicI64, Ordering},
    time::Duration,
};
use tower::ServiceExt;

/// The time the cache reads, fixed.
const NOW: i64 = 1_790_000_000_000;
const MAIN: &str = "davy.example";
/// The host of page `acme`.
const HOST: &str = "status.acme.com";

struct Site {
    app: Router,
    cache: Arc<StatusCache>,
    db: Connection,
    monitor: i64,
    /// The component of page `acme`, then of page `beta`.
    components: [i64; 2],
    /// The time the cache reads, [`NOW`] until a test moves it.
    clock: Arc<AtomicI64>,
    _writer: store::Writer,
}

struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }

    fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }
}

/// The server router with page `acme` on [`HOST`] and page `beta`
/// without a host, each with one component over the same HTTP monitor,
/// "Checkout" and "Login", refreshed once.
async fn site() -> Site {
    site_at(MAIN).await
}

/// [`site`] with the public URL on host `main`.
async fn site_at(main: &str) -> Site {
    let data = crate::test_support::scratch("status");
    let db = store::open(&data).unwrap();
    let writer = store::Writer::start(store::open(&data).unwrap(), 1);
    let budget = Budget::new(32 << 20);
    let public = url::Url::parse(&format!("https://{main}/")).unwrap();
    let ui = crate::ui::serve(
        &data,
        writer.ui.clone(),
        budget.clone(),
        &public,
        crate::retention::Defaults::default(),
        crate::usage::Shared::default(),
        None,
        None,
    )
    .unwrap();
    let beat = crate::beat::Beat::default;
    let health = health::Health::new(store::open(&data).unwrap(), beat(), beat(), beat());
    let mcp = Router::new().route("/mcp", any(|| async { "mcp" }));
    let admin = ui.merge(health::routes(health)).merge(mcp);
    let app = App {
        budget,
        keys: Arc::new(Keys::new(store::open(&data).unwrap())),
        sender: writer.sender.clone(),
        logs: LogQueue::bounded(1, 1 << 20).0,
        sourcemaps: Arc::new(crate::sourcemaps::Store::open(Path::new(
            "target/no-sourcemaps",
        ))),
        usage: crate::usage::Counter::default(),
        traces: crate::http::Traces::new(
            crate::traces::store::TraceQueue::bounded(
                1,
                1 << 20,
                crate::traces::store::floor::Floor::default(),
            )
            .0,
        ),
    };
    let (pages, notices) = (store::open(&data).unwrap(), store::open(&data).unwrap());
    let clock = Arc::new(AtomicI64::new(NOW));
    let time = Arc::clone(&clock);
    let read = Box::new(move || time.load(Ordering::Relaxed));
    let cache = StatusCache::new(pages, notices, public, read);
    let (monitor, components) = seed(&db);
    cache.refresh().await.unwrap();
    Site {
        app: layer(crate::http::router(app, admin), Some(Arc::clone(&cache))),
        cache,
        db,
        monitor,
        components,
        clock,
        _writer: writer,
    }
}

fn slug(s: &str) -> Slug {
    Slug::parse(s).unwrap()
}

/// Pages `acme` and `beta`, the monitor and the pages' components.
fn seed(c: &Connection) -> (i64, [i64; 2]) {
    store::create_project(c, "shop").unwrap();
    let target = Target::Http {
        url: CheckUrl::parse("https://shop.example/health").unwrap(),
        expect: Expect::Status,
        timeout: Duration::from_secs(10),
    };
    let m = NewMonitor::new("shop health", target, Some(Duration::from_mins(1))).unwrap();
    let monitor = monitors::add(c, 1, &m, NOW - 2 * DAY_MS).unwrap().id;
    for (name, host) in [("acme", Some(HOST)), ("beta", None)] {
        let page = NewPage {
            slug: slug(name),
            title: Text::parse(&format!("{name} title")).unwrap(),
            host: host.map(|h| StatusHost::parse(h, MAIN).unwrap()),
        };
        add_page(c, NOW - DAY_MS, MAIN, &page).unwrap().unwrap();
    }
    let component = |page: &str, name: &str| {
        let n = NewComponent {
            page: slug(page),
            monitor,
            name: Text::parse(name).unwrap(),
            group: None,
            description: None,
            position: None,
            with_history: false,
        };
        add_component(c, NOW - DAY_MS, &n).unwrap().unwrap()
    };
    (
        monitor,
        [component("acme", "Checkout"), component("beta", "Login")],
    )
}

fn who() -> Who {
    Who::Person("ann@acme.com".to_owned())
}

impl Site {
    /// A notice titled `title` on page `acme`, or `beta` with `other`,
    /// published unless `draft`.
    fn notice(&self, other: bool, title: &str, draft: bool) -> i64 {
        notice(
            &self.db,
            other,
            self.components[usize::from(other)],
            title,
            draft,
        )
    }
}

fn notice(c: &Connection, other: bool, component: i64, title: &str, draft: bool) -> i64 {
    let n = NewNotice {
        page: slug(if other { "beta" } else { "acme" }),
        kind: Notice::Incident,
        title: Text::parse(title).unwrap(),
        impact: Impact::Major,
        components: vec![(component, Effect::MajorOutage)],
        state: NoticeState::Investigating,
        body: Text::parse("Looking.").unwrap(),
        window: None,
        started: None,
    };
    let d = draft_notice(c, &who(), NOW - 60_000, &n).unwrap().unwrap();
    if !draft {
        publish(c, &who(), NOW - 60_000, d.draft, &d.digest, false)
            .unwrap()
            .unwrap();
    }
    d.notice
}

impl Site {
    async fn send(&self, method: &str, uri: &str, headers: &[(&str, &str)]) -> Reply {
        let mut request = Http::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        Reply {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            body: to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        }
    }

    async fn get(&self, host: &str, path: &str) -> Reply {
        self.send("GET", path, &[("host", host)]).await
    }
}

/// Asserts the headers of a refusal no cache keeps.
fn refused(r: &Reply, status: u16, what: &str) {
    assert_eq!(r.status, status, "{what}");
    assert_eq!(r.header("cache-control"), "no-store", "{what}");
    assert_eq!(r.header("vary"), "Accept-Encoding", "{what}");
    assert_eq!(r.header("x-content-type-options"), "nosniff", "{what}");
}

#[tokio::test]
async fn a_write_shows_after_an_awaited_refresh() {
    let s = site().await;
    assert!(
        s.get(MAIN, "/status/acme")
            .await
            .text()
            .contains("acme title")
    );
    let edit = PageEdit {
        title: Some(Text::parse("Acme shop").unwrap()),
        host: None,
    };
    edit_page(&s.db, NOW, &slug("acme"), &edit)
        .unwrap()
        .unwrap();
    assert!(s.get(HOST, "/").await.text().contains("acme title"));
    s.cache.refresh().await.unwrap();
    for (host, path) in [(MAIN, "/status/acme"), (HOST, "/")] {
        let page = s.get(host, path).await.text();
        assert!(page.contains("Acme shop") && !page.contains("acme title"));
    }
    let json = s.get(HOST, "/status.json").await.text();
    assert!(json.contains("Acme shop"), "{json}");
}

#[tokio::test]
async fn status_routes_carry_their_headers_and_every_other_route_no_store() {
    let s = site().await;
    let kinds = [
        ("/", "text/html; charset=utf-8", PAGE_CACHE, ""),
        ("/status.json", "application/json", PAGE_CACHE, "*"),
        (
            "/feed.atom",
            "application/atom+xml; charset=utf-8",
            FEED_CACHE,
            "*",
        ),
    ];
    for (path, kind, cache_control, cors) in kinds {
        let r = s.get(HOST, path).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.header("content-type"), kind);
        assert_eq!(r.header("cache-control"), cache_control);
        assert_eq!(r.header("access-control-allow-origin"), cors);
        assert_eq!(r.header("vary"), "Accept-Encoding");
        assert_eq!(r.header("x-content-type-options"), "nosniff");
        assert_eq!(r.header("referrer-policy"), "no-referrer");
        assert_eq!(r.header("content-length"), r.body.len().to_string());
        assert!(r.headers.get("server").is_none() && r.headers.get("set-cookie").is_none());
        let csp = if path == "/" {
            crate::status::html::csp()
        } else {
            NO_CSP
        };
        assert_eq!(r.header("content-security-policy"), csp);
    }
    for path in ["/healthz", "/api/heartbeat/no-such-token", "/ui/api/me"] {
        let r = s.get(MAIN, path).await;
        assert_eq!(r.header("cache-control"), "no-store", "{path}");
    }
    let r = s.send("POST", "/v1/logs", &[("host", MAIN)]).await;
    assert_eq!(r.header("cache-control"), "no-store");
}

#[tokio::test]
async fn each_encoding_has_its_tag_and_a_matching_one_gets_304() {
    let s = site().await;
    let rendered = Arc::clone(&s.cache.on_host(HOST).flatten().unwrap().rendered);
    let plain = s.get(HOST, "/").await;
    assert_eq!(plain.body, rendered.html.plain);
    assert_eq!(plain.header("etag"), rendered.html.etag);
    assert_eq!(plain.header("content-encoding"), "");
    let gzip = [("host", HOST), ("accept-encoding", "br;q=1, gzip;q=0.5")];
    let gz = s.send("GET", "/", &gzip).await;
    assert_eq!(gz.body, rendered.html.gzip);
    assert_eq!(gz.header("etag"), rendered.html.etag_gz);
    assert_eq!(gz.header("content-encoding"), "gzip");
    assert_eq!(gz.header("vary"), "Accept-Encoding");
    let refused = [("host", HOST), ("accept-encoding", "gzip;q=0, deflate")];
    assert_eq!(s.send("GET", "/", &refused).await.body, rendered.html.plain);
    for (encoding, etag, status) in [
        ("identity", rendered.html.etag.as_str(), 304),
        ("gzip", rendered.html.etag_gz.as_str(), 304),
        ("gzip", rendered.html.etag.as_str(), 200),
        ("identity", "*", 304),
    ] {
        let listed = if etag == "*" {
            etag.to_owned()
        } else {
            format!("\"other\", W/{etag}")
        };
        let headers = [
            ("host", HOST),
            ("accept-encoding", encoding),
            ("if-none-match", &listed),
        ];
        let r = s.send("GET", "/", &headers).await;
        assert_eq!(r.status, status, "{encoding} {etag}");
        assert_eq!(r.header("vary"), "Accept-Encoding");
        if status == 304 {
            assert_eq!(r.body, Vec::<u8>::new());
            assert_eq!(r.header("cache-control"), PAGE_CACHE);
        }
    }
    let head = s.send("HEAD", "/", &[("host", HOST)]).await;
    assert_eq!(head.status, 200);
    assert_eq!(head.body, Vec::<u8>::new());
    assert_eq!(
        head.header("content-length"),
        rendered.html.plain.len().to_string()
    );
    assert_eq!(head.header("etag"), rendered.html.etag);
}

#[tokio::test]
async fn a_status_host_reaches_nothing_but_its_page() {
    let s = site().await;
    let other = [
        ("GET", "/ui/"),
        ("GET", "/ui/api/me"),
        ("POST", "/mcp"),
        ("GET", "/mcp"),
        ("GET", "/healthz"),
        ("POST", "/api/1/envelope/"),
        ("POST", "/v1/logs"),
        ("POST", "/v1/traces"),
        ("GET", "/api/heartbeat/x"),
        ("GET", "/status/acme"),
        ("GET", "/status/beta"),
        ("GET", "/confirm/x"),
    ];
    for (method, path) in other {
        let r = s.send(method, path, &[("host", HOST)]).await;
        refused(&r, 404, path);
    }
    let upper = s
        .send("GET", "/", &[("host", "Status.Acme.COM.:8080")])
        .await;
    assert_eq!(upper.status, 200);
    assert_eq!(s.get(MAIN, "/mcp").await.text(), "mcp");
    assert_ne!(s.get(MAIN, "/healthz").await.status, 404);
}

#[tokio::test]
async fn a_status_path_without_one_host_gets_400() {
    let s = site().await;
    let two = [("host", MAIN), ("host", HOST)];
    for path in ["/status/acme", "/status/nope", "/status"] {
        refused(&s.send("GET", path, &two).await, 400, path);
        refused(&s.send("GET", path, &[]).await, 400, path);
        let garbled = [("host", "a b")];
        refused(&s.send("GET", path, &garbled).await, 400, path);
    }
    // Any other path goes to the router as before.
    assert_ne!(s.send("GET", "/healthz", &two).await.status, 400);
}

#[tokio::test]
async fn each_refusal_answers_as_the_table_says() {
    let s = site().await;
    let draft = s.notice(false, "Not yet", true);
    let other = s.notice(true, "Elsewhere", false);
    let open = s.notice(false, "Slow checkout", false);
    s.cache.refresh().await.unwrap();
    let long = format!("/status/acme/{}", "a".repeat(MAX_PATH));
    let cases: Vec<(&str, &str, String, u16)> = vec![
        ("GET", MAIN, "/status/nope".into(), 404),
        ("GET", MAIN, "/status/acme/".into(), 404),
        ("GET", MAIN, "/status/".into(), 404),
        ("GET", MAIN, "/status".into(), 404),
        ("GET", MAIN, "/status/acme/status.json/".into(), 404),
        ("GET", MAIN, "/status/acme/other".into(), 404),
        ("GET", MAIN, "/status/acme/incidents/".into(), 404),
        ("GET", MAIN, "/status/acme/incidents/abc".into(), 404),
        ("GET", MAIN, "/status/acme/incidents/-1".into(), 404),
        ("GET", MAIN, "/status/acme/incidents/+1".into(), 404),
        ("GET", MAIN, format!("/status/acme/incidents/0{open}"), 404),
        ("GET", MAIN, format!("/status/acme/incidents/{open}/"), 404),
        (
            "GET",
            MAIN,
            "/status/acme/incidents/99999999999999999999".into(),
            404,
        ),
        ("GET", MAIN, format!("/status/acme/incidents/{draft}"), 404),
        ("GET", MAIN, format!("/status/acme/incidents/{other}"), 404),
        ("GET", MAIN, long, 404),
        ("GET", HOST, format!("/{}", "a".repeat(MAX_PATH)), 404),
        ("GET", HOST, "/incidents/".into(), 404),
        ("POST", MAIN, "/status/acme".into(), 405),
        ("PUT", MAIN, "/status/acme/status.json".into(), 405),
        ("DELETE", HOST, "/".into(), 405),
        ("POST", HOST, "/".into(), 405),
        ("OPTIONS", HOST, "/feed.atom".into(), 405),
        ("POST", MAIN, "/status/nope".into(), 405),
    ];
    for (method, host, path, status) in &cases {
        let r = s.send(method, path, &[("host", host)]).await;
        refused(&r, *status, &format!("{method} {host}{path}"));
        if *status == 405 {
            assert_eq!(r.header("allow"), "GET, HEAD");
        }
    }
    let page = s.get(MAIN, "/status/acme").await;
    let queried = s.get(MAIN, "/status/acme?nocache=1&x=%00").await;
    assert_eq!((queried.status, &queried.body), (200, &page.body));
    let own = format!("/status/acme/incidents/{open}");
    assert!(s.get(MAIN, &own).await.text().contains("Slow checkout"));
    let rooted = s.get(HOST, &format!("/incidents/{open}")).await;
    assert_eq!(rooted.header("cache-control"), PAGE_CACHE);
    assert!(rooted.text().contains("Slow checkout"));
}

#[tokio::test]
async fn a_session_cookie_changes_nothing() {
    let s = site().await;
    let open = s.notice(false, "Slow checkout", false);
    s.cache.refresh().await.unwrap();
    let at = crate::time::now_ms();
    let invite = Secret::random().unwrap();
    let email = Email::parse("ann@acme.com").unwrap();
    accounts::add(&s.db, &email, &invite.hash(), at)
        .unwrap()
        .unwrap();
    let session = Secret::random().unwrap();
    let welcome = accounts::Change::Welcome {
        invite: invite.hash(),
        password: hash_password("correct horse battery").unwrap(),
        session: session.hash(),
        at,
    };
    assert_eq!(accounts::apply(&s.db, &welcome).unwrap(), Ok(()));
    let cookie = format!("{}={}", crate::ui::session::COOKIE, session.encode());
    let me = [("host", MAIN), ("cookie", cookie.as_str())];
    assert_eq!(s.send("GET", "/ui/api/me", &me).await.status, 200);
    let notice = format!("/status/acme/incidents/{open}");
    for (host, path) in [
        (MAIN, "/status/acme"),
        (MAIN, "/status/acme/status.json"),
        (MAIN, notice.as_str()),
        (HOST, "/"),
        (HOST, "/feed.atom"),
    ] {
        let bare = s.get(host, path).await;
        let signed = [("host", host), ("cookie", cookie.as_str())];
        let with = s.send("GET", path, &signed).await;
        assert_eq!((with.status, &with.body), (200, &bare.body), "{path}");
        assert_eq!(with.headers, bare.headers, "{path}");
        assert!(!with.header("vary").to_ascii_lowercase().contains("cookie"));
        assert!(with.headers.get("set-cookie").is_none());
    }
}

#[tokio::test]
async fn a_forged_host_changes_no_link() {
    let s = site().await;
    let open = s.notice(false, "Slow checkout", false);
    s.notice(true, "Elsewhere", false);
    s.cache.refresh().await.unwrap();
    for path in [
        "/status/acme".to_owned(),
        "/status/acme/feed.atom".to_owned(),
        format!("/status/acme/incidents/{open}"),
        "/status/beta".to_owned(),
        "/status/beta/feed.atom".to_owned(),
    ] {
        let honest = s.get(MAIN, &path).await;
        let forged = [
            ("host", "evil.example"),
            ("x-forwarded-host", "evil.example"),
            ("forwarded", "host=evil.example"),
        ];
        let r = s.send("GET", &path, &forged).await;
        assert_eq!(r.body, honest.body, "{path}");
        let absolute = s.get(MAIN, &format!("http://evil.example{path}")).await;
        assert_eq!(absolute.body, honest.body, "{path}");
        assert!(!r.text().contains("evil"), "{path}");
    }
    assert!(
        s.get(MAIN, "/status/acme/feed.atom")
            .await
            .text()
            .contains("https://status.acme.com/")
    );
    assert!(
        s.get(MAIN, "/status/beta/feed.atom")
            .await
            .text()
            .contains("https://davy.example/status/beta")
    );
    // A forwarded host is not the status host.
    let r = s
        .send("GET", "/", &[("host", MAIN), ("x-forwarded-host", HOST)])
        .await;
    assert_ne!(r.body, s.get(HOST, "/").await.body);
}

#[tokio::test]
async fn an_unknown_notice_id_costs_no_read() {
    let s = site().await;
    let draft = s.notice(false, "Not yet", true);
    let open = s.notice(false, "Slow checkout", false);
    s.cache.refresh().await.unwrap();
    for id in [open + 1000, draft, i64::MAX] {
        let r = s.get(HOST, &format!("/incidents/{id}")).await;
        assert_eq!(r.status, 404);
    }
    assert_eq!(s.cache.reads(), 0);
    let first = s.get(HOST, &format!("/incidents/{open}")).await;
    let again = s.get(MAIN, &format!("/status/acme/incidents/{open}")).await;
    assert_eq!((first.status, again.status), (200, 200));
    assert_eq!(first.body, again.body);
    assert_eq!(s.cache.reads(), 1, "the second is the LRU's");
}

#[tokio::test]
async fn a_removed_monitor_leaves_the_page() {
    let mut s = site().await;
    assert!(s.get(HOST, "/").await.text().contains("Checkout"));
    let tx = s.db.transaction().unwrap();
    crate::status::store::monitor_removed(&tx, s.monitor, NOW).unwrap();
    assert!(monitors::remove(&tx, s.monitor).unwrap());
    tx.commit().unwrap();
    s.cache.refresh().await.unwrap();
    for path in ["/", "/status.json"] {
        assert!(
            !s.get(HOST, path).await.text().contains("Checkout"),
            "{path}"
        );
    }
}

#[tokio::test]
async fn a_page_on_the_public_host_is_served_under_its_slug_only() {
    let s = site().await;
    s.db.execute(
        "UPDATE status_pages SET host=?1, version=version+1 WHERE slug='beta'",
        params![MAIN],
    )
    .unwrap();
    s.cache.refresh().await.unwrap();
    assert!(s.cache.on_host(MAIN).is_none());
    assert!(
        s.get(MAIN, "/status/beta")
            .await
            .text()
            .contains("beta title")
    );
    assert_eq!(s.get(MAIN, "/").await.status, 303, "the web UI's redirect");
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the held connection stands for four reads that take long"
)]
async fn a_fifth_notice_miss_waits_for_none_and_gets_503() {
    let s = site().await;
    let ids: Vec<i64> = (0..5)
        .map(|n| s.notice(false, &format!("Notice {n}"), false))
        .collect();
    s.cache.refresh().await.unwrap();
    let held = s.cache.hold_notice_reads();
    let mut reads = Vec::new();
    for id in &ids[..4] {
        let app = s.app.clone();
        let request = Http::get(format!("/incidents/{id}"))
            .header("host", HOST)
            .body(Body::empty())
            .unwrap();
        reads.push(tokio::spawn(app.oneshot(request)));
    }
    while s.cache.reading() < 4 {
        tokio::task::yield_now().await;
    }
    let fifth = s.get(HOST, &format!("/incidents/{}", ids[4])).await;
    refused(&fifth, 503, "the fifth miss");
    assert_eq!(fifth.header("retry-after"), "5");
    drop(held);
    for read in reads {
        assert_eq!(read.await.unwrap().unwrap().status(), 200);
    }
    assert_eq!(
        s.get(HOST, &format!("/incidents/{}", ids[4])).await.status,
        200
    );
}

#[tokio::test]
async fn without_the_flag_a_status_path_is_the_routers_404() {
    let data = crate::test_support::scratch("status-off");
    let writer = store::Writer::start(store::open(&data).unwrap(), 1);
    let app = App {
        budget: Budget::new(1 << 20),
        keys: Arc::new(Keys::new(store::open(&data).unwrap())),
        sender: writer.sender.clone(),
        logs: LogQueue::bounded(1, 1 << 20).0,
        sourcemaps: Arc::new(crate::sourcemaps::Store::open(Path::new(
            "target/no-sourcemaps",
        ))),
        usage: crate::usage::Counter::default(),
        traces: crate::http::Traces::new(
            crate::traces::store::TraceQueue::bounded(
                1,
                1 << 20,
                crate::traces::store::floor::Floor::default(),
            )
            .0,
        ),
    };
    let off = layer(crate::http::router(app, Router::new()), None);
    let request = Http::get("/status/acme")
        .header("host", MAIN)
        .body(Body::empty())
        .unwrap();
    let r = off.oneshot(request).await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(r.headers()["cache-control"], "no-store");
}

#[test]
fn request_host_reads_one_host_and_no_forwarded_one() {
    let host = |uri: &str, headers: &[(&str, &str)]| {
        let mut request = Http::builder().uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        crate::http::request_host(&request.body(()).unwrap())
    };
    let one = |h: &str| host("/", &[("host", h)]);
    assert_eq!(
        one("Status.Acme.COM:8080").as_deref(),
        Some("status.acme.com")
    );
    assert_eq!(one("status.acme.com.").as_deref(), Some("status.acme.com"));
    assert_eq!(one("[::1]:8000").as_deref(), Some("::1"));
    assert_eq!(one("a b"), None);
    assert_eq!(one(""), None);
    assert_eq!(host("/", &[]), None);
    assert_eq!(host("/", &[("host", "a.com"), ("host", "a.com")]), None);
    let forwarded = [
        ("host", "a.com"),
        ("x-forwarded-host", "b.com"),
        ("forwarded", "host=b.com"),
    ];
    assert_eq!(host("/", &forwarded).as_deref(), Some("a.com"));
    let absolute = host("http://B.com:1/x", &[("host", "a.com")]);
    assert_eq!(absolute.as_deref(), Some("b.com"));
}

#[path = "status_cache_tests.rs"]
mod cache_tests;
