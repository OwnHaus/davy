//! The folds the status cache keeps between rebuilds: how many check
//! rows each pass reads, and that every view through them equals one
//! that reads each day whole.

use super::*;
use crate::status::view;

/// One pass at `now` over `pages`: feeds `folds` and views each page
/// through them, as the cache's rebuild does, and checks each view
/// against one that reads every day whole. Gives the rows the pass read.
fn pass(c: &Connection, folds: &mut Folds, pages: &[i64], now: i64) -> u64 {
    let before = folds.rows();
    let tx = c.unchecked_transaction().unwrap();
    folds.feed(&tx, now).unwrap();
    for &page in pages {
        let kept = view::view_with(&tx, page, now, folds).unwrap();
        assert_eq!(kept, view::view(&tx, page, now).unwrap(), "page {page}");
    }
    folds.rows() - before
}

fn check(c: &Connection, monitor: i64, at: i64) {
    c.execute(
        "INSERT INTO checks(monitor_id,at,ok) VALUES(?1,?2,1)",
        params![monitor, at],
    )
    .unwrap();
}

#[test]
fn a_pass_reads_the_new_checks_and_a_day_again_only_when_it_must() {
    let c = memory();
    let pages = [page(&c, "status"), page(&c, "other")];
    let ms: Vec<i64> = (0..3)
        .map(|n| monitor(&c, &format!("api {n}"), 1, NOW - 2 * DAY_MS))
        .collect();
    for &m in &ms {
        component(&c, "status", m, NOW - DAY_MS, false);
        checks(&c, m, Day(TODAY - 1).start(), NOW, MIN);
    }
    component(&c, "other", ms[0], NOW - DAY_MS, false);
    let mut folds = Folds::default();
    assert_eq!(
        pass(&c, &mut folds, &pages, NOW),
        3 * (1440 + 780),
        "yesterday and today of each monitor once, though api 0 is on both pages"
    );
    for &m in &ms {
        check(&c, m, NOW + 30_000);
    }
    assert_eq!(pass(&c, &mut folds, &pages, NOW + MIN), 3, "the new checks");
    assert_eq!(pass(&c, &mut folds, &pages, NOW + MIN), 0);
    check(&c, ms[1], NOW - 15_000);
    assert_eq!(
        pass(&c, &mut folds, &pages, NOW + MIN),
        1 + 782,
        "a check older than the last one fed reads its day again"
    );
    c.execute(
        "INSERT INTO monitor_every(monitor_id,since,every_s) VALUES(?1,?2,300)",
        params![ms[2], NOW + MIN],
    )
    .unwrap();
    assert_eq!(
        pass(&c, &mut folds, &pages, NOW + 2 * MIN),
        1440 + 781,
        "a new interval judges both days again"
    );
    // The newest check goes and a new one takes its rowid: the feed would
    // miss it, so every day is read again.
    c.execute(
        "DELETE FROM checks WHERE rowid=(SELECT max(rowid) FROM checks)",
        [],
    )
    .unwrap();
    check(&c, ms[0], NOW + 4 * MIN);
    assert_eq!(
        pass(&c, &mut folds, &pages, NOW + 5 * MIN),
        3 * 1440 + 782 + 781 + 781
    );
    assert_eq!(pass(&c, &mut folds, &pages, NOW + 5 * MIN), 0);
}

#[test]
fn a_kept_day_folds_as_a_whole_read_through_gaps_and_midnight() {
    let c = memory();
    let pages = [page(&c, "status")];
    let m = monitor(&c, "api", 1, NOW - 2 * DAY_MS);
    component(&c, "status", m, NOW - DAY_MS, false);
    let midnight = Day(TODAY).start();
    checks(&c, m, midnight - 2 * HOUR, midnight - HOUR, MIN);
    let mut folds = Folds::default();
    pass(&c, &mut folds, &pages, midnight - 30 * MIN);
    // Davy comes back after an hour away, across midnight, and fails.
    checks(&c, m, midnight + 10 * MIN, midnight + 20 * MIN, MIN);
    let incident = "INSERT INTO incidents(monitor_id,started_at,reason) VALUES(?1,?2,'503')";
    c.execute(incident, params![m, midnight + 15 * MIN])
        .unwrap();
    let now = midnight + 20 * MIN;
    assert_eq!(
        pass(&c, &mut folds, &pages, now),
        10 + 10,
        "the new checks, then today's first fold, as yesterday is kept"
    );
    let r = folds.read(&c, m, Day(TODAY), now, false).unwrap();
    assert_eq!(r, read(&c, m, Day(TODAY), now).unwrap());
    assert_eq!((r.unseen_ms, r.down_ms), (10 * MIN + 30_000, 5 * MIN));
    let yesterday = folds.read(&c, m, Day(TODAY - 1), now, false).unwrap();
    assert_eq!(yesterday, read(&c, m, Day(TODAY - 1), now).unwrap());
    assert_eq!(folds.rows(), 60 + 20);
}
