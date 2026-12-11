//! The limits of the RDAP task against the local registry of
//! `rdap_task_tests`: a result the writer does not store, redirects, the
//! timeout, the bootstrap's size, waits and backoff, and the reach of the
//! task `davy serve` builds.

use super::checkin_store_tests::ms;
use super::rdap_store::{self, DAY_MS};
use super::rdap_task::{GAP, IDLE, REDIRECTS, Step, TIMEOUT, Task, wait_for, wait_of};
use super::rdap_task_tests::{
    ENDS, HOST, NOW, PATH, Rig, bootstrap, bootstrap_url, expiring, following,
};
use super::rdap_testing::{Registry, raw};
use crate::net::{self, Follow, Reach};
use std::time::Duration;

const HOUR_MS: i64 = 3_600_000;

fn redirect(to: &str) -> Vec<u8> {
    raw("302 Found", &format!("location: {to}\r\n"), b"")
}

fn count(rig: &Rig, path: &str) -> usize {
    rig.registry.paths().iter().filter(|p| *p == path).count()
}

#[tokio::test]
async fn a_result_the_writer_cannot_store_is_held_off_not_asked_again() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.registry.answer(PATH, expiring(ENDS));
    // The warning the answer sends fails its write, so the whole result
    // rolls back and the row stays due.
    rig.c.execute_batch("DROP TABLE expiry_warnings").unwrap();
    assert_eq!(rig.step(ms(NOW)).await, Step::Asked);
    assert_eq!(rig.step(ms(NOW)).await, Step::Idle);
    for _ in 0..3 {
        assert_eq!(rig.step(ms(NOW)).await, Step::Idle);
    }
    assert_eq!(rig.registry.paths(), ["/dns.json", PATH]);
    assert_eq!(rig.row("example.com").0, "pending");
    // The hold is the backoff of a failure: an hour.
    assert_eq!(rig.step(ms(NOW) + HOUR_MS - 1).await, Step::Idle);
    assert_eq!(rig.step(ms(NOW) + HOUR_MS).await, Step::Idle);
    assert_eq!(rig.registry.paths(), ["/dns.json", PATH, PATH]);
    rig.stop().await;
}

#[tokio::test]
async fn a_bootstrap_the_writer_cannot_store_waits_an_hour() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.c
        .execute_batch(
            "CREATE TRIGGER refused BEFORE INSERT ON rdap_services
             BEGIN SELECT RAISE(ABORT,'refused'); END",
        )
        .unwrap();
    assert_eq!(rig.step(ms(NOW)).await, Step::Idle);
    for _ in 0..3 {
        rig.step(ms(NOW)).await;
    }
    assert_eq!(rig.registry.paths(), ["/dns.json"]);
    assert_eq!(rdap_store::bootstrap_at(&rig.c).unwrap(), None);
    rig.step(ms(NOW) + HOUR_MS).await;
    assert_eq!(rig.registry.paths(), ["/dns.json", "/dns.json"]);
    rig.stop().await;
}

#[tokio::test]
async fn a_redirect_off_https_is_refused_before_it_goes_out() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    let plain = Registry::plain().await;
    let back = format!("https://{HOST}:{}{PATH}/back", rig.registry.port);
    plain.answer(PATH, redirect(&back));
    rig.registry.answer(&format!("{PATH}/back"), expiring(ENDS));
    let off = format!("http://{HOST}:{}{PATH}", plain.port);
    rig.registry.answer(PATH, redirect(&off));
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW)).await;
    let (state, _, _, error) = rig.row("example.com");
    assert_eq!(state, "failed");
    assert_eq!(
        error.as_deref(),
        Some("redirected to a URL that is not https")
    );
    assert_eq!(plain.paths(), [] as [&str; 0]);
    assert_eq!(rig.registry.paths(), ["/dns.json", PATH]);
    rig.stop().await;
}

#[tokio::test]
async fn an_answer_that_came_over_http_is_refused_whatever_the_client() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    // A client that follows any redirect gets its answer over `http`.
    let any = following(&rig.root, Reach::Public, Follow::Any(REDIRECTS));
    rig.task = Task::with_client(any, bootstrap_url(rig.registry.port), TIMEOUT);
    let plain = Registry::plain().await;
    plain.answer(PATH, expiring(ENDS));
    let off = format!("http://{HOST}:{}{PATH}", plain.port);
    rig.registry.answer(PATH, redirect(&off));
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW)).await;
    assert_eq!(plain.paths(), [PATH]);
    let (state, _, _, error) = rig.row("example.com");
    assert_eq!(state, "failed");
    assert_eq!(
        error.as_deref(),
        Some("redirected to a URL that is not https")
    );
    rig.stop().await;
}

#[tokio::test]
async fn two_redirects_are_followed_and_a_third_is_not() {
    for (hops, state) in [(2, "ok"), (3, "failed")] {
        let mut rig = Rig::new().await;
        rig.monitor("api", "example.com");
        let port = rig.registry.port;
        let hop = |n: usize| format!("{PATH}/{n}");
        rig.registry
            .answer(PATH, redirect(&format!("https://{HOST}:{port}{}", hop(1))));
        for n in 1..hops {
            rig.registry.answer(
                &hop(n),
                redirect(&format!("https://{HOST}:{port}{}", hop(n + 1))),
            );
        }
        rig.registry.answer(&hop(hops), expiring(ENDS));
        rig.step(ms(NOW)).await;
        rig.step(ms(NOW)).await;
        assert_eq!(rig.row("example.com").0, state, "{hops} redirects");
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_registry_that_never_answers_fails_on_the_timeout() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    // The bootstrap first, under the task's own timeout.
    rig.step(ms(NOW)).await;
    let client = following(&rig.root, Reach::Public, Follow::Https(REDIRECTS));
    let port = rig.registry.port;
    rig.task = Task::with_client(client, bootstrap_url(port), Duration::from_millis(200));
    rig.registry.answer(PATH, Vec::new());
    // A bound of its own, so a task without the timeout fails the test
    // rather than hanging it.
    tokio::time::timeout(Duration::from_secs(10), rig.step(ms(NOW)))
        .await
        .expect("the task's timeout ends the request");
    let (state, _, failures, error) = rig.row("example.com");
    assert_eq!((state.as_str(), failures), ("failed", 1));
    assert_eq!(error.as_deref(), Some("timeout"));
    rig.stop().await;
}

#[tokio::test]
async fn the_task_stops_reading_a_bootstrap_past_1_mib() {
    let rig = Rig::new().await;
    // It claims 64 MiB and ends early: a task that read to its end would
    // fail on the cut body, not on the size.
    let mut answer = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n",
        64 * 1024 * 1024
    )
    .into_bytes();
    answer.extend_from_slice(&vec![b' '; 1200 * 1024]);
    rig.registry.answer("/dns.json", answer);
    let (why, wait) = rig.task.read_bootstrap(ms(NOW)).await.unwrap_err();
    assert_eq!(why.as_str(), "bootstrap over 1 MiB");
    assert_eq!(wait, None);
    rig.stop().await;
}

#[tokio::test]
async fn a_bootstrap_waits_its_retry_after_only_on_a_429() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    let unavailable = raw("503 Service Unavailable", "retry-after: 86400\r\n", b"");
    rig.registry.answer("/dns.json", unavailable);
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW) + HOUR_MS - 1).await;
    assert_eq!(count(&rig, "/dns.json"), 1);
    let busy = raw("429 Too Many Requests", "retry-after: 600\r\n", b"");
    rig.registry.answer("/dns.json", busy);
    let at = ms(NOW) + HOUR_MS;
    rig.step(at).await;
    assert_eq!(count(&rig, "/dns.json"), 2);
    rig.step(at + 600_000 - 1).await;
    assert_eq!(count(&rig, "/dns.json"), 2);
    rig.step(at + 600_000).await;
    assert_eq!(count(&rig, "/dns.json"), 3);
    rig.stop().await;
}

#[tokio::test]
async fn a_stored_bootstrap_ends_the_bootstrap_backoff() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    let port = rig.registry.port;
    let services = format!(r#"[[["com"],["https://{HOST}:{port}/com/"]]]"#);
    let error = raw("500 Internal Server Error", "", b"");
    rig.registry.answer("/dns.json", error.clone());
    rig.step(ms(NOW)).await;
    rig.step(ms(NOW) + HOUR_MS).await;
    rig.registry.answer("/dns.json", bootstrap(&services));
    let fetched = ms(NOW) + 3 * HOUR_MS;
    rig.step(fetched).await;
    assert_eq!(rdap_store::bootstrap_at(&rig.c).unwrap(), Some(fetched));
    rig.registry.answer("/dns.json", error);
    rig.step(fetched + 7 * DAY_MS).await;
    assert_eq!(count(&rig, "/dns.json"), 4);
    // The run before the stored bootstrap is forgotten: an hour, not 4.
    rig.step(fetched + 7 * DAY_MS + HOUR_MS).await;
    assert_eq!(count(&rig, "/dns.json"), 5);
    rig.stop().await;
}

#[tokio::test]
async fn a_bootstrap_with_no_usable_service_keeps_the_stored_pairs() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.step(ms(NOW)).await;
    let pairs = rig.pairs();
    assert_eq!(pairs.len(), 3);
    let port = rig.registry.port;
    let services = format!(r#"[[["com"],["https://127.0.0.1:{port}/com/"]]]"#);
    rig.registry.answer("/dns.json", bootstrap(&services));
    let at = ms(NOW) + 7 * DAY_MS;
    assert_eq!(rig.step(at).await, Step::Asked);
    assert_eq!(count(&rig, "/dns.json"), 2);
    assert_eq!(rig.pairs(), pairs);
    assert_eq!(rdap_store::bootstrap_at(&rig.c).unwrap(), Some(ms(NOW)));
    rig.stop().await;
}

#[tokio::test]
async fn a_stored_name_that_is_no_domain_fails_without_a_request() {
    let mut rig = Rig::new().await;
    rig.monitor("api", "example.com");
    rig.c
        .execute_batch(
            "UPDATE monitors SET domain='not a domain';
             INSERT INTO rdap_domains(name,state,next_at) VALUES('not a domain','pending',0)",
        )
        .unwrap();
    rig.step(ms(NOW)).await;
    assert_eq!(rig.step(ms(NOW)).await, Step::Wrote);
    let (state, _, _, error) = rig.row("not a domain");
    assert_eq!(state, "failed");
    assert_eq!(error.as_deref(), Some("the stored name is not a domain"));
    assert_eq!(rig.registry.paths(), ["/dns.json"]);
    rig.stop().await;
}

#[tokio::test]
async fn the_task_of_a_server_asks_only_public_addresses() {
    let Ok(task) = Task::new() else {
        // This host's addresses cannot be read, as in some sandboxes: the
        // server runs without the task, which `serve` tests.
        return;
    };
    let private = [
        "https://127.0.0.1/",
        "https://[::1]/",
        "https://[::ffff:127.0.0.1]/",
        "https://10.0.0.1/",
    ];
    for url in private {
        assert!(!task.allows(url), "{url}");
    }
    let any = net::Client::new(Reach::Any, REDIRECTS).unwrap();
    let any = Task::with_client(
        any,
        url::Url::parse(super::rdap::BOOTSTRAP_URL).unwrap(),
        TIMEOUT,
    );
    for url in private {
        assert!(any.allows(url), "{url}");
    }
}

#[test]
fn a_request_waits_2_s_and_nothing_due_waits_10_s() {
    assert_eq!(wait_for(Step::Asked), Duration::from_secs(2));
    assert_eq!(wait_for(Step::Wrote), Duration::from_secs(2));
    assert_eq!(wait_for(Step::Idle), Duration::from_secs(10));
    assert_eq!(
        (GAP, IDLE),
        (Duration::from_secs(2), Duration::from_secs(10))
    );
}

#[test]
fn a_retry_after_with_a_sign_is_not_seconds() {
    let now = ms(NOW);
    assert_eq!(wait_of("+5", now), None);
    assert_eq!(wait_of("", now), None);
}
