//! Publishing a maintenance: who may publish a window in the past, when
//! it ends, and the days its moves mark to roll again.

use super::draft_tests::{HOUR, ana, bot, maintenance, published, says, update};
use super::tests::{NOW, count, memory, page_with};
use super::*;
use crate::{
    ledger::Who,
    status::{Change, DAY_MS, Effect, NoticeState},
};

const PAST: &str =
    "a maintenance window that starts before its publish needs a person to publish it";

/// Drafts update `u` by `who` and publishes it by `who` at `at`.
fn says_alone(c: &Connection, who: &Who, u: &NewUpdate, at: i64) -> Refused<Preview> {
    let d = draft_update(c, who, at, u).unwrap().unwrap();
    publish(c, who, at, d.draft, &d.digest, false).unwrap()
}

#[test]
fn a_maintenance_window_in_the_past_needs_a_person_and_marks_its_days() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let today = Day::of(NOW).0;
    c.execute_batch(&format!(
        "INSERT INTO status_daily VALUES(1,{},0,0),(1,{},0,0),(1,{},0,0);",
        today - 3,
        today - 2,
        today - 1
    ))
    .unwrap();
    let window = (NOW - 2 * DAY_MS, NOW - 2 * DAY_MS + HOUR);
    let p = draft_notice(&c, &bot(), NOW, &maintenance(ids[0], window))
        .unwrap()
        .unwrap();
    assert_eq!(
        publish(&c, &bot(), NOW, p.draft, &p.digest, false).unwrap(),
        Err(
            "a maintenance window that starts before its publish needs a person to publish it"
                .to_owned()
        )
    );
    assert_eq!(count(&c, "SELECT count(*) FROM status_reroll"), 0);
    publish(&c, &ana(), NOW, p.draft, &p.digest, false)
        .unwrap()
        .unwrap();
    let marked: Vec<i64> = c
        .prepare("SELECT day FROM status_reroll ORDER BY day")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(marked, [today - 2]);
}

#[test]
fn a_moved_window_marks_the_days_of_the_old_and_the_new_window() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API", "Web"]);
    let today = Day::of(NOW).0;
    let rows: Vec<String> = (1..=6)
        .flat_map(|back| [1, 2].map(|m| format!("({m},{},0,0)", today - back)))
        .collect();
    c.execute_batch(&format!(
        "INSERT INTO status_daily VALUES{};",
        rows.join(",")
    ))
    .unwrap();
    let planned = (NOW + DAY_MS, NOW + DAY_MS + HOUR);
    let p = published(&c, &bot(), &maintenance(ids[0], planned), NOW);
    assert_eq!(count(&c, "SELECT count(*) FROM status_reroll"), 0);
    // A text alone moves nothing.
    says(
        &c,
        &bot(),
        &update(p.notice, NoticeState::Scheduled, "Still on."),
        NOW,
    );
    assert_eq!(count(&c, "SELECT count(*) FROM status_reroll"), 0);
    let moved = NewUpdate {
        change: Change {
            window: Some((NOW - 5 * DAY_MS, NOW - 4 * DAY_MS)),
            components: Some(vec![(ids[1], Effect::UnderMaintenance)]),
            impact: None,
        },
        ..update(p.notice, NoticeState::Completed, "It ran earlier.")
    };
    let d = draft_update(&c, &bot(), NOW, &moved).unwrap().unwrap();
    assert_eq!(
        publish(&c, &bot(), NOW, d.draft, &d.digest, false).unwrap(),
        Err(PAST.to_owned())
    );
    publish(&c, &ana(), NOW, d.draft, &d.digest, false)
        .unwrap()
        .unwrap();
    let marked: Vec<(i64, i64)> = c
        .prepare("SELECT monitor_id, day FROM status_reroll ORDER BY day, monitor_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    // The new window's two days for both monitors; the old one, tomorrow,
    // has no row yet.
    assert_eq!(
        marked,
        [
            (1, today - 5),
            (2, today - 5),
            (1, today - 4),
            (2, today - 4)
        ]
    );
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!(
        (n.starts_at, n.ends_at),
        (NOW - 5 * DAY_MS, Some(NOW - 4 * DAY_MS))
    );
    assert_eq!(n.components, [(ids[1], Effect::UnderMaintenance)]);
}

#[test]
fn completed_ends_a_maintenance_at_its_publish_inside_the_window() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let planned = (NOW + HOUR, NOW + 3 * HOUR);
    let p = published(&c, &Who::Cli, &maintenance(ids[0], planned), NOW);
    says(
        &c,
        &ana(),
        &update(p.notice, NoticeState::Completed, "Done early."),
        NOW + 2 * HOUR,
    );
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!((n.starts_at, n.ends_at), (NOW + HOUR, Some(NOW + 2 * HOUR)));
    let q = published(&c, &Who::Cli, &maintenance(ids[0], planned), NOW);
    says(
        &c,
        &ana(),
        &update(q.notice, NoticeState::Completed, "Called off."),
        NOW,
    );
    let n = notice(&c, q.notice).unwrap().unwrap();
    assert_eq!((n.starts_at, n.ends_at), (NOW + HOUR, Some(NOW + HOUR)));
}

#[test]
fn a_token_cannot_widen_an_ended_window_or_add_a_component_to_it() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API", "Web"]);
    let yesterday = Day::of(NOW).0 - 1;
    c.execute_batch(&format!(
        "INSERT INTO status_daily VALUES(1,{yesterday},0,0),(2,{yesterday},0,0);"
    ))
    .unwrap();
    // Planned two days ago for yesterday 10:00-11:00, a window a token
    // may publish while it lies ahead.
    let ten = Day(yesterday).start() + 10 * HOUR;
    let planned_at = Day(yesterday - 1).start() + 12 * HOUR;
    let p = draft_notice(
        &c,
        &bot(),
        planned_at,
        &maintenance(ids[0], (ten, ten + HOUR)),
    )
    .unwrap()
    .unwrap();
    let p = publish(&c, &bot(), planned_at, p.draft, &p.digest, false)
        .unwrap()
        .unwrap();
    let widened = NewUpdate {
        change: Change {
            window: Some((ten, ten + 3 * HOUR)),
            ..Change::default()
        },
        ..update(p.notice, NoticeState::Completed, "It ran until 13:00.")
    };
    assert_eq!(says_alone(&c, &bot(), &widened, NOW), Err(PAST.to_owned()));
    let wider = NewUpdate {
        change: Change {
            components: Some(vec![
                (ids[0], Effect::UnderMaintenance),
                (ids[1], Effect::UnderMaintenance),
            ]),
            ..Change::default()
        },
        ..update(p.notice, NoticeState::Completed, "The web went down too.")
    };
    assert_eq!(says_alone(&c, &bot(), &wider, NOW), Err(PAST.to_owned()));
    assert_eq!(count(&c, "SELECT count(*) FROM status_reroll"), 0);
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!((n.starts_at, n.ends_at), (ten, Some(ten + HOUR)));
    // A person may, 29 days back at most.
    says_alone(&c, &ana(), &widened, NOW).unwrap();
    says_alone(&c, &ana(), &wider, NOW).unwrap();
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!((n.starts_at, n.ends_at), (ten, Some(ten + 3 * HOUR)));
    assert_eq!(
        n.components,
        [
            (ids[0], Effect::UnderMaintenance),
            (ids[1], Effect::UnderMaintenance)
        ]
    );
    let marked: Vec<(i64, i64)> = c
        .prepare("SELECT monitor_id, day FROM status_reroll ORDER BY monitor_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(marked, [(1, yesterday), (2, yesterday)]);
}

#[test]
fn a_token_may_say_more_and_complete_a_window_that_began() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = draft_notice(
        &c,
        &bot(),
        NOW,
        &maintenance(ids[0], (NOW + HOUR, NOW + 3 * HOUR)),
    )
    .unwrap()
    .unwrap();
    let p = publish(&c, &bot(), NOW, p.draft, &p.digest, false)
        .unwrap()
        .unwrap();
    let running = NOW + 2 * HOUR;
    says_alone(
        &c,
        &bot(),
        &update(p.notice, NoticeState::InProgress, "Halfway."),
        running,
    )
    .unwrap();
    says_alone(
        &c,
        &bot(),
        &update(p.notice, NoticeState::Completed, "Done early."),
        running,
    )
    .unwrap();
    // Published in the same millisecond, the second update takes the one
    // after the first.
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!((n.starts_at, n.ends_at), (NOW + HOUR, Some(running + 1)));
}
