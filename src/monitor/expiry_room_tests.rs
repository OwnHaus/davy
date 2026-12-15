//! Expiry warnings wait for room in the outbox: a warning that a full
//! channel would drop writes no row, so a later check or lookup sends it
//! once, after the channel drained.

use super::cert_warn_tests::{OLD, api, check};
use super::checkin_store_tests::ms;
use super::expiry::Registration;
use super::rdap_store_tests::{ENDS, looked, shop};
use rusqlite::Connection;

/// Fills channel 1 with 100 unsent expiry warnings.
fn fill(c: &Connection) {
    c.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO notifications(channel_id,type,payload,created_at,next_at)
         SELECT 1,'monitor.expiring','',0,0 FROM n",
    )
    .unwrap();
}

/// Marks every queued row sent, as the notifier would.
fn delivered(c: &Connection) {
    c.execute("UPDATE notifications SET sent_at=1", []).unwrap();
}

/// The warning rows, the unsent warnings and the channel's `dropped`.
fn state(c: &Connection) -> (i64, i64, i64) {
    c.query_row(
        "SELECT (SELECT count(*) FROM expiry_warnings),
           (SELECT count(*) FROM notifications WHERE type='monitor.expiring' AND sent_at IS NULL),
           (SELECT dropped FROM channels WHERE id=1)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

#[test]
fn a_certificate_warning_with_no_room_is_sent_once_by_a_check_after_the_channel_drained() {
    let (c, id) = api();
    fill(&c);
    check(&c, id, OLD, "2026-12-16T00:00:00Z");
    assert_eq!(state(&c), (0, 100, 0));
    delivered(&c);
    check(&c, id, OLD, "2026-12-16T00:01:00Z");
    check(&c, id, OLD, "2026-12-16T00:02:00Z");
    assert_eq!(state(&c), (1, 1, 0));
}

#[test]
fn a_domain_warning_with_no_room_writes_nothing_and_looks_again_within_the_hour() {
    let c = shop();
    fill(&c);
    let at = ms("2026-12-15T00:00:00Z");
    looked(&c, at, Registration::Expires(ms(ENDS)), None);
    assert_eq!(state(&c), (0, 100, 0));
    let next: i64 = c
        .query_row(
            "SELECT next_at FROM rdap_domains WHERE name='example.com'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(next, at + 3_600_000);
    delivered(&c);
    looked(&c, next, Registration::Expires(ms(ENDS)), None);
    looked(&c, next + 60_000, Registration::Expires(ms(ENDS)), None);
    assert_eq!(state(&c), (1, 1, 0));
}

#[test]
fn a_domain_warning_with_room_keeps_the_daily_lookup() {
    let c = shop();
    let at = ms("2026-12-15T00:00:00Z");
    looked(&c, at, Registration::Expires(ms(ENDS)), None);
    let next: i64 = c
        .query_row(
            "SELECT next_at FROM rdap_domains WHERE name='example.com'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((state(&c), next), ((1, 1, 0), at + 86_400_000));
}
