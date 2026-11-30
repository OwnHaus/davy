//! The uploader and the store marker: a server that lost it, and one
//! that stops.

use super::{
    super::{marker, marker::Lease, remote, turn::tests::ten_days_back},
    Link,
    tests::{MARKER, objects, on_disk, with_store},
};
use crate::cold_store::fake::Fake;
use std::{sync::Arc, time::Duration};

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
