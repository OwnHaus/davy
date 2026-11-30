use super::{super::remote, Lease};
use crate::{cold_store::fake::Fake, test_support::scratch};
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
    assert!(format!("{e:#}").contains("another server holds"), "{e:#}");
    assert_eq!(fake.object(MARKER).unwrap(), theirs, "nothing written");
    std::fs::remove_dir_all(&root).unwrap();
}
