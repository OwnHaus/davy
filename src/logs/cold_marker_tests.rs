use super::{super::remote, Lease, is_lost};
use crate::{
    cold_store::fake::{Denied, Fake},
    test_support::scratch,
};
use std::{
    sync::atomic::{AtomicI64, Ordering},
    time::Duration,
};

const MARKER: &str = "bucket/davy/logs/davy-store.json";

/// How far ahead of the real one the wall clock of [`ahead`] is, in
/// seconds. Only one test reads it.
static AHEAD: AtomicI64 = AtomicI64::new(0);

fn ahead() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(AHEAD.load(Ordering::SeqCst))
}

/// The same as [`AHEAD`] for [`due`], which another test reads.
static DUE: AtomicI64 = AtomicI64::new(0);

fn due() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(DUE.load(Ordering::SeqCst))
}

#[test]
fn a_wall_clock_that_jumped_ahead_makes_the_lease_due_then_possibly_lost() {
    let root = scratch("cold-marker-wall");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut lease = Lease::new(&root.join("a")).unwrap();
    lease.set_clock(ahead);
    lease.hold(&remote).unwrap();
    // Suspended for 6 minutes, which the monotonic clock may not count:
    // due, and renewed with one write.
    AHEAD.store(6 * 60, Ordering::SeqCst);
    let before = fake.counts().puts;
    lease.hold(&remote).unwrap();
    assert_eq!(fake.counts().puts - before, 1, "renewed");
    // Suspended 16 minutes more, as long as another server waits before it
    // takes the marker over, and it did: the renewal is refused, and
    // this server writes nothing.
    AHEAD.store(22 * 60, Ordering::SeqCst);
    fake.backdate(MARKER, Duration::from_mins(16));
    Lease::new(&root.join("b")).unwrap().hold(&remote).unwrap();
    let theirs = fake.object(MARKER).unwrap();
    let e = lease.hold(&remote).unwrap_err();
    assert!(
        format!("{e:#}").contains("refused this server's renewal"),
        "{e:#}"
    );
    assert_eq!(fake.object(MARKER).unwrap(), theirs, "nothing written");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn two_servers_of_a_copied_data_directory_never_both_hold() {
    let root = scratch("cold-marker-copy");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    // Two leases of one root share its holder id, as two servers of a data
    // directory copied file by file do.
    let mut a = Lease::new(&root).unwrap();
    let mut b = Lease::new(&root).unwrap();
    a.hold(&remote).unwrap();
    a.always_due();
    for _ in 0..2 {
        let e = b.hold(&remote).unwrap_err();
        assert!(is_lost(&e), "{e:#}");
        assert!(format!("{e:#}").contains("a copy of it"), "{e:#}");
        a.hold(&remote).unwrap();
    }
    // A stalls past 15 minutes and B takes the marker over. A's renewal is
    // refused: it is lost, not taken back, and A waits as any server does.
    fake.backdate(MARKER, Duration::from_mins(16));
    b.hold(&remote).unwrap();
    let theirs = fake.object(MARKER).unwrap();
    let e = a.hold(&remote).unwrap_err();
    assert!(is_lost(&e), "{e:#}");
    assert!(
        format!("{e:#}").contains("refused this server's renewal"),
        "{e:#}"
    );
    let e = a.hold(&remote).unwrap_err();
    assert!(is_lost(&e), "{e:#}");
    assert!(format!("{e:#}").contains("another server holds"), "{e:#}");
    assert_eq!(fake.object(MARKER).unwrap(), theirs, "nothing written");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_clean_stop_is_taken_over_at_once_and_a_crash_after_15_minutes() {
    let root = scratch("cold-marker-restart");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut first = Lease::new(&root).unwrap();
    first.hold(&remote).unwrap();
    first.release(&remote).unwrap();
    // Restarted after a clean stop: held at once.
    let mut second = Lease::new(&root).unwrap();
    second.hold(&remote).unwrap();
    // Restarted after a crash, which let nothing go: it waits until the
    // marker has not been renewed for 15 minutes.
    drop(second);
    let mut third = Lease::new(&root).unwrap();
    let e = third.hold(&remote).unwrap_err();
    assert!(is_lost(&e), "{e:#}");
    fake.backdate(MARKER, Duration::from_mins(16));
    third.hold(&remote).unwrap();
    // A marker let go is anyone's at once, another holder's too.
    third.release(&remote).unwrap();
    Lease::new(&root.join("elsewhere"))
        .unwrap()
        .hold(&remote)
        .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_store_that_never_sends_etags_is_refused_before_holding() {
    let root = scratch("cold-marker-etagless");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut lease = Lease::new(&root).unwrap();
    // Past the check of conditional PUTs, which refuses such a store too.
    lease.skip_conditions();
    fake.faults().etagless = u32::MAX;
    for _ in 0..2 {
        let e = lease.hold(&remote).unwrap_err();
        let text = format!("{e:#}");
        assert!(!is_lost(&e), "{text}");
        assert!(
            text.contains("without an ETag: a store must send one"),
            "{text}"
        );
        assert!(lease.held().is_none(), "not held");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_bucket_that_is_gone_fails_a_take_without_calling_the_marker_lost() {
    let root = scratch("cold-marker-no-bucket");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut lease = Lease::new(&root).unwrap();
    lease.skip_conditions();
    fake.faults().no_bucket = true;
    let e = lease.hold(&remote).unwrap_err();
    let text = format!("{e:#}");
    assert!(!is_lost(&e), "{text}");
    assert!(text.contains("404 NoSuchBucket"), "{text}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_clone_of_the_running_process_never_takes_the_marker_back() {
    let root = scratch("cold-marker-clone");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut a = Lease::new(&root).unwrap();
    a.hold(&remote).unwrap();
    a.always_due();
    // A VM snapshot with its memory: the clone shares the holder, the run
    // and the last ETag.
    let mut clone = a.clone_process();
    a.hold(&remote).unwrap();
    let ours = fake.object(MARKER).unwrap();
    for _ in 0..2 {
        let e = clone.hold(&remote).unwrap_err();
        assert!(is_lost(&e), "{e:#}");
        assert_eq!(fake.object(MARKER).unwrap(), ours, "nothing written");
    }
    a.hold(&remote).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_renewal_whose_read_back_failed_is_written_over_on_the_next() {
    let root = scratch("cold-marker-read-back");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut lease = Lease::new(&root).unwrap();
    lease.hold(&remote).unwrap();
    lease.always_due();
    // The store takes the renewal, but its read back fails: the lease
    // keeps the ETag before it, which the store now refuses.
    fake.faults().denied = Denied::Reads;
    let e = lease.hold(&remote).unwrap_err();
    assert!(!is_lost(&e), "{e:#}");
    fake.faults().denied = Denied::Nothing;
    let landed = fake.object(MARKER).unwrap();
    lease.hold(&remote).unwrap();
    assert_ne!(fake.object(MARKER).unwrap(), landed, "written over");
    lease.hold(&remote).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_refused_renewal_whose_read_failed_stays_due() {
    let root = scratch("cold-marker-refused-due");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut a = Lease::new(&root.join("a")).unwrap();
    a.set_clock(due);
    a.hold(&remote).unwrap();
    // A stalls past 15 minutes, and B takes the marker over.
    fake.backdate(MARKER, Duration::from_mins(16));
    Lease::new(&root.join("b")).unwrap().hold(&remote).unwrap();
    // A's renewal is refused, and the read of the marker after it fails.
    DUE.store(6 * 60, Ordering::SeqCst);
    fake.faults().denied = Denied::Reads;
    let e = a.hold(&remote).unwrap_err();
    assert!(!is_lost(&e), "{e:#}");
    fake.faults().denied = Denied::Nothing;
    // The wall clock is back, so the last renewal is young again: still
    // due, and the renewal finds the marker lost.
    DUE.store(0, Ordering::SeqCst);
    let e = a.hold(&remote).unwrap_err();
    assert!(is_lost(&e), "{e:#}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_release_after_a_takeover_writes_nothing() {
    let root = scratch("cold-marker-release-taken");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut a = Lease::new(&root.join("a")).unwrap();
    a.hold(&remote).unwrap();
    fake.backdate(MARKER, Duration::from_mins(16));
    Lease::new(&root.join("b")).unwrap().hold(&remote).unwrap();
    let theirs = fake.object(MARKER).unwrap();
    let e = a.release(&remote).unwrap_err();
    assert!(is_lost(&e), "{e:#}");
    assert!(format!("{e:#}").contains("refused the write"), "{e:#}");
    assert_eq!(fake.object(MARKER).unwrap(), theirs, "nothing written");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_marker_gone_at_a_renewal_is_lost_and_not_written_again() {
    let root = scratch("cold-marker-gone");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut lease = Lease::new(&root).unwrap();
    lease.hold(&remote).unwrap();
    lease.always_due();
    assert!(fake.remove(MARKER));
    let e = lease.hold(&remote).unwrap_err();
    assert!(is_lost(&e), "{e:#}");
    assert!(format!("{e:#}").contains("which is gone"), "{e:#}");
    assert!(fake.object(MARKER).is_none(), "not written again");
    // The next try takes it as any server would.
    lease.hold(&remote).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_bucket_that_is_gone_fails_a_renewal_without_calling_the_marker_lost() {
    let root = scratch("cold-marker-no-bucket-renewal");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut lease = Lease::new(&root).unwrap();
    lease.hold(&remote).unwrap();
    lease.always_due();
    fake.faults().no_bucket = true;
    let e = lease.hold(&remote).unwrap_err();
    let text = format!("{e:#}");
    assert!(!is_lost(&e), "{text}");
    assert!(text.contains("404 NoSuchBucket"), "{text}");
    fake.faults().no_bucket = false;
    lease.hold(&remote).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_take_that_writes_nothing_keeps_no_write_id() {
    let root = scratch("cold-marker-no-id");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    Lease::new(&root.join("a")).unwrap().hold(&remote).unwrap();
    // B waits on A's marker for longer than it keeps ids, which would
    // push out the id of a write of B's that may hold.
    let mut b = Lease::new(&root.join("b")).unwrap();
    for _ in 0..20 {
        assert!(is_lost(&b.hold(&remote).unwrap_err()));
    }
    assert!(b.sent.is_empty(), "{:?}", b.sent);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_take_whose_answer_was_lost_is_written_over_at_once() {
    let root = scratch("cold-marker-lost-answer");
    let fake = Fake::start();
    let remote = remote::fake(&fake);
    let mut lease = Lease::new(&root.join("a")).unwrap();
    lease.skip_conditions();
    // The store writes the marker, and its answer never comes back.
    fake.faults().lost_answers = 1;
    let e = lease.hold(&remote).unwrap_err();
    assert!(!is_lost(&e), "{e:#}");
    assert!(lease.held().is_none());
    let landed = fake.object(MARKER).expect("the write landed");
    // The next take finds its own write, made a moment ago, and writes
    // over it rather than wait 15 minutes as for another server's.
    lease.hold(&remote).unwrap();
    assert!(lease.held().is_some());
    assert_ne!(fake.object(MARKER).unwrap(), landed, "written over");
    std::fs::remove_dir_all(&root).unwrap();
}
