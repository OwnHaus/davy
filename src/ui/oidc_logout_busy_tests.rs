//! Back-channel logout when Davy is busy: the slots that check logout
//! tokens, their queue, and a writer that cannot take the logout.

use super::{EMAIL, Fake, Reply, Ui, later, sso, token, walled};
use serde_json::json;
use std::sync::{Arc, atomic::Ordering};

/// Davy with its keys fetched 30 seconds ago, so a made-up `kid` fetches
/// them again, and that fetch answers after `delay`. Returns when the key
/// set is asked, and `n` logout tokens with a made-up `kid`.
async fn slow_refetch(
    delay: std::time::Duration,
    n: usize,
) -> (Ui, Fake, Arc<tokio::sync::Notify>, Vec<String>) {
    let (s, fake, skew) = walled().await;
    assert_eq!(s.logout(&token(&fake, &json!({}))).await.status, 200);
    skew.store(30_000, Ordering::Relaxed);
    let made_up = (0..n)
        .map(|i| {
            fake.with(|p| {
                p.kid = Some(format!("made-up-{i}"));
                p.logout_token(&json!({}))
            })
        })
        .collect();
    // A fresh one, as the first fetch left a wakeup in the old.
    let asked = fake.with(|p| {
        p.kid = None;
        p.keys_delay = delay;
        p.keys_asked = Arc::default();
        p.keys_asked.clone()
    });
    (s, fake, asked, made_up)
}

/// A logout with a made-up `kid` that waited for the fetch is refused with
/// `400`, or with `503` and `Retry-After: 30` when it came in a later
/// millisecond than the fetch started.
#[track_caller]
fn made_up_refused(replies: &[Reply]) {
    for r in replies {
        let answer = (r.status, r.header("retry-after"));
        assert!(matches!(answer, (400, "") | (503, "30")), "{answer:?}");
    }
}

#[tokio::test]
async fn a_logout_signed_with_a_cached_key_is_taken_while_a_key_fetch_hangs() {
    let (s, fake, asked, made_up) = slow_refetch(std::time::Duration::from_secs(4), 16).await;
    let real = token(&fake, &json!({}));
    let forged: Vec<String> = (0..20)
        .map(|_| {
            let good = token(&fake, &json!({}));
            let (signed, _) = good.rsplit_once('.').unwrap();
            format!("{signed}.AAAA")
        })
        .collect();
    let extra = fake.with(|p| {
        p.kid = Some("made-up-16".to_owned());
        p.logout_token(&json!({}))
    });
    let held = futures::future::join_all(made_up.iter().map(|t| s.logout(t)));
    let meanwhile = async {
        asked.notified().await;
        let started = std::time::Instant::now();
        let forged = futures::future::join_all(forged.iter().map(|t| s.logout(t))).await;
        let extra = s.logout(&extra).await;
        let real = s.logout(&real).await;
        (forged, extra, real, started.elapsed())
    };
    let (held, (forged, extra, real, took)) = tokio::join!(held, meanwhile);
    made_up_refused(&held);
    for (i, r) in forged.iter().enumerate() {
        super::refused(r, &format!("forged {i}"));
    }
    later(&extra, "1", "a seventeenth waiting for the keys");
    assert_eq!(real.status, 200);
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    assert_eq!(fake.with(|p| p.key_fetches), 2);
}

#[tokio::test]
async fn a_logout_answers_503_when_16_wait_for_the_keys() {
    let (s, fake, asked, made_up) = slow_refetch(std::time::Duration::from_secs(2), 16).await;
    let extra = fake.with(|p| {
        p.kid = Some("made-up-16".to_owned());
        p.logout_token(&json!({}))
    });
    let held = futures::future::join_all(made_up.iter().map(|t| s.logout(t)));
    let meanwhile = async {
        asked.notified().await;
        let started = std::time::Instant::now();
        (s.logout(&extra).await, started.elapsed())
    };
    let (held, (full, took)) = tokio::join!(held, meanwhile);
    made_up_refused(&held);
    later(&full, "1", "a seventeenth waiting for the keys");
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn a_logout_the_busy_writer_cannot_take_is_logged_and_can_be_sent_again() {
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::unlimited(64);
    let _installed = crate::self_report::install(&sink);
    let (mut s, fake) = sso(|_| {}).await;
    s.app = super::super::connected(s.app, "192.0.2.5");
    let once = token(&fake, &json!({}));
    s.db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let touch = || {
        crate::store::Job::Account(crate::accounts::store::Change::Touch {
            session: crate::accounts::Secret::random().unwrap().hash(),
            at: 0,
        })
    };
    // The writer takes a first job and waits on the lock with it, so it
    // takes no job from the queue until the rollback. Filled before, the
    // writer could take a batch out of the full queue and make room for
    // the logout, which would then wait out the lock and fail.
    let mut queued = vec![crate::store::queue(&s.writer.ui, touch()).unwrap()];
    while !(s.writer.ui.is_empty() && matches!(s.writer.beat.state(), crate::beat::State::Busy(_)))
    {
        tokio::task::yield_now().await;
    }
    while let Ok(job) = crate::store::queue(&s.writer.ui, touch()) {
        queued.push(job);
    }
    let r = s.logout(&once).await;
    s.db.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        (r.status, &r.body, r.header("retry-after")),
        (503, &json!({"error": "the server is busy, try again"}), "1")
    );
    for job in queued {
        job.applied().await.unwrap();
    }
    assert_eq!(s.logout(&once).await.status, 200, "its jti was forgotten");
    let logged: Vec<String> = lines
        .try_iter()
        .filter(|l| l.message.contains("192.0.2.5"))
        .map(|l| l.message)
        .collect();
    assert_eq!(
        logged,
        ["a logout from 192.0.2.5 was not applied: the writer is busy"]
    );
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn a_sign_in_a_logout_ended_lands_on_the_login_page_when_its_session_cannot_be_deleted() {
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::unlimited(64);
    let _installed = crate::self_report::install(&sink);
    let (mut s, fake) = sso(|_| {}).await;
    s.app = super::super::connected(s.app, "192.0.2.6");
    s.invite(EMAIL, crate::time::now_ms());
    s.db.execute_batch(
        "CREATE TRIGGER kept BEFORE DELETE ON sessions BEGIN SELECT RAISE(ABORT, 'kept'); END",
    )
    .unwrap();
    let (pending, callback) = s.started(&fake, "/ui/").await;
    // The logout is issued after the ID token, so a second that ticks
    // before the fake mints the ID token cannot let the sign-in through.
    let logout = token(&fake, &json!({"iat": crate::time::now_ms() / 1000 + 30}));
    let touch = || {
        crate::store::Job::Account(crate::accounts::store::Change::Touch {
            session: crate::accounts::Secret::random().unwrap().hash(),
            at: 0,
        })
    };
    // The writer waits on the lock with a first job, so the sign-in's job
    // queues behind it, and the logout finds the queue full: it is kept in
    // memory, and no delete of its fails the sign-in's batch.
    s.db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let first = crate::store::queue(&s.writer.ui, touch()).unwrap();
    let writer = &s.writer.ui;
    let queued = |n: usize| async move {
        while writer.len() != n {
            tokio::task::yield_now().await;
        }
    };
    queued(0).await;
    let cookie = [("cookie", pending.as_str())];
    let back = s.get(&callback, &cookie);
    let raced = async {
        queued(1).await;
        let mut filler = Vec::new();
        while let Ok(job) = crate::store::queue(&s.writer.ui, touch()) {
            filler.push(job);
        }
        let r = s.logout(&logout).await;
        s.db.execute_batch("ROLLBACK").unwrap();
        (r, filler)
    };
    let (back, (logout, _filler)) = tokio::join!(back, raced);
    first.applied().await.unwrap();
    assert_eq!(
        (back.status, back.header("location")),
        (303, "/ui/login?failed=ended")
    );
    assert_eq!((logout.status, logout.header("retry-after")), (503, "1"));
    assert_eq!(s.sessions(), 1, "the trigger kept it");
    let logged: Vec<String> = lines
        .try_iter()
        .filter(|l| l.message.contains("192.0.2.6"))
        .map(|l| l.message)
        .collect();
    assert_eq!(
        logged,
        [
            "a logout from 192.0.2.6 was not applied: the writer is busy",
            "the session of a sign-in from 192.0.2.6 that a logout ended could not be deleted: kept",
            "a sign-in from 192.0.2.6 failed: a logout from the provider ended this session"
        ]
    );
}
