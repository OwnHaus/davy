//! What the public saw stays as it was: a day rolled again near the end
//! of the checks kept, a mark on a day older than them, and `updated`.

use super::*;
use crate::{
    monitor::{Outcome, cert::Certificate, check::Checked, retention},
    status::store::{PageEdit, edit_page, remove_component},
};

const AMPLE: Duration = Duration::from_hours(1);

fn row(c: &Connection, monitor: i64, day: i64) -> (i64, i64) {
    c.query_row(
        "SELECT unseen_ms, down_ms FROM status_daily WHERE monitor_id=?1 AND day=?2",
        params![monitor, day],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn bar(v: &View, day: i64) -> Bar {
    *v.components[0]
        .bars
        .iter()
        .find(|b| b.day.0 == day)
        .unwrap()
}

fn up() -> Checked {
    Checked {
        outcome: Outcome::Up,
        status: Some(200),
        ms: 20,
        certificate: Certificate::None,
        url: None,
    }
}

/// Davy was stopped over the midnight that starts day D. D is rolled with
/// the last check before it. 29 days later D is the oldest day whose
/// checks are kept, the sweep keeps that check, and a maintenance on D
/// marks it again: the day keeps its value, live and stored.
#[test]
fn a_reroll_of_the_oldest_kept_day_keeps_its_value() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let d = Day(TODAY - 29);
    let api = component(&c, m, "API", Day(TODAY - 31).start(), false);
    // Checks each 10 minutes to 11:55 of the day before D, none while
    // Davy is stopped, then from 00:20 of D on.
    checks(&c, m, Day(TODAY - 31).start(), d.start() - 12 * HOUR);
    checks(&c, m, d.start() + 15 * MIN, NOW);
    // The monitor went down at 11:50 and was seen up again at 00:25.
    incident(
        &c,
        m,
        d.start() - 12 * HOUR - 10 * MIN,
        Some(d.start() + 25 * MIN),
    );
    let closed = d.end() + CLOSE_MS + MIN;
    roll(&c, closed, AMPLE).unwrap();
    // 00:00 to 00:20 is unseen, as the gap is longer than 3 intervals,
    // and 00:20 to 00:25 is down.
    assert_eq!(row(&c, m, d.0), (20 * MIN, 5 * MIN));
    assert_eq!(bar(&seen(&c, page, closed), d.0).down_min(), 5);

    // The sweeps of the next 29 days.
    let held = roll(&c, NOW - MIN, AMPLE).unwrap();
    assert_eq!(held, NOW - MIN - retention::KEEP_MS);
    retention::prune(&c, NOW - MIN, held, AMPLE).unwrap();
    let before: (i64, Option<i64>) = c
        .query_row(
            "SELECT count(*), max(at) FROM checks WHERE monitor_id=?1 AND at<?2",
            params![m, d.start()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(before, (1, Some(d.start() - 12 * HOUR - 5 * MIN)));
    assert_eq!(row(&c, m, d.0), (20 * MIN, 5 * MIN));

    // Ana records a past maintenance on D, 14:00 to 15:00, far from the
    // gap. It starts under 29 days back, so the store takes it.
    let mut work = notice(
        Kind::Maintenance,
        "Move",
        vec![(api, Effect::UnderMaintenance)],
    );
    work.window = Some((d.start() + 14 * HOUR, d.start() + 15 * HOUR));
    published(&c, &work, NOW);
    let marked: i64 = c
        .query_row(
            "SELECT count(*) FROM status_reroll WHERE day=?1",
            [d.0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marked, 1);

    let live = bar(&seen(&c, page, NOW), d.0);
    roll(&c, NOW, AMPLE).unwrap();
    let stored = bar(&seen(&c, page, NOW), d.0);
    assert_eq!(row(&c, m, d.0), (20 * MIN, 5 * MIN));
    assert_eq!((live.down_min(), stored.down_min()), (5, 5));
    assert_eq!((live.parts.maint_ms, stored.parts.maint_ms), (HOUR, HOUR));
}

/// The check kept before the oldest kept day goes once a newer check is
/// the last one before it.
#[test]
fn the_check_kept_before_the_oldest_kept_day_goes_when_the_day_moves_on() {
    let (c, _) = memory();
    let m = monitor(&c, 1, "api", "up");
    component(&c, m, "API", Day(TODAY - 33).start(), false);
    // One check at 00:05 of each day, from 33 days back.
    for d in TODAY - 33..=TODAY {
        c.execute(
            "INSERT INTO checks(monitor_id,at,ok) VALUES(?1,?2,1)",
            params![m, Day(d).start() + 5 * MIN],
        )
        .unwrap();
    }
    let kept = |at: i64| -> Vec<i64> {
        let held = roll(&c, at, AMPLE).unwrap();
        retention::prune(&c, at, held, AMPLE).unwrap();
        c.prepare("SELECT at FROM checks WHERE monitor_id=?1 AND at<?2 ORDER BY at")
            .unwrap()
            .query_map(params![m, Day(TODAY - 28).start()], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    // At 13:00 the checks after 13:00 30 days back are kept, and the one
    // of 00:05 that day, the last before day TODAY-29.
    assert_eq!(
        kept(NOW),
        [
            Day(TODAY - 30).start() + 5 * MIN,
            Day(TODAY - 29).start() + 5 * MIN
        ]
    );
    // A day later the check of 00:05 on day TODAY-29 takes its place.
    assert_eq!(kept(NOW + DAY_MS), [Day(TODAY - 29).start() + 5 * MIN]);
}

/// A monitor down for 35 days comes back. Its resolve marks every day of
/// the incident that has a row, the ones older than the checks kept too.
/// Before the next sweep drops those marks, the view shows their rows.
#[test]
fn a_mark_on_a_day_older_than_the_checks_kept_leaves_its_bar() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "down");
    component(&c, m, "API", Day(TODAY - 37).start(), false);
    checks(&c, m, Day(TODAY - 37).start(), NOW);
    c.execute(
        "UPDATE checks SET ok=0 WHERE at>=?1",
        [Day(TODAY - 35).start()],
    )
    .unwrap();
    incident(&c, m, Day(TODAY - 35).start(), None);
    let held = roll(&c, NOW - MIN, AMPLE).unwrap();
    retention::prune(&c, NOW - MIN, held, AMPLE).unwrap();
    let before = letters(&seen(&c, page, NOW - MIN).components[0], TODAY - 37);
    assert_eq!(&before[..8], "uuMMMMMM");
    // The check at NOW passes and resolves the incident.
    assert!(monitors::checked(&c, m, NOW, &up(), false).unwrap());
    let marks: i64 = c
        .query_row(
            "SELECT count(*) FROM status_reroll WHERE day<?1",
            [TODAY - 29],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marks, 6);
    let after = letters(&seen(&c, page, NOW).components[0], TODAY - 37);
    assert_eq!(&after[..8], "uuMMMMMM");
}

/// A removed component, a changed title and an expired incident each
/// leave `updated` where it was or move it on, never back.
#[test]
fn updated_never_goes_back() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "up");
    let n = monitor(&c, 1, "web", "up");
    component(&c, m, "API", NOW - 30 * DAY_MS, false);
    let web = component(&c, n, "Web", NOW - 2 * HOUR, false);
    assert_eq!(seen(&c, page, NOW).updated, NOW - 2 * HOUR);
    remove_component(&c, NOW - HOUR, web).unwrap().unwrap();
    assert_eq!(seen(&c, page, NOW).updated, NOW - HOUR);
    let title = PageEdit {
        title: Some(Text::parse("Acme Inc").unwrap()),
        host: None,
    };
    edit_page(&c, NOW - MIN, &Slug::parse("acme").unwrap(), &title)
        .unwrap()
        .unwrap();
    assert_eq!(seen(&c, page, NOW).updated, NOW - MIN);
}

/// An incident of a trusted monitor moves `updated`, which keeps its time
/// after the incident expires.
#[test]
fn an_expired_incident_leaves_updated_where_it_was() {
    let (c, page) = memory();
    let m = monitor(&c, 1, "api", "down");
    component(&c, m, "API", NOW - 35 * DAY_MS, false);
    checks(&c, m, Day(TODAY - 33).start(), NOW - 32 * DAY_MS);
    incident(&c, m, NOW - 32 * DAY_MS, None);
    assert!(monitors::checked(&c, m, NOW - 31 * DAY_MS, &up(), false).unwrap());
    assert_eq!(seen(&c, page, NOW).updated, NOW - 31 * DAY_MS);
    let held = roll(&c, NOW, AMPLE).unwrap();
    retention::prune(&c, NOW, held, AMPLE).unwrap();
    let incidents: i64 = c
        .query_row("SELECT count(*) FROM incidents", [], |r| r.get(0))
        .unwrap();
    assert_eq!(incidents, 0);
    assert_eq!(seen(&c, page, NOW).updated, NOW - 31 * DAY_MS);
}
