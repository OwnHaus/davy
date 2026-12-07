use super::*;
use crate::{beat::STUCK, store, test_support::scratch};
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use tower::ServiceExt;

fn health(name: &str) -> (Health, Beat, Beat) {
    let (health, writer, log_writer, _traces) = health_traced(name);
    (health, writer, log_writer)
}

/// [`health`] with the trace writer's beat.
fn health_traced(name: &str) -> (Health, Beat, Beat, Beat) {
    let data = scratch(name);
    let (writer, log_writer, traces) = (Beat::default(), Beat::default(), Beat::default());
    let db = store::open(&data).unwrap();
    (
        Health::new(db, writer.clone(), log_writer.clone(), traces.clone()),
        writer,
        log_writer,
        traces,
    )
}

/// A health whose database read stops at its first step until the sender
/// sends or drops.
fn blocked(name: &str) -> (Health, Beat, mpsc::Sender<()>) {
    let writer = Beat::default();
    let mut db = store::open(&scratch(name)).unwrap();
    let (release, gate) = mpsc::channel::<()>();
    let mut gate = Some(gate);
    db.progress_handler(
        1,
        Some(move || {
            if let Some(gate) = gate.take() {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "a dropped sender releases the read too"
                )]
                let _ = gate.recv();
            }
            false
        }),
    )
    .unwrap();
    let health = Health::new(db, writer.clone(), Beat::default(), Beat::default());
    (health, writer, release)
}

/// Sets `health`'s clock to read milliseconds past a fixed instant from
/// the returned counter.
fn clock(health: &mut Health) -> Arc<AtomicU64> {
    let (t0, ms) = (Instant::now(), Arc::new(AtomicU64::new(0)));
    let read = Arc::clone(&ms);
    health.clock = Box::new(move || t0 + Duration::from_millis(read.load(Ordering::SeqCst)));
    ms
}

async fn get(app: Router, method: Method) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri("/healthz")
        .body(Body::empty())
        .unwrap();
    let r = app.oneshot(req).await.unwrap();
    let status = r.status();
    let body = to_bytes(r.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn a_healthy_server_answers_ok_and_nothing_else() {
    let (health, _w, _l) = health("health-ok");
    let app = routes(health);
    assert_eq!(
        get(app.clone(), Method::GET).await,
        (StatusCode::OK, r#"{"status":"ok"}"#.to_owned())
    );
    assert_eq!(
        get(app, Method::HEAD).await,
        (StatusCode::OK, String::new())
    );
}

#[tokio::test]
async fn a_stuck_or_gone_writer_answers_503_naming_the_check() {
    let (health, writer, log_writer) = health("health-stuck");
    writer.busy_for(STUCK);
    let fail = r#"{"status":"fail","checks":{"database":"ok","writer":"fail","log writer":"ok","trace writer":"ok"}}"#;
    assert_eq!(
        get(routes(health), Method::GET).await,
        (StatusCode::SERVICE_UNAVAILABLE, fail.to_owned())
    );
    writer.idle();
    drop(log_writer.guard());
    let db = store::open(&scratch("health-gone")).unwrap();
    let health = Health::new(db, writer, log_writer, Beat::default());
    let fail = r#"{"status":"fail","checks":{"database":"ok","writer":"ok","log writer":"fail","trace writer":"ok"}}"#;
    assert_eq!(
        get(routes(health), Method::GET).await,
        (StatusCode::SERVICE_UNAVAILABLE, fail.to_owned())
    );
}

#[tokio::test]
async fn a_busy_writer_is_healthy() {
    let (health, writer, _l) = health("health-busy");
    writer.busy_for(STUCK.saturating_sub(Duration::from_secs(5)));
    assert!(health.report().await.ok());
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the held lock stands for a check that hangs"
)]
async fn a_database_check_that_hangs_fails_the_next_one() {
    let (health, _w, _l) = health("health-database");
    let held = Arc::clone(&health.db);
    let _hung = held.lock().unwrap();
    let report = health.report().await;
    assert_eq!(report.database, Check::Fail);
    assert_eq!((report.writer, report.log_writer), (Check::Ok, Check::Ok));
}

#[tokio::test]
async fn a_database_slower_than_its_wait_fails() {
    let (mut health, _w, release) = blocked("health-slow");
    health.wait = Duration::from_millis(10);
    let report = health.report().await;
    release.send(()).unwrap();
    assert_eq!(report.database, Check::Fail);
    assert_eq!(report.writer, Check::Ok);
}

#[tokio::test]
async fn an_answer_is_reused_for_a_second() {
    let (mut health, writer, _l) = health("health-fresh");
    let ms = clock(&mut health);
    assert!(health.report().await.ok());
    writer.busy_for(STUCK);
    ms.store(999, Ordering::SeqCst);
    assert!(health.report().await.ok(), "the first answer, reused");
    ms.store(1000, Ordering::SeqCst);
    assert!(!health.report().await.ok(), "a new check");
}

#[tokio::test]
async fn a_request_that_arrives_during_a_slow_check_takes_its_answer() {
    let (mut health, writer, release) = blocked("health-concurrent");
    let ms = clock(&mut health);
    let mut first = std::pin::pin!(health.report());
    assert!(
        futures::poll!(&mut first).is_pending(),
        "reading the database"
    );
    ms.store(1500, Ordering::SeqCst);
    let mut second = std::pin::pin!(health.report());
    assert!(
        futures::poll!(&mut second).is_pending(),
        "waiting for the check"
    );
    // A second check would find the writer stuck.
    writer.busy_for(STUCK);
    release.send(()).unwrap();
    assert!(first.await.ok());
    assert!(
        second.await.ok(),
        "the check that finished after it arrived"
    );
}

#[tokio::test]
async fn a_writer_whose_writes_fail_on_the_disk_fails() {
    let (health, writer, _l) = health("health-failing");
    for _ in 0..crate::beat::FAILED_WRITES {
        writer.failed_write();
    }
    assert_eq!(health.report().await.writer, Check::Fail);
}

#[tokio::test]
async fn a_trace_writer_whose_writes_fail_answers_503_naming_it() {
    let (health, _w, _l, traces) = health_traced("health-traces");
    for _ in 0..crate::beat::FAILED_WRITES {
        traces.failed_write();
    }
    let fail = r#"{"status":"fail","checks":{"database":"ok","writer":"ok","log writer":"ok","trace writer":"fail"}}"#;
    assert_eq!(
        get(routes(health), Method::GET).await,
        (StatusCode::SERVICE_UNAVAILABLE, fail.to_owned())
    );
}
