//! Back-channel logout when Davy is busy: the slots that check logout
//! tokens, their queue, and a writer that cannot take the logout.

use super::{Fake, Reply, Ui, later, sso, token, walled};
use serde_json::json;
use std::sync::{Arc, atomic::Ordering};

/// Davy with its keys fetched 30 seconds ago, so a made-up `kid` fetches
/// them again, and that fetch answers after `delay`. Returns when the key
/// set is asked, and four logout tokens with a made-up `kid`.
async fn slow_refetch(
    delay: std::time::Duration,
) -> (Ui, Fake, Arc<tokio::sync::Notify>, Vec<String>) {
    let (s, fake, skew) = walled().await;
    assert_eq!(s.logout(&token(&fake, &json!({}))).await.status, 200);
    skew.store(30_000, Ordering::Relaxed);
    let made_up = (0..4)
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

/// A logout with a made-up `kid` that held a slot through the fetch is
/// refused with `400`, or with `503` and `Retry-After: 30` when it came in
/// a later millisecond than the fetch started.
#[track_caller]
fn made_up_refused(replies: &[Reply]) {
    for r in replies {
        let answer = (r.status, r.header("retry-after"));
        assert!(matches!(answer, (400, "") | (503, "30")), "{answer:?}");
    }
}

#[tokio::test]
async fn a_logout_waits_out_a_key_fetch_that_holds_every_slot() {
    let (s, fake, asked, made_up) = slow_refetch(std::time::Duration::from_secs(1)).await;
    let real = token(&fake, &json!({}));
    let meanwhile = async {
        asked.notified().await;
        s.logout(&real).await
    };
    let held = futures::future::join_all(made_up.iter().map(|t| s.logout(t)));
    let (held, real) = tokio::join!(held, meanwhile);
    made_up_refused(&held);
    assert_eq!(real.status, 200);
    assert_eq!(fake.with(|p| p.key_fetches), 2);
}

#[tokio::test]
async fn a_logout_answers_503_when_16_wait_or_no_slot_frees_in_3_seconds() {
    let (s, fake, asked, made_up) = slow_refetch(std::time::Duration::from_secs(4)).await;
    let waiting: Vec<String> = (0..16).map(|_| token(&fake, &json!({}))).collect();
    let extra = token(&fake, &json!({}));
    let held = futures::future::join_all(made_up.iter().map(|t| s.logout(t)));
    let meanwhile = async {
        asked.notified().await;
        let queued = futures::future::join_all(waiting.iter().map(|t| s.logout(t)));
        let full = async {
            let started = std::time::Instant::now();
            (s.logout(&extra).await, started.elapsed())
        };
        tokio::join!(queued, full)
    };
    let (held, (queued, (full, took))) = tokio::join!(held, meanwhile);
    made_up_refused(&held);
    for (i, r) in queued.iter().enumerate() {
        later(r, "1", &format!("waiting {i}"));
    }
    later(&full, "1", "a seventeenth waiting");
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    assert_eq!(
        s.logout(&waiting[0]).await.status,
        200,
        "its jti was not taken"
    );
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
    let mut queued = Vec::new();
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
