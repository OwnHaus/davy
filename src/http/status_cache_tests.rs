//! What the status layer serves when requests go away, when rebuilds
//! fail and when the store changes under the cache without a `version`
//! bump, sent through the whole router as in `status_tests.rs`.

use super::*;
use crate::status::cache::STALE_MS;

impl Site {
    /// The JSON of page `acme`.
    async fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.get(HOST, "/status.json").await.text()).unwrap()
    }

    /// Moves the cache's clock to `at`.
    fn at(&self, at: i64) {
        self.clock.store(at, Ordering::Relaxed);
    }

    /// Removes monitor `monitor` with foreign keys off, so the components
    /// over it stay and every page that shows them fails to build.
    fn dangle(&self, monitor: i64) {
        self.db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        self.db
            .execute("DELETE FROM monitors WHERE id=?1", [monitor])
            .unwrap();
    }
}

fn request(id: i64) -> Http<Body> {
    Http::get(format!("/incidents/{id}"))
        .header("host", HOST)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the held connection stands for four reads that take long"
)]
async fn notice_misses_whose_requests_went_away_keep_their_permits_and_land() {
    let s = site().await;
    let ids: Vec<i64> = (0..5)
        .map(|n| s.notice(false, &format!("Notice {n}"), false))
        .collect();
    s.cache.refresh().await.unwrap();
    let before = s.cache.reads();
    let held = s.cache.hold_notice_reads();
    let mut gone = Vec::new();
    for &id in &ids[..4] {
        gone.push(tokio::spawn(s.app.clone().oneshot(request(id))));
    }
    while s.cache.reading() < 4 {
        tokio::task::yield_now().await;
    }
    // What hyper does to a handler whose client closed the connection.
    for request in gone {
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
    }
    assert_eq!(s.cache.reading(), 4, "the reads keep their permits");
    let fifth = s.get(HOST, &format!("/incidents/{}", ids[4])).await;
    refused(&fifth, 503, "a fifth miss while four reads run for no one");
    assert_eq!(fifth.header("retry-after"), "5");
    // Again for an id being read: it costs no read of its own.
    let again = tokio::spawn(s.app.clone().oneshot(request(ids[0])));
    drop(held);
    assert_eq!(again.await.unwrap().unwrap().status(), 200);
    for &id in &ids[..4] {
        assert_eq!(s.get(HOST, &format!("/incidents/{id}")).await.status, 200);
    }
    assert_eq!(s.cache.reads() - before, 4, "each read landed in the LRU");
    assert_eq!(s.cache.reading(), 0);
    let fifth = s.get(HOST, &format!("/incidents/{}", ids[4])).await;
    assert_eq!(fifth.status, 200);
    assert_eq!(s.cache.reads() - before, 5);
}

#[tokio::test]
async fn a_public_url_with_a_trailing_dot_keeps_the_web_ui_and_its_host() {
    const DOTTED: &str = "davy.example.com.";
    let s = site_at(DOTTED).await;
    for host in [DOTTED, "davy.example.com", "Davy.Example.Com."] {
        assert_eq!(s.get(host, "/ui/").await.status, 200, "web UI at {host}");
    }
    let public = url::Url::parse(&format!("https://{DOTTED}/")).unwrap();
    let public_host = crate::http::public_host(&public).unwrap();
    assert_eq!(public_host, "davy.example.com");
    assert!(StatusHost::parse("davy.example.com", &public_host).is_err());
    // A page stored with that host before, as an older Davy allowed.
    let page = NewPage {
        slug: slug("gamma"),
        title: Text::parse("gamma title").unwrap(),
        host: Some(StatusHost::parse("davy.example.com", MAIN).unwrap()),
    };
    add_page(&s.db, NOW, &public_host, &page).unwrap().unwrap();
    s.cache.refresh().await.unwrap();
    for host in [DOTTED, "davy.example.com"] {
        assert!(!s.get(host, "/").await.text().contains("gamma title"));
        assert_eq!(s.get(host, "/healthz").await.status, 200, "{host}");
        assert_eq!(s.get(host, "/ui/").await.status, 200, "{host}");
    }
    let gamma = s.get(DOTTED, "/status/gamma").await;
    assert!(gamma.text().contains("gamma title"));
    assert!(
        gamma
            .text()
            .contains("https://davy.example.com./status/gamma")
    );
}

#[tokio::test]
async fn a_project_marked_for_removal_shows_at_the_next_refresh() {
    let s = site().await;
    s.db.execute(
        "UPDATE monitors SET state='up', first_check_at=?2 WHERE id=?1",
        params![s.monitor, NOW - DAY_MS],
    )
    .unwrap();
    s.cache.refresh().await.unwrap();
    assert_eq!(s.json().await["components"][0]["status"], "operational");
    s.db.execute(
        "INSERT INTO removed_projects(id, slug, removed_at) VALUES (1, 'shop', ?1)",
        [NOW],
    )
    .unwrap();
    crate::status::store::project_changed(&s.db, 1, NOW).unwrap();
    s.cache.refresh().await.unwrap();
    assert_eq!(s.json().await["components"][0]["status"], "no_data");
}

#[tokio::test]
async fn a_removal_by_cascade_reads_the_notice_page_again() {
    let s = site().await;
    let id = s.notice(false, "Outage", false);
    s.cache.refresh().await.unwrap();
    let path = format!("/incidents/{id}");
    assert!(s.get(HOST, &path).await.text().contains("Checkout"));
    let version = || -> i64 {
        s.db.query_row(
            "SELECT version FROM status_pages WHERE slug='acme'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let (v0, reads) = (version(), s.cache.reads());
    // What the purge of a removed project does to the page.
    s.db.execute("DELETE FROM monitors WHERE id=?1", [s.monitor])
        .unwrap();
    s.cache.refresh().await.unwrap();
    assert_eq!(version(), v0, "a cascade bumps no version");
    assert!(!s.get(HOST, "/").await.text().contains("Checkout"));
    let notice = s.get(HOST, &path).await;
    assert_eq!(notice.status, 200);
    assert!(notice.text().contains("Outage"));
    assert!(!notice.text().contains("Checkout"));
    assert_eq!(s.cache.reads(), reads + 1);
}

#[tokio::test]
async fn a_page_whose_rebuilds_fail_is_served_for_an_hour_then_503() {
    let s = site().await;
    s.dangle(s.monitor);
    s.at(NOW + STALE_MS);
    assert!(s.cache.refresh().await.is_err());
    assert_eq!(
        s.get(HOST, "/").await.status,
        200,
        "an hour after the last good pass"
    );
    s.at(NOW + STALE_MS + 1);
    assert!(s.cache.minute().await.is_err());
    for (host, path) in [
        (HOST, "/"),
        (HOST, "/status.json"),
        (HOST, "/feed.atom"),
        (MAIN, "/status/acme"),
        (MAIN, "/status/beta/status.json"),
    ] {
        let r = s.get(host, path).await;
        refused(&r, 503, path);
        assert_eq!(r.header("retry-after"), "5", "{path}");
    }
    assert_eq!(s.get(HOST, "/healthz").await.status, 404);
    assert_eq!(s.get(MAIN, "/healthz").await.status, 200);
}

#[tokio::test]
async fn the_cache_warns_at_most_once_a_minute() {
    let s = site().await;
    assert!(s.cache.warn(format_args!("first")));
    assert!(!s.cache.warn(format_args!("second")));
    s.at(NOW + 59_999);
    assert!(!s.cache.warn(format_args!("within the minute")));
    s.at(NOW + 60_000);
    assert!(s.cache.warn(format_args!("a minute on")));
}

#[tokio::test]
async fn a_status_host_whose_page_is_not_built_reaches_nothing_else() {
    const GAMMA: &str = "status.gamma.com";
    let s = site().await;
    let page = NewPage {
        slug: slug("gamma"),
        title: Text::parse("gamma title").unwrap(),
        host: Some(StatusHost::parse(GAMMA, MAIN).unwrap()),
    };
    add_page(&s.db, NOW, MAIN, &page).unwrap().unwrap();
    let target = Target::Http(crate::monitor::http::HttpTarget::get(
        CheckUrl::parse("https://gamma.example/health").unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
    let m = NewMonitor::new("gamma health", target, Some(Duration::from_mins(1))).unwrap();
    let monitor = monitors::add(&s.db, 1, &m, NOW - DAY_MS).unwrap().id;
    let c = NewComponent {
        page: slug("gamma"),
        monitor,
        name: Text::parse("Gamma").unwrap(),
        group: None,
        description: None,
        position: None,
        with_history: false,
    };
    add_component(&s.db, NOW, &c).unwrap().unwrap();
    s.dangle(monitor);
    assert!(s.cache.refresh().await.is_err());
    for path in ["/healthz", "/ui/", "/mcp", "/api/0/envelope/"] {
        refused(&s.get(GAMMA, path).await, 404, path);
    }
    for (host, path) in [
        (GAMMA, "/"),
        (GAMMA, "/status.json"),
        (MAIN, "/status/gamma"),
    ] {
        refused(&s.get(host, path).await, 503, path);
    }
    assert!(s.get(HOST, "/").await.text().contains("acme title"));
}

#[tokio::test]
async fn a_rebuild_reads_only_the_checks_stored_since_the_last_pass() {
    let s = site().await;
    let yesterday = crate::status::Day(crate::status::Day::of(NOW).0 - 1);
    // A check each minute from yesterday's midnight to now.
    s.db.execute(
        "WITH RECURSIVE t(at) AS (SELECT ?2 UNION ALL SELECT at+60000 FROM t WHERE at+60000<?3)
         INSERT INTO checks(monitor_id,at,ok) SELECT ?1, at, 1 FROM t",
        params![s.monitor, yesterday.start(), NOW],
    )
    .unwrap();
    let rows = s.cache.check_rows();
    s.cache.minute().await.unwrap();
    assert_eq!(
        s.cache.check_rows() - rows,
        1440 + 854,
        "each check once, though both pages show the monitor"
    );
    s.cache.minute().await.unwrap();
    assert_eq!(s.cache.check_rows() - rows, 1440 + 854);
    // A check stored late, older than the last one fed.
    s.db.execute(
        "INSERT INTO checks(monitor_id,at,ok) VALUES(?1,?2,1)",
        params![s.monitor, NOW - 90_000],
    )
    .unwrap();
    s.cache.minute().await.unwrap();
    assert_eq!(
        s.cache.check_rows() - rows,
        1440 + 854 + 1 + 855,
        "today read again, once for both pages"
    );
}

/// A draft and a discard bump the page's `version` but show nothing new,
/// so a kept notice page stays kept. A publish of its notice makes it a
/// miss, and the draft's text shows only then.
#[tokio::test]
async fn drafts_keep_the_notice_pages_kept_and_a_publish_reads_its_page_again() {
    use crate::status::{
        Change,
        store::{NewUpdate, discard, draft_update},
    };
    let s = site().await;
    let id = s.notice(false, "Outage", false);
    s.cache.refresh().await.unwrap();
    let path = format!("/incidents/{id}");
    assert!(s.get(HOST, &path).await.text().contains("Looking."));
    let reads = s.cache.reads();
    let update = |body: &str| NewUpdate {
        notice: id,
        state: NoticeState::Identified,
        body: Text::parse(body).unwrap(),
        change: Change::default(),
    };
    for _ in 0..3 {
        let d = draft_update(&s.db, &who(), NOW, &update("Draft only."))
            .unwrap()
            .unwrap();
        discard(&s.db, &who(), d.draft).unwrap().unwrap();
        s.cache.refresh().await.unwrap();
        assert!(!s.get(HOST, &path).await.text().contains("Draft only."));
    }
    let kept = draft_update(&s.db, &who(), NOW, &update("Found it."))
        .unwrap()
        .unwrap();
    s.cache.refresh().await.unwrap();
    assert!(!s.get(HOST, &path).await.text().contains("Found it."));
    assert_eq!(s.cache.reads(), reads, "drafts and discards cost no read");
    publish(&s.db, &who(), NOW, kept.draft, &kept.digest, false)
        .unwrap()
        .unwrap();
    s.cache.refresh().await.unwrap();
    assert!(s.get(HOST, &path).await.text().contains("Found it."));
    assert_eq!(s.cache.reads(), reads + 1);
}
