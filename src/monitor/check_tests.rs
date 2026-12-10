use super::check::{Checked, Clients, Due, check, check_and_store, due, readers, run};
use super::http::HttpTarget;
use super::http_store::ReadError;
use super::{CheckUrl, Expect, NewMonitor, Outcome, Reason, State, Target, store};
use crate::net::Reach;
use axum::{
    Router,
    http::{HeaderMap, StatusCode, header::REFERER},
    response::Redirect,
    routing::get,
};
use std::{sync::Arc, time::Duration};

/// A local site with one route per case.
async fn site() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let to = |url: String| {
        get(move || {
            let url = url.clone();
            async move { Redirect::to(&url) }
        })
    };
    let app = Router::new()
        .route("/ok", get(|| async { "all good" }))
        .route(
            "/down",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "") }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                "late"
            }),
        )
        .route(
            "/big",
            get(|| async { format!("{}needle", "a".repeat(1024 * 1024)) }),
        )
        .route("/hop", get(|| async { Redirect::to("/ok") }))
        .route(
            "/referer",
            get(|headers: HeaderMap| async move {
                let from = headers.get(REFERER).and_then(|v| v.to_str().ok());
                format!("referer={}", from.unwrap_or("none"))
            }),
        )
        .route("/to-referer", get(|| async { Redirect::to("/referer") }))
        .route("/loop", get(|| async { Redirect::to("/loop") }))
        .route("/to-literal", to(format!("http://127.0.0.1:{port}/ok")))
        .route("/to-name", to(format!("http://localhost:{port}/ok")))
        .route(
            "/to-userinfo",
            to(format!("http://user:pass@127.0.0.1:{port}/ok")),
        );
    let base = format!("http://127.0.0.1:{port}");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// A check with a timeout no loaded machine reaches, so only the slow route
/// times out, and only where a test shortens it.
fn http(url: &str, expect: Expect) -> HttpTarget {
    HttpTarget::get(
        CheckUrl::parse(url).unwrap(),
        expect,
        Duration::from_secs(30),
    )
}

/// The outcome and status of one check, without its time.
async fn outcome(url: &str, expect: Expect) -> (Outcome, Option<u16>) {
    outcome_with(&Clients::new(Reach::Any).unwrap(), url, expect).await
}

async fn outcome_with(clients: &Clients, url: &str, expect: Expect) -> (Outcome, Option<u16>) {
    let Checked {
        outcome, status, ..
    } = check(clients, &http(url, expect)).await;
    (outcome, status)
}

fn keyword(k: &str) -> Expect {
    Expect::Keyword(k.to_owned())
}

fn no_keyword(k: &str) -> Expect {
    Expect::NoKeyword(k.to_owned())
}

#[tokio::test]
async fn a_status_below_400_is_up_and_any_other_is_down() {
    let site = site().await;
    let up = outcome(&format!("{site}/ok"), Expect::Status).await;
    assert_eq!(up, (Outcome::Up, Some(200)));
    let down = outcome(&format!("{site}/down"), Expect::Status).await;
    assert_eq!(down, (Outcome::Down(Reason::Status(503)), Some(503)));
}

#[tokio::test]
async fn a_keyword_must_be_in_the_body_and_a_no_keyword_must_not() {
    let ok = format!("{}/ok", site().await);
    let cases = [
        (keyword("good"), Outcome::Up),
        (keyword("bad"), Outcome::Down(Reason::KeywordMissing)),
        (keyword("Good"), Outcome::Down(Reason::KeywordMissing)),
        (no_keyword("good"), Outcome::Down(Reason::KeywordFound)),
        (no_keyword("bad"), Outcome::Up),
    ];
    for (expect, want) in cases {
        assert_eq!(outcome(&ok, expect).await, (want, Some(200)));
    }
}

#[tokio::test]
async fn only_the_first_mebibyte_of_the_body_is_searched() {
    let big = format!("{}/big", site().await);
    let missing = outcome(&big, keyword("needle")).await;
    assert_eq!(missing, (Outcome::Down(Reason::KeywordMissing), Some(200)));
    assert_eq!(
        outcome(&big, keyword("aaa")).await,
        (Outcome::Up, Some(200))
    );
}

#[tokio::test]
async fn a_redirect_is_followed_up_to_five_times() {
    let site = site().await;
    let hop = outcome(&format!("{site}/hop"), keyword("good")).await;
    assert_eq!(hop, (Outcome::Up, Some(200)));
    let (looped, status) = outcome(&format!("{site}/loop"), Expect::Status).await;
    assert_eq!(status, None);
    let Outcome::Down(Reason::Connect(e)) = looped else {
        panic!("a redirect loop is a connection failure, got {looped:?}");
    };
    assert!(e.contains("redirect"), "{e}");
}

#[tokio::test]
async fn a_redirect_does_not_send_the_url_it_came_from() {
    let site = site().await;
    let hop = outcome(
        &format!("{site}/to-referer?token=x"),
        keyword("referer=none"),
    )
    .await;
    assert_eq!(hop, (Outcome::Up, Some(200)));
}

#[tokio::test]
async fn a_public_reach_refuses_a_local_address_by_literal_by_name_and_on_a_redirect() {
    let site = site().await;
    let port: u16 = site.rsplit(':').next().unwrap().parse().unwrap();
    let local = ([127, 0, 0, 1], port).into();
    let public = Clients::resolving(Reach::Public, "site.test", local).unwrap();
    let stand_in = format!("http://site.test:{port}");
    let judged = [
        format!("{stand_in}/ok"),
        format!("{stand_in}/to-literal"),
        format!("{stand_in}/to-name"),
        format!("{stand_in}/to-userinfo"),
        format!("{site}/ok"),
        format!("http://localhost:{port}/ok"),
        format!("http://[::ffff:127.0.0.1]:{port}/ok"),
        format!("http://0x7f000001:{port}/ok"),
    ];
    let mut got = Vec::new();
    for url in &judged {
        got.push(outcome_with(&public, url, Expect::Status).await);
    }
    let refused = (Outcome::Down(Reason::NotPublic), None);
    assert_eq!(
        got,
        [
            (Outcome::Up, Some(200)),
            refused.clone(),
            refused.clone(),
            refused.clone(),
            refused.clone(),
            refused.clone(),
            refused.clone(),
            refused,
        ]
    );
    let any = Clients::new(Reach::Any).unwrap();
    for hop in ["to-literal", "to-name", "to-userinfo"] {
        let reached = outcome_with(&any, &format!("{site}/{hop}"), Expect::Status).await;
        assert_eq!(reached, (Outcome::Up, Some(200)), "{hop}");
    }
}

#[tokio::test]
async fn a_public_reach_tells_a_name_without_an_answer_from_a_private_one_by_nothing() {
    let site = site().await;
    let port = site.rsplit(':').next().unwrap();
    let public = Clients::new(Reach::Public).unwrap();
    let mut got = Vec::new();
    for url in [
        "http://nothing.invalid/ok",
        &format!("http://localhost:{port}/ok"),
    ] {
        got.push(outcome_with(&public, url, Expect::Status).await);
    }
    let refused = (Outcome::Down(Reason::NotPublic), None);
    assert_eq!(got, [refused.clone(), refused]);
    let any = outcome_with(
        &Clients::new(Reach::Any).unwrap(),
        "http://nothing.invalid/ok",
        Expect::Status,
    )
    .await;
    assert!(
        matches!(any, (Outcome::Down(Reason::Connect(_)), None)),
        "{any:?}"
    );
}

#[tokio::test]
async fn a_slow_response_is_a_timeout() {
    let slow = format!("{}/slow", site().await);
    let short = HttpTarget::get(
        CheckUrl::parse(&slow).unwrap(),
        Expect::Status,
        Duration::from_millis(500),
    );
    let checked = check(&Clients::new(Reach::Any).unwrap(), &short).await;
    assert_eq!(checked.outcome, Outcome::Down(Reason::Timeout));
    assert_eq!(checked.status, None);
    assert!((500..1500).contains(&checked.ms), "{}", checked.ms);
}

#[tokio::test]
async fn a_refused_connection_names_the_cause_but_not_the_address() {
    let (refused, status) = outcome("http://127.0.0.1:1/health", Expect::Status).await;
    assert_eq!(status, None);
    let Outcome::Down(Reason::Connect(e)) = refused else {
        panic!("expected a connection failure, got {refused:?}");
    };
    assert!(e.contains("onnect"), "{e}");
    assert!(!e.contains("127.0.0.1") && !e.contains("health"), "{e}");
}

#[tokio::test]
async fn the_scheduler_checks_a_new_monitor_and_stores_the_result() {
    let dir = crate::test_support::scratch("check");
    let c = crate::store::open(&dir).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let target = Target::Http(HttpTarget::get(
        CheckUrl::parse(&format!("{}/down", site().await)).unwrap(),
        Expect::Status,
        Duration::from_secs(5),
    ));
    let m = NewMonitor::new("API", target, None).unwrap();
    let id = store::add(&c, 1, &m, 0).unwrap().id;
    let writer = crate::store::Writer::start(crate::store::open(&dir).unwrap(), 8);
    let scheduler = tokio::spawn(run(
        crate::store::open(&dir).unwrap(),
        readers(&dir).unwrap(),
        Clients::new(Reach::Any).unwrap(),
        (writer.sender.clone(), false),
        Duration::from_millis(10),
    ));
    let checks = || -> Vec<(bool, Option<i64>, Option<String>)> {
        c.prepare("SELECT ok,status,reason FROM checks WHERE monitor_id=?1")
            .unwrap()
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    for _ in 0..200 {
        if !checks().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The second check waits 10 s for confirmation, so 100 ms adds none.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(checks(), [(false, Some(503), Some("HTTP 503".to_owned()))]);
    let state = store::list(&c).unwrap()[0].state;
    assert_eq!(state, State::Failing);
    scheduler.abort();
    assert!(scheduler.await.unwrap_err().is_cancelled());
    drop(writer.sender);
    drop(writer.ui);
    tokio::task::spawn_blocking(move || writer.thread.join().unwrap())
        .await
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// A store in a scratch directory with a project, its writer and the
/// checker's readers.
struct Checker {
    dir: std::path::PathBuf,
    c: rusqlite::Connection,
    writer: crate::store::Writer,
    readers: Arc<super::http_store::Readers>,
}

impl Checker {
    fn start(name: &str) -> Self {
        let dir = crate::test_support::scratch(name);
        let c = crate::store::open(&dir).unwrap();
        crate::store::create_project(&c, "shop").unwrap();
        let writer = crate::store::Writer::start(crate::store::open(&dir).unwrap(), 8);
        let readers = Arc::new(readers(&dir).unwrap());
        Self {
            dir,
            c,
            writer,
            readers,
        }
    }

    fn add(&self, name: &str, url: &str) -> i64 {
        self.add_target(name, Target::Http(http(url, Expect::Status)))
    }

    fn add_target(&self, name: &str, target: Target) -> i64 {
        let m = NewMonitor::new(name, target, None).unwrap();
        store::add(&self.c, 1, &m, 0).unwrap().id
    }

    async fn check(&self, id: i64) {
        self.check_with(id, Reach::Any).await;
    }

    async fn check_with(&self, id: i64, reach: Reach) {
        let clients = Clients::new(reach).unwrap();
        let sender = (self.writer.sender.clone(), false);
        check_and_store(clients, Arc::clone(&self.readers), Due { id }, sender).await;
    }

    fn checks(&self, id: i64) -> Vec<(bool, Option<i64>, Option<String>)> {
        self.c
            .prepare("SELECT ok,status,reason FROM checks WHERE monitor_id=?1")
            .unwrap()
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    async fn stop(self) {
        let Self { dir, c, writer, .. } = self;
        drop(writer.sender);
        drop(writer.ui);
        tokio::task::spawn_blocking(move || writer.thread.join().unwrap())
            .await
            .unwrap();
        drop(c);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn a_row_davy_cannot_read_is_down_without_a_request_and_the_others_are_still_checked() {
    let site = site().await;
    let k = Checker::start("check-unreadable");
    let broken = k.add("API", &format!("{site}/ok"));
    let healthy = k.add("Shop", &format!("{site}/ok"));
    k.c.execute(
        "UPDATE monitors SET headers=?2 WHERE id=?1",
        (broken, r#"[["Host","sk_live_51secret"]]"#),
    )
    .unwrap();
    k.check(broken).await;
    let down = (
        false,
        None,
        Some("stored request cannot be read".to_owned()),
    );
    assert_eq!(k.checks(broken), [down]);
    assert_eq!(store::list(&k.c).unwrap()[0].state, State::Failing);
    // It waits for its next check as any failing monitor does, so it no
    // longer comes first.
    assert_eq!(
        due(&k.c, &k.readers, 0, false).unwrap(),
        [Due { id: healthy }]
    );
    k.check(healthy).await;
    assert_eq!(k.checks(healthy), [(true, Some(200), None)]);
    k.stop().await;
}

#[tokio::test]
async fn a_row_sqlite_fails_to_read_stores_nothing_and_waits_a_minute() {
    let site = site().await;
    let k = Checker::start("check-database");
    let failed = k.add("API", &format!("{site}/ok"));
    let other = k.add("Shop", &format!("{site}/ok"));
    k.c.execute_batch("ALTER TABLE monitors DROP COLUMN body")
        .unwrap();
    k.check(failed).await;
    assert_eq!(k.checks(failed), []);
    // It waits a minute from the start of the check, so the other monitors
    // take the checks in flight meanwhile.
    assert_eq!(
        due(&k.c, &k.readers, 0, false).unwrap(),
        [Due { id: other }]
    );
    let both = [Due { id: failed }, Due { id: other }];
    assert_eq!(due(&k.c, &k.readers, i64::MAX, false).unwrap(), both);
    let read = k.readers.read(failed, 7).await;
    assert!(matches!(read, Err(ReadError::Database(_))), "{read:?}");
    assert_eq!(
        due(&k.c, &k.readers, 6, false).unwrap(),
        [Due { id: other }]
    );
    assert_eq!(due(&k.c, &k.readers, 7, false).unwrap(), both);
    k.stop().await;
}

#[tokio::test]
async fn the_checker_reads_a_dns_monitor_and_asks_its_resolver_only_as_the_reach_allows() {
    use super::dns::{DnsValue, RecordType};
    use super::dns_testing::{ANSWER, Datagram, TYPE_A, answer, never, responder, rr};
    let r = responder(
        |q| {
            let records = [rr("example.com", TYPE_A, &[192, 0, 2, 1])];
            vec![Datagram::Reply(answer(q, ANSWER, &records))]
        },
        never,
    )
    .await;
    let k = Checker::start("check-dns");
    let id = k.add_target(
        "Name",
        Target::Dns {
            name: super::name::DnsName::parse("example.com").unwrap(),
            record: RecordType::A,
            expect: DnsValue::parse_all(RecordType::A, &["192.0.2.1"]).unwrap(),
            resolver: Some(r.at),
            timeout: Duration::from_secs(10),
        },
    );
    k.check_with(id, Reach::Public).await;
    let refused = (false, None, Some("address is not public".to_owned()));
    assert_eq!(k.checks(id), std::slice::from_ref(&refused));
    assert_eq!(r.queries(), 0);
    k.check(id).await;
    assert_eq!(k.checks(id), [refused, (true, None, None)]);
    assert_eq!(r.queries(), 1);
    k.stop().await;
}
