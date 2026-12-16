//! The RDAP task against a local registry over TLS. The bootstrap names
//! the registry `rdap.example.org`, a name outside the special-use ones,
//! which the client resolves to loopback, so the task runs under
//! `Reach::Public` as it does in `davy serve`. Each step gets its `now`, so
//! no test waits on the clock.

use super::checkin_store_tests::ms;
use super::name::DomainName;
use super::rdap_store::DAY_MS;
use super::rdap_task::{Lazy, REDIRECTS, Step, TIMEOUT, Task, wait_of};
use super::rdap_testing::{Registry, json, raw};
use super::tls_testing::{Clock, Issued, leaf, leaf_ip, root, trusting};
use super::{CheckUrl, Expect, NewMonitor, Target, http::HttpTarget, store};
use crate::alert::Destination;
use crate::event::Timestamp;
use crate::net::{self, Follow, Reach};
use rusqlite::Connection;
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

pub(super) const HOST: &str = "rdap.example.org";
/// The time the TLS setup of the client reads, inside the test root's.
const TLS_NOW: &str = "2030-06-01T00:00:00";
/// The time of the task's first step: the registration of `example.com`
/// ends 21 days later, past the 30-day warning point.
pub(super) const NOW: &str = "2026-12-20T00:00:00Z";
pub(super) const ENDS: &str = "2027-01-10T00:00:00Z";
pub(super) const PATH: &str = "/com/domain/example.com";

/// A data directory with project 1 and a Slack channel, its writer, a
/// local registry, and a task whose bootstrap that registry serves.
pub(super) struct Rig {
    dir: PathBuf,
    pub c: Connection,
    writer: crate::store::Writer,
    pub root: Issued,
    pub registry: Registry,
    pub task: Task,
}

impl Rig {
    pub async fn new() -> Self {
        let dir = crate::test_support::scratch("rdap");
        let c = crate::store::open(&dir).unwrap();
        crate::store::create_project(&c, "shop").unwrap();
        let slack = Destination::Slack(CheckUrl::parse("https://hooks.example/x").unwrap());
        crate::alert::store::add(&c, Some(1), &slack, false, 0).unwrap();
        let writer = crate::store::Writer::start(crate::store::open(&dir).unwrap(), 8).unwrap();
        let root = root("RDAP Root");
        let leaf = leaf(&root, HOST, "2029-01-01T00:00:00", "2031-01-01T00:00:00");
        let registry = Registry::start(&[&leaf, &root]).await;
        let port = registry.port;
        let services = format!(
            r#"[[["com","net"],["https://{HOST}:{port}/com/"]],[["org"],["https://{HOST}:{port}/org"]]]"#
        );
        registry.answer("/dns.json", bootstrap(&services));
        let task = Task::with_client(client(&root, Reach::Public), bootstrap_url(port), TIMEOUT);
        Self {
            dir,
            c,
            writer,
            root,
            registry,
            task,
        }
    }

    /// Adds monitor `name` naming `domain`, warning 30 days ahead.
    pub fn monitor(&self, name: &str, domain: &str) -> i64 {
        let target = Target::Http(HttpTarget::get(
            CheckUrl::parse(&format!("https://www.{domain}/")).unwrap(),
            Expect::Status,
            Duration::from_secs(10),
        ));
        let m = NewMonitor::new(name, target, None)
            .unwrap()
            .with_domain(Some((
                DomainName::parse(domain).unwrap(),
                Some(Duration::from_hours(30 * 24)),
            )))
            .unwrap();
        store::add(&self.c, 1, &m, 0).unwrap().id
    }

    pub async fn step(&mut self, now: Timestamp) -> Step {
        let mut c = crate::store::open(&self.dir).unwrap();
        self.task
            .step(&mut c, &self.writer.sender, now)
            .await
            .unwrap()
    }

    /// Like [`Rig::step`], for `lazy` in place of the rig's task.
    pub async fn lazy_step<F>(&self, lazy: &mut Lazy<F>, now: Timestamp) -> Step
    where
        F: FnOnce() -> anyhow::Result<Task>,
    {
        let mut c = crate::store::open(&self.dir).unwrap();
        lazy.step(&mut c, &self.writer.sender, now).await.unwrap()
    }

    /// The state, `next_at`, failures and error of the row of `name`.
    pub fn row(&self, name: &str) -> (String, Timestamp, i64, Option<String>) {
        self.c
            .query_row(
                "SELECT state,next_at,failures,error FROM rdap_domains WHERE name=?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    }

    pub fn pairs(&self) -> Vec<(String, String)> {
        self.c
            .prepare("SELECT entry,url FROM rdap_services ORDER BY entry")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    pub fn sent(&self) -> Vec<String> {
        self.c
            .prepare("SELECT payload FROM notifications WHERE type='monitor.expiring' ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    pub async fn stop(self) {
        let Self { dir, writer, .. } = self;
        drop(writer.sender);
        drop(writer.ui);
        tokio::task::spawn_blocking(move || writer.thread.join().unwrap())
            .await
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The URL of the bootstrap the registry on `port` serves.
pub(super) fn bootstrap_url(port: u16) -> Url {
    Url::parse(&format!("https://{HOST}:{port}/dns.json")).unwrap()
}

/// A client as the task's, which resolves [`HOST`] to loopback and trusts
/// `root`.
pub(super) fn client(root: &Issued, reach: Reach) -> net::Client {
    following(root, reach, Follow::Https(REDIRECTS))
}

/// Like [`client`], following redirects as `follow` says.
pub(super) fn following(root: &Issued, reach: Reach, follow: Follow) -> net::Client {
    net::Client::with_tls(reach, follow, &[HOST], trusting(root), Clock::at(TLS_NOW)).unwrap()
}

pub(super) fn bootstrap(services: &str) -> Vec<u8> {
    json(&format!(r#"{{"version":"1.0","services":{services}}}"#))
}

pub(super) fn expiring(date: &str) -> Vec<u8> {
    json(&format!(
        r#"{{"objectClassName":"domain","ldhName":"example.com",
            "events":[{{"eventAction":"expiration","eventDate":"{date}"}}]}}"#
    ))
}

#[tokio::test]
async fn no_request_goes_out_while_no_monitor_names_a_domain() {
    let mut rig = Rig::new().await;
    assert_eq!(rig.step(ms(NOW)).await, Step::Idle);
    assert_eq!(rig.registry.paths(), [] as [&str; 0]);
    rig.stop().await;
}

#[tokio::test]
async fn the_bootstrap_then_the_registry_give_the_date_and_the_warning() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.registry.answer(PATH, expiring(ENDS));
    assert_eq!(rig.step(ms(NOW)).await, Step::Asked);
    // A service with and without its trailing slash, each entry its pair.
    let port = rig.registry.port;
    let com = format!("https://{HOST}:{port}/com/");
    let org = format!("https://{HOST}:{port}/org/");
    let pair = |e: &str, u: &str| (e.to_owned(), u.to_owned());
    assert_eq!(
        rig.pairs(),
        [pair("com", &com), pair("net", &com), pair("org", &org)]
    );
    assert_eq!(rig.step(ms(NOW)).await, Step::Asked);
    assert_eq!(
        rig.row("example.com"),
        ("ok".into(), ms(NOW) + DAY_MS, 0, None)
    );
    let asked = rig.registry.asked();
    assert_eq!(
        asked.iter().map(|a| a.path.as_str()).collect::<Vec<_>>(),
        ["/dns.json", PATH]
    );
    assert!(
        asked
            .iter()
            .all(|a| a.accept.as_deref() == Some("application/rdap+json"))
    );
    let sent = rig.sent();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("domain example.com expires in 21 days (2027-01-10)"),
        "{sent:?}"
    );
    assert!(sent[0].contains("auto-renew"), "{sent:?}");
    // Nothing is due until the next day.
    assert_eq!(rig.step(ms(NOW) + DAY_MS - 1).await, Step::Idle);
    assert_eq!(rig.registry.paths().len(), 2);
    rig.stop().await;
}

#[tokio::test]
async fn two_monitors_naming_one_domain_cost_one_request() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.monitor("www", "example.com");
    rig.registry.answer(PATH, expiring(ENDS));
    for _ in 0..4 {
        rig.step(ms(NOW)).await;
    }
    assert_eq!(rig.registry.paths(), ["/dns.json", PATH]);
    // One notice for the project, from the first monitor.
    assert_eq!(rig.sent().len(), 1);
    rig.stop().await;
}

#[tokio::test]
async fn an_answer_without_a_date_is_no_data_for_a_week() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.registry.answer(
        PATH,
        json(r#"{"objectClassName":"domain","ldhName":"example.com","events":[]}"#),
    );
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW)).await;
    assert_eq!(
        rig.row("example.com"),
        ("no_data".into(), ms(NOW) + 7 * DAY_MS, 0, None)
    );
    assert_eq!(rig.sent().len(), 0);
    rig.stop().await;
}

#[tokio::test]
async fn a_404_is_a_domain_the_registry_does_not_know() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.registry
        .answer(PATH, raw("404 Not Found", "", b"{\"errorCode\":404}"));
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW)).await;
    assert_eq!(
        rig.row("example.com"),
        (
            "no_data".into(),
            ms(NOW) + 7 * DAY_MS,
            0,
            Some("the registry does not know example.com".into())
        )
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_429_waits_as_its_retry_after_says() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    let busy = raw("429 Too Many Requests", "retry-after: 600\r\n", b"");
    rig.registry.answer(PATH, busy);
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW)).await;
    assert_eq!(
        rig.row("example.com"),
        (
            "failed".into(),
            ms(NOW) + 600_000,
            1,
            Some("registry answered 429".into())
        )
    );
    rig.stop().await;
}

#[tokio::test]
async fn failures_wait_1_2_and_4_hours_and_an_answer_ends_them() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.registry.answer(
        PATH,
        raw("503 Service Unavailable", "retry-after: 5\r\n", b""),
    );
    rig.step(ms(NOW)).await;
    let mut at = ms(NOW);
    let mut waits = Vec::new();
    for _ in 0..3 {
        assert_eq!(rig.step(at).await, Step::Asked);
        let next = rig.row("example.com").1;
        waits.push((next - at) / 3_600_000);
        // Not due a moment before: no request.
        assert_eq!(rig.step(next - 1).await, Step::Idle);
        at = next;
    }
    // A `Retry-After` counts only on a `429`.
    assert_eq!(waits, [1, 2, 4]);
    assert_eq!(rig.registry.paths().len(), 4);
    rig.registry.answer(PATH, expiring(ENDS));
    rig.step(at).await;
    assert_eq!(rig.row("example.com"), ("ok".into(), at + DAY_MS, 0, None));
    rig.stop().await;
}

#[tokio::test]
async fn the_task_stops_reading_an_answer_past_256_kib() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    // The answer claims 64 MiB and ends early: a task that read to its end
    // would fail on the cut body, not on the size.
    let mut answer = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/rdap+json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n",
        64 * 1024 * 1024
    )
    .into_bytes();
    answer.extend_from_slice(&vec![b' '; 300 * 1024]);
    rig.registry.answer(PATH, answer);
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW)).await;
    let (state, _, _, error) = rig.row("example.com");
    assert_eq!(state, "failed");
    assert_eq!(error.as_deref(), Some("answer over 256 KiB"));
    rig.stop().await;
}

#[tokio::test]
async fn a_redirect_to_a_private_address_is_refused_whatever_the_server_reach() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    // A private server that would answer, with a certificate for its
    // address.
    let ip = std::net::IpAddr::from([127, 0, 0, 1]);
    let inner = leaf_ip(&rig.root, ip, "2029-01-01T00:00:00", "2031-01-01T00:00:00");
    let private = Registry::start(&[&inner, &rig.root]).await;
    private.answer(PATH, expiring(ENDS));
    let to = format!("location: https://127.0.0.1:{}{PATH}\r\n", private.port);
    rig.registry.answer(PATH, raw("302 Found", &to, b""));
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW)).await;
    let (state, _, _, error) = rig.row("example.com");
    assert_eq!(state, "failed");
    assert_eq!(error.as_deref(), Some("address is not public"));
    assert_eq!(private.paths(), [] as [&str; 0]);
    // A client under `--reach any` follows the same redirect, so the
    // refusal is the task's own reach.
    let url = format!("https://{HOST}:{}{PATH}", rig.registry.port);
    let any = client(&rig.root, Reach::Any);
    let got = any
        .request(reqwest::Method::GET, &url)
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(got.status(), 200);
    assert_eq!(private.paths(), [PATH]);
    rig.stop().await;
}

#[tokio::test]
async fn a_service_on_an_address_or_localhost_is_never_asked() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.monitor("blog", "example.net");
    let port = rig.registry.port;
    let services = format!(
        r#"[[["com"],["https://127.0.0.1:{port}/com/"]],[["net"],["https://localhost:{port}/"]],
            [["org"],["https://{HOST}:{port}/org/"]]]"#
    );
    rig.registry.answer("/dns.json", bootstrap(&services));
    assert_eq!(rig.step(ms(NOW)).await, Step::Asked);
    let org = format!("https://{HOST}:{port}/org/");
    assert_eq!(rig.pairs(), [("org".to_owned(), org)]);
    // Each domain is no data, written without a request.
    assert_eq!(rig.step(ms(NOW)).await, Step::Wrote);
    assert_eq!(rig.step(ms(NOW)).await, Step::Wrote);
    assert_eq!(rig.step(ms(NOW)).await, Step::Idle);
    assert_eq!(rig.row("example.com").0, "no_data");
    assert_eq!(rig.row("example.net").0, "no_data");
    assert_eq!(rig.registry.paths(), ["/dns.json"]);
    rig.stop().await;
}

#[tokio::test]
async fn a_failed_bootstrap_backs_off_and_asks_no_registry() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.registry
        .answer("/dns.json", raw("500 Internal Server Error", "", b""));
    assert_eq!(rig.step(ms(NOW)).await, Step::Asked);
    assert_eq!(rig.pairs(), []);
    // No bootstrap was ever stored, so the domain waits.
    assert_eq!(rig.step(ms(NOW) + 3_599_999).await, Step::Idle);
    assert_eq!(rig.row("example.com").0, "pending");
    assert_eq!(rig.step(ms(NOW) + 3_600_000).await, Step::Asked);
    assert_eq!(rig.registry.paths(), ["/dns.json", "/dns.json"]);
    rig.stop().await;
}

#[tokio::test]
async fn the_bootstrap_is_fetched_again_after_7_days() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.registry.answer(PATH, expiring(ENDS));
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW) + 7 * DAY_MS - 1).await;
    assert_eq!(rig.registry.paths(), ["/dns.json", PATH, PATH]);
    rig.step(ms(NOW) + 7 * DAY_MS).await;
    assert_eq!(rig.registry.paths(), ["/dns.json", PATH, PATH, "/dns.json"]);
    rig.stop().await;
}

#[tokio::test]
async fn no_text_a_registry_wrote_reaches_the_store() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.monitor("blog", "example.org");
    let mark = "MARK-registry-text";
    rig.registry
        .answer(PATH, raw("500 Internal Server Error", "", mark.as_bytes()));
    rig.registry.answer(
        "/org/domain/example.org",
        json(&format!(
            r#"{{"objectClassName":"domain","events":[{{"eventAction":"expiration","eventDate":"{mark}"}}]}}"#
        )),
    );
    for _ in 0..3 {
        rig.step(ms(NOW)).await;
    }
    assert_eq!(rig.registry.paths().len(), 3);
    let stored: String = rig
        .c
        .query_row(
            "SELECT group_concat(name||state||coalesce(error,''),'|') FROM rdap_domains",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!stored.contains(mark), "{stored}");
    assert!(stored.contains("registry answered 500"), "{stored}");
    rig.stop().await;
}

#[test]
fn a_retry_after_is_seconds_or_an_http_date() {
    let now = ms("2026-12-20T00:00:00Z");
    assert_eq!(wait_of("120", now), Some(Duration::from_secs(120)));
    assert_eq!(wait_of(" 0 ", now), Some(Duration::ZERO));
    assert_eq!(
        wait_of("Sun, 20 Dec 2026 00:10:00 GMT", now),
        Some(Duration::from_secs(600))
    );
    assert_eq!(
        wait_of("Sat, 19 Dec 2026 00:00:00 GMT", now),
        Some(Duration::ZERO)
    );
    assert_eq!(wait_of("soon", now), None);
    assert_eq!(wait_of("-5", now), None);
}
