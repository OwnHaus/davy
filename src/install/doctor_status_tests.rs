use super::*;

/// 2026-12-07T13:00:00Z, day 20,794.
const NOW: i64 = 1_796_648_400_000;
const TODAY: i64 = 20_794;

#[test]
fn a_rollup_that_lags_past_a_day_beyond_the_30_warns() {
    assert_eq!(
        check(None, NOW),
        ok("status rollup", "every closed day is rolled")
    );
    assert_eq!(
        check(Some(Day(TODAY - 1)), NOW),
        ok("status rollup", "rolling from 2026-12-06")
    );
    assert_eq!(
        check(Some(Day(TODAY - 30)), NOW),
        ok("status rollup", "rolling from 2026-11-07")
    );
    // Day TODAY-31 starts 31 days and 13 hours back.
    assert_eq!(
        check(Some(Day(TODAY - 31)), NOW),
        not_ok(
            "status rollup",
            Status::Warn,
            "the oldest day still to roll is 2026-11-06, 31 days back, so checks and \
             incidents older than 30 days are kept until it is rolled",
            "keep davy serve running; its sweep rolls the oldest days first",
        )
    );
}

#[test]
fn a_store_without_a_component_has_no_check() {
    let mut c = Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    assert_eq!(read(&c, NOW).unwrap(), None);
    let bare = Connection::open_in_memory().unwrap();
    assert_eq!(read(&bare, NOW).unwrap(), None);
}
