//! The uploader and the store marker: a server that lost it, one that
//! stops, and the end of an upload.
use crate::logs::store::cold::Kind;

use super::{
    super::{layout, marker, marker::Lease, remote, stub::Stub, turn::tests::ten_days_back},
    Link,
    send::renew_during,
    tests::{MARKER, objects, on_disk, with_store},
};
use crate::cold_store::{
    client::Cancel,
    fake::{Denied, Fake},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// How far ahead of the real one the wall clock of [`ahead`] is, in
/// seconds. Only one test reads it.
static AHEAD: AtomicI64 = AtomicI64::new(0);

fn ahead() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(AHEAD.load(Ordering::SeqCst))
}

/// The same as [`AHEAD`] for [`late`], which another test reads.
static LATE: AtomicI64 = AtomicI64::new(0);

fn late() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(LATE.load(Ordering::SeqCst))
}

/// The same as [`AHEAD`] for [`stalled`], which another test reads.
static STALLED: AtomicI64 = AtomicI64::new(0);

fn stalled() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(STALLED.load(Ordering::SeqCst))
}

/// Whether the marker on `fake` says its writer let it go.
fn released(fake: &Fake) -> bool {
    let text = String::from_utf8(fake.object(MARKER).unwrap()).unwrap();
    assert!(text.contains(r#""released":"#), "{text}");
    text.contains(r#""released":true"#)
}

#[test]
fn a_copy_of_the_data_directory_that_lost_the_marker_uploads_nothing() {
    let (dir, mut state, day) = ten_days_back("cold-upload-copy");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    // This server stalls past 15 minutes, and a server of a copy of its
    // data directory, its holder id with it, takes the marker over.
    fake.backdate(MARKER, Duration::from_mins(16));
    let remote = state.cold.remote.clone().unwrap();
    let mut copy = Lease::new(&dir).unwrap();
    copy.hold(&remote).unwrap();
    let theirs = fake.object(MARKER).unwrap();
    state.turn_cold(day).unwrap();
    up.lease.always_due();
    for _ in 0..2 {
        let e = up.pass().unwrap_err();
        assert!(marker::is_lost(&e), "{e:#}");
        state.settle_uploads().unwrap();
        assert!(objects(&fake).is_empty(), "nothing written");
        assert_eq!(fake.object(MARKER).unwrap(), theirs, "not taken back");
        assert_eq!(on_disk(&dir, day), (2, 0));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_stopped_uploader_lets_the_marker_go_and_a_restart_takes_it_at_once() {
    let (dir, state, _day) = ten_days_back("cold-upload-release");
    let fake = Fake::start();
    let r = remote::fake(&fake);
    // The first pass holds the marker, and stopping lets it go.
    let mut link = Link::start(&dir, Arc::clone(&r), state.overrides.lock.clone()).unwrap();
    link.stop();
    let text = String::from_utf8(fake.object(MARKER).unwrap()).unwrap();
    assert!(text.contains(r#""released":true"#), "{text}");
    let before = fake.counts().puts;
    Lease::new(&dir).unwrap().hold(&r).unwrap();
    assert!(fake.counts().puts > before, "taken at once");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_server_that_stops_cancels_its_upload_and_keeps_the_marker() {
    let (dir, mut state, day) = ten_days_back("cold-upload-stop");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let (hung, hangs) = mpsc::sync_channel(4);
    fake.faults().hang_uploads = Some(hung);
    let r = remote::fake(&fake);
    let mut link = Link::start(&dir, Arc::clone(&r), state.overrides.lock.clone()).unwrap();
    hangs.recv().unwrap();
    // The upload hangs; the stop cancels it, well before the 10 s it
    // waits for the thread and the PUT itself may take. The PUT may still
    // land, so the thread keeps the marker, and a restart waits.
    let stopping = Instant::now();
    link.stop();
    assert!(stopping.elapsed() < Duration::from_secs(5), "cancelled");
    let text = String::from_utf8(fake.object(MARKER).unwrap()).unwrap();
    fake.faults().hang_uploads = None;
    assert!(text.contains(r#""released":false"#), "{text}");
    let e = Lease::new(&dir).unwrap().hold(&r).unwrap_err();
    assert!(marker::is_lost(&e), "{e:#}");
    assert!(objects(&fake).is_empty(), "nothing written");
    assert_eq!(on_disk(&dir, day), (2, 0), "the files stay local");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_write_the_store_failed_keeps_the_marker_for_two_minutes_whatever_pass_followed() {
    let (dir, mut state, day) = ten_days_back("cold-upload-unanswered");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.pass().unwrap();
    state.settle_uploads().unwrap();
    // Retention cuts a file. Its DELETE gets a 503, which a store may
    // send after it deleted; a nudge starts the next pass at once, and
    // that one deletes it.
    state.tombstones(day, 1, &[1]).unwrap();
    std::fs::remove_file(layout::stub(
        Kind::Logs,
        &layout::segment_dir(&dir, day, 1),
        1,
    ))
    .unwrap();
    fake.faults().fail_next = 1;
    up.pass().unwrap();
    assert_eq!(objects(&fake).len(), 2, "not deleted");
    up.pass().unwrap();
    assert_eq!(objects(&fake).len(), 1, "deleted");
    up.end();
    assert!(!released(&fake), "kept");
    // Past 2 minutes, the write had time to land.
    up.unanswered = Instant::now().checked_sub(Duration::from_mins(3));
    up.end();
    assert!(released(&fake), "let go");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_upload_a_failing_renewal_cancelled_keeps_the_marker() {
    let (dir, mut state, day) = ten_days_back("cold-upload-renewal-cancel");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.lease.set_clock(stalled);
    up.pass().unwrap();
    state.turn_cold(day).unwrap();
    let (hung, hangs) = mpsc::sync_channel(4);
    fake.faults().hang_uploads = Some(hung);
    let e = std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel();
        let up = &mut up;
        s.spawn(move || {
            let _gone = tx.send(up.pass());
        });
        hangs.recv().unwrap();
        // The store fails every renewal for 10 minutes while the upload
        // hangs: the upload is cancelled with the renewal's error.
        STALLED.store(10 * 60, Ordering::SeqCst);
        fake.faults().down = true;
        let ended = rx.recv_timeout(Duration::from_secs(5));
        fake.faults().hang_uploads = None;
        ended.expect("cancelled").unwrap_err()
    });
    assert!(format!("{e:#}").contains("renewing the marker"), "{e:#}");
    // The cancelled PUT may still land, so the stop keeps the marker.
    fake.faults().down = false;
    up.end();
    assert!(!released(&fake), "kept");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_upload_that_ends_past_half_the_lease_renews_it_before_the_hand_over() {
    let (dir, mut state, day) = ten_days_back("cold-upload-half");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.lease.set_clock(ahead);
    up.pass().unwrap();
    state.turn_cold(day).unwrap();
    // 3 minutes after the last renewal: not due, but over half of it, so
    // the writer would have under 2.5 minutes to settle the file.
    AHEAD.store(3 * 60, Ordering::SeqCst);
    let before = fake.object(MARKER).unwrap();
    up.pass().unwrap();
    assert_ne!(fake.object(MARKER).unwrap(), before, "renewed");
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (0, 2));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_check_the_store_fails_after_an_upload_is_tried_again() {
    let (dir, mut state, day) = ten_days_back("cold-upload-check-again");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    fake.faults().fail_heads = 2;
    up.pass().unwrap();
    assert_eq!(fake.faults().fail_heads, 0);
    state.settle_uploads().unwrap();
    assert_eq!(objects(&fake).len(), 2);
    assert_eq!(on_disk(&dir, day), (0, 2));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_check_that_keeps_failing_is_tried_ten_times_and_warns_once() {
    let (dir, mut state, day) = ten_days_back("cold-upload-check-tries");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    // The marker answers, so the lease stays young; the HEAD never does.
    fake.faults().fail_heads = u32::MAX;
    let e = up.pass().unwrap_err();
    let text = format!("{e:#}");
    assert!(text.contains("503"), "{text}");
    assert_eq!(fake.counts().heads, 10, "tried 10 times");
    assert_eq!(up.warned.len(), 1, "{:?}", up.warned);
    assert!(up.warned[0].contains("after its upload"), "{:?}", up.warned);
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (2, 0), "the files stay local");
    // The next pass checks the object it sent before, and sends only the
    // other file.
    let sent = fake.counts().checksums;
    fake.faults().fail_heads = 0;
    up.pass().unwrap();
    assert_eq!(fake.counts().checksums - sent, 1, "not sent again");
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (0, 2));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_check_the_store_refuses_is_not_tried_again() {
    let (dir, mut state, day) = ten_days_back("cold-upload-check-refused");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    fake.faults().denied = Denied::Heads;
    let e = up.pass().unwrap_err();
    let text = format!("{e:#}");
    assert!(text.contains("answered 403"), "{text}");
    // A retry warns first; the fake counts no request it refuses.
    assert!(up.warned.is_empty(), "not tried again: {:?}", up.warned);
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (2, 0), "the files stay local");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_check_the_store_answers_wrongly_is_not_tried_again() {
    let (dir, mut state, day) = ten_days_back("cold-upload-check-wrong");
    state.turn_cold(day).unwrap();
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    // The store answers the ranged GET with other bytes than asked: an
    // answer, though without a status to tell it from none.
    fake.faults().wrong_range = 1;
    let e = up.pass().unwrap_err();
    let text = format!("{e:#}");
    assert!(text.contains("other bytes than asked"), "{text}");
    assert!(up.warned.is_empty(), "not tried again: {:?}", up.warned);
    assert_eq!(fake.counts().ranges, 1, "one ranged GET");
    state.settle_uploads().unwrap();
    assert_eq!(on_disk(&dir, day), (2, 0), "the files stay local");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_check_that_keeps_failing_ends_once_the_lease_is_late_and_is_not_called_lost() {
    let (dir, mut state, day) = ten_days_back("cold-upload-check-late");
    let fake = Fake::start();
    let mut up = with_store(&fake, &dir, &mut state);
    up.lease.set_clock(late);
    up.pass().unwrap();
    state.turn_cold(day).unwrap();
    let seq = layout::segments(&dir, day).unwrap()[0];
    let (_, path) =
        layout::local_files(Kind::Logs, &layout::segment_dir(&dir, day, seq)).unwrap()[0].clone();
    let stub = Stub::of(&path, Kind::Logs).unwrap();
    // The store answers nothing for 10 minutes after the upload: neither
    // the renewal nor the check, and another server may soon take over.
    LATE.store(10 * 60, Ordering::SeqCst);
    fake.faults().down = true;
    let e = up
        .finish("davy/logs/x.dlc", &stub, "\"x\"", "x")
        .unwrap_err();
    let text = format!("{e:#}");
    assert!(!marker::is_lost(&e), "{text}");
    assert!(
        text.starts_with("renewing the marker during the upload: "),
        "{text}"
    );
    assert!(text.contains("503") && !text.contains("lost"), "{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_renewal_refused_twice_without_a_read_cancels_the_upload() {
    let root = crate::test_support::scratch("cold-upload-refused-twice");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut a = Lease::new(&root.join("a")).unwrap();
    a.hold(&remote).unwrap();
    // A stalls past 15 minutes, and B takes the marker over; A's reads of
    // the marker fail from then on.
    fake.backdate(MARKER, Duration::from_mins(16));
    Lease::new(&root.join("b")).unwrap().hold(&remote).unwrap();
    a.always_due();
    fake.faults().denied = Denied::Reads;
    let cancel = Cancel::new();
    // One refusal says nothing for sure: the store may have taken a write
    // of A's whose answer never came. The upload goes on.
    assert!(renew_during(&mut a, &remote, &cancel).is_none());
    assert!(!cancel.cancelled());
    // A second one in a row: most likely another server holds it.
    let e = renew_during(&mut a, &remote, &cancel).expect("cancelled");
    assert!(cancel.cancelled());
    assert!(!marker::is_lost(&e), "{e:#}");
    std::fs::remove_dir_all(root).unwrap();
}
