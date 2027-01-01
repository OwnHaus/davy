use super::*;
use crate::rules::{
    Params,
    fixture::{
        HOUR, MINUTE, events, frequency as params, issue, memory, number, on, plan, rule, spans,
    },
    frequency::{Frequency, read},
};

const NOW: i64 = HOUR + 40 * MINUTE;
const TEN: Frequency = Frequency {
    threshold: 3,
    window_ms: 10 * MINUTE,
    level: None,
};

/// A frequency rule of 3 events in 10 minutes telling channel 1, and
/// issue 1 with three events before `NOW`.
fn flooded(c: &Connection) -> i64 {
    let id = rule(c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    issue(c, 1, "error", NOW - MINUTE);
    events(c, 1, &[NOW - 3 * MINUTE, NOW - 2 * MINUTE, NOW - MINUTE]);
    id
}

/// A pass at `at`: rule `id` read as an evaluator reads it, then applied.
fn pass(c: &Connection, id: i64, at: i64) {
    let found = Found {
        at,
        rules: vec![(
            id,
            Reading::Frequency(read(c, (id, 1), TEN, at, false).unwrap()),
        )],
    };
    apply(c, &found, Some(&on())).unwrap();
}

/// A firing as (issue, opened, closed, under since, outcome).
type Row = (Option<i64>, i64, Option<i64>, Option<i64>, String);

/// Each firing of rule `id`.
fn firings(c: &Connection, id: i64) -> Vec<Row> {
    c.prepare(
        "SELECT issue_id, opened_at, closed_at, under_since, outcome FROM rule_firings
         WHERE rule_id=?1 ORDER BY id",
    )
    .unwrap()
    .query_map([id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// The type of each notification of channel 1, oldest first.
fn told(c: &Connection) -> Vec<String> {
    c.prepare("SELECT type FROM notifications WHERE channel_id=1 ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn payload(c: &Connection, n: i64) -> serde_json::Value {
    let text: String = c
        .query_row(
            "SELECT payload FROM notifications WHERE channel_id=1 ORDER BY id LIMIT 1 OFFSET ?1",
            [n],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn a_firing_opens_once_over_many_passes() {
    let c = memory();
    let id = flooded(&c);
    for m in 0..5 {
        pass(&c, id, NOW + m * 10_000);
    }
    let sent = (Some(1), NOW, None, None, "sent".to_owned());
    assert_eq!(firings(&c, id), [sent]);
    assert_eq!(told(&c), ["rule.fired"]);
    let fired = payload(&c, 0);
    assert_eq!(fired["firing"]["value"], 3);
    assert_eq!(fired["link"], "https://davy.example/ui/issues/1");
    assert_eq!(
        number(&c, &format!("SELECT evaluated_at FROM rules WHERE id={id}")),
        NOW + 40_000
    );
}

#[test]
fn a_job_applied_twice_opens_one_firing() {
    let c = memory();
    let id = flooded(&c);
    let found = Found {
        at: NOW,
        rules: vec![(
            id,
            Reading::Frequency(read(&c, (id, 1), TEN, NOW, false).unwrap()),
        )],
    };
    apply(&c, &found, Some(&on())).unwrap();
    apply(&c, &found, Some(&on())).unwrap();
    assert_eq!(firings(&c, id).len(), 1);
    assert_eq!(told(&c), ["rule.fired"]);
}

#[test]
fn a_firing_holds_a_window_through_a_restart_then_closes_and_says_so() {
    let c = memory();
    let id = flooded(&c);
    pass(&c, id, NOW);
    // Ten minutes on the three events left the window.
    let quiet = NOW + 10 * MINUTE;
    pass(&c, id, quiet);
    assert_eq!(firings(&c, id)[0].3, Some(quiet));
    // A restart forgets nothing: the hold is stored. Nine minutes under is
    // not yet the window.
    pass(&c, id, quiet + 9 * MINUTE);
    assert_eq!(firings(&c, id)[0].2, None);
    pass(&c, id, quiet + 10 * MINUTE);
    assert_eq!(firings(&c, id)[0].2, Some(quiet + 10 * MINUTE));
    assert_eq!(told(&c), ["rule.fired", "rule.resolved"]);
    let resolved = payload(&c, 1);
    assert_eq!(resolved["firing"]["closed_at"], "2026-11-25T11:00:00Z");
    // A flood again is a firing of its own.
    events(&c, 1, &[quiet + 11 * MINUTE; 3]);
    pass(&c, id, quiet + 12 * MINUTE);
    assert_eq!(firings(&c, id).len(), 2);
}

#[test]
fn a_count_over_the_threshold_again_starts_the_hold_over() {
    let c = memory();
    let id = flooded(&c);
    pass(&c, id, NOW);
    pass(&c, id, NOW + 10 * MINUTE);
    events(&c, 1, &[NOW + 11 * MINUTE; 3]);
    pass(&c, id, NOW + 12 * MINUTE);
    assert_eq!(firings(&c, id)[0].3, None);
    pass(&c, id, NOW + 22 * MINUTE);
    pass(&c, id, NOW + 31 * MINUTE);
    assert_eq!(firings(&c, id)[0].2, None, "under for 9 minutes only");
}

#[test]
fn a_rule_paused_between_the_read_and_the_job_opens_nothing() {
    let c = memory();
    let id = flooded(&c);
    let found = Found {
        at: NOW,
        rules: vec![(
            id,
            Reading::Frequency(read(&c, (id, 1), TEN, NOW, false).unwrap()),
        )],
    };
    c.execute("UPDATE rules SET state='paused' WHERE id=?1", [id])
        .unwrap();
    apply(&c, &found, Some(&on())).unwrap();
    assert_eq!(firings(&c, id).len(), 0);
    assert_eq!(told(&c).len(), 0);
    let evaluated = format!("SELECT count(*) FROM rules WHERE id={id} AND evaluated_at IS NULL");
    assert_eq!(number(&c, &evaluated), 1);
}

#[test]
fn a_resolved_issue_closes_its_firing_at_once() {
    let c = memory();
    let id = flooded(&c);
    pass(&c, id, NOW);
    c.execute("UPDATE issues SET status='resolved' WHERE id=1", [])
        .unwrap();
    pass(&c, id, NOW + MINUTE);
    assert_eq!(firings(&c, id)[0].2, Some(NOW + MINUTE));
    assert_eq!(told(&c), ["rule.fired", "rule.resolved"]);
}

#[test]
fn a_firing_whose_issue_is_gone_still_resolves_at_its_pagerduty_targets() {
    let c = memory();
    c.execute_batch(
        "INSERT INTO channels(id, project_id, kind, url, secret, created_at, confirmed_at) VALUES
           (4, 1, 'pagerduty', 'https://events.pagerduty.com/v2/enqueue', 'k', 1, 1)",
    )
    .unwrap();
    let id = rule(
        &c,
        "issue.frequency",
        params(3, "10m"),
        &[1, 4],
        State::Live,
    );
    issue(&c, 1, "error", NOW - MINUTE);
    events(&c, 1, &[NOW - 3 * MINUTE, NOW - 2 * MINUTE, NOW - MINUTE]);
    pass(&c, id, NOW);
    // Gone as no read of the issue finds it, whatever deleted it.
    c.execute_batch("PRAGMA foreign_keys=OFF; DELETE FROM issues WHERE id=1")
        .unwrap();
    pass(&c, id, NOW + MINUTE);
    assert_eq!(firings(&c, id)[0].2, Some(NOW + MINUTE));
    // The webhook has nothing to name, PagerDuty closes its incident.
    assert_eq!(told(&c), ["rule.fired"]);
    let resolves: Vec<(i64, String, String)> = c
        .prepare(
            "SELECT channel_id, type, payload FROM notifications WHERE channel_id=4 ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let fired = resolves.first().map(|(_, kind, _)| kind.as_str());
    assert_eq!(fired, Some("rule.fired"));
    assert_eq!(
        resolves.get(1),
        Some(&(
            4,
            "rule.resolved".to_owned(),
            r#"{"event_action":"resolve","dedup":"firing-1"}"#.to_owned()
        ))
    );
    assert_eq!(resolves.len(), 2);
}

#[test]
fn a_cut_read_changes_nothing_but_cut_at() {
    let c = memory();
    let id = flooded(&c);
    pass(&c, id, NOW);
    let before = firings(&c, id);
    let cut = Found {
        at: NOW + 20 * MINUTE,
        rules: vec![(id, Reading::Cut)],
    };
    apply(&c, &cut, Some(&on())).unwrap();
    assert_eq!(firings(&c, id), before);
    assert_eq!(told(&c), ["rule.fired"]);
    let row = format!("SELECT cut_at, evaluated_at FROM rules WHERE id={id}");
    let read: (i64, i64) = c
        .query_row(&row, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!(read, (NOW + 20 * MINUTE, NOW));
    // The next read that is not cut clears it.
    pass(&c, id, NOW + 21 * MINUTE);
    let cleared = format!("SELECT count(*) FROM rules WHERE id={id} AND cut_at IS NULL");
    assert_eq!(number(&c, &cleared), 1);
}

#[test]
fn a_capped_read_sets_capped_at_until_one_is_not() {
    let c = memory();
    let id = flooded(&c);
    let capped = |at, capped| Found {
        at,
        rules: vec![(
            id,
            Reading::Frequency(frequency::Read {
                capped,
                ..frequency::Read::default()
            }),
        )],
    };
    apply(&c, &capped(NOW, true), Some(&on())).unwrap();
    let at = format!("SELECT coalesce(capped_at, 0) FROM rules WHERE id={id}");
    assert_eq!(number(&c, &at), NOW);
    apply(&c, &capped(NOW + MINUTE, false), Some(&on())).unwrap();
    assert_eq!(number(&c, &at), 0);
}

#[test]
fn a_draft_records_its_firing_and_a_server_without_the_flag_applies_nothing() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Draft);
    issue(&c, 1, "error", NOW);
    events(&c, 1, &[NOW; 3]);
    let found = Found {
        at: NOW,
        rules: vec![(
            id,
            Reading::Frequency(read(&c, (id, 1), TEN, NOW, false).unwrap()),
        )],
    };
    apply(&c, &found, None).unwrap();
    assert_eq!(firings(&c, id).len(), 0);
    apply(&c, &found, Some(&on())).unwrap();
    assert_eq!(firings(&c, id)[0].4, "draft");
    assert_eq!(told(&c).len(), 0);
}

#[test]
fn a_log_count_fires_with_a_link_to_its_search_and_closes_after_the_hold() {
    let c = memory();
    let logs = Params {
        threshold: Some(100),
        window: Some("5m".into()),
        query: Some("payment failed".into()),
        level: Some("error".into()),
        ..Params::default()
    };
    let id = rule(&c, "log.count", logs, &[1], State::Live);
    let count = |at, n| Found {
        at,
        rules: vec![(id, Reading::Rule(n))],
    };
    apply(&c, &count(NOW, 99), Some(&on())).unwrap();
    assert_eq!(firings(&c, id).len(), 0);
    apply(&c, &count(NOW + MINUTE, 100), Some(&on())).unwrap();
    apply(&c, &count(NOW + 2 * MINUTE, 400), Some(&on())).unwrap();
    assert_eq!(
        firings(&c, id),
        [(None, NOW + MINUTE, None, None, "sent".into())]
    );
    let fired = payload(&c, 0);
    assert_eq!(fired["rule"]["query"], "payment failed");
    assert_eq!(fired["firing"]["value"], 100);
    let from = (NOW - 4 * MINUTE) * 1_000_000;
    let to = (NOW + MINUTE) * 1_000_000;
    assert_eq!(
        fired["link"],
        format!(
            "https://davy.example/ui/logs?project=shop&q=payment+failed&level=error&from={from}&to={to}"
        )
    );
    apply(&c, &count(NOW + 3 * MINUTE, 0), Some(&on())).unwrap();
    apply(&c, &count(NOW + 7 * MINUTE, 0), Some(&on())).unwrap();
    assert_eq!(firings(&c, id)[0].2, None, "the hold is 5 minutes");
    apply(&c, &count(NOW + 8 * MINUTE, 0), Some(&on())).unwrap();
    assert_eq!(firings(&c, id)[0].2, Some(NOW + 8 * MINUTE));
    assert_eq!(told(&c), ["rule.fired", "rule.resolved"]);
}

#[test]
fn a_span_rule_fires_in_its_unit_with_a_link_to_the_rule() {
    let c = memory();
    let mut params = spans(500, 20);
    params.query = Some("segment:true".into());
    let id = rule(&c, "span.latency", params, &[1], State::Live);
    let read = |at, n| Found {
        at,
        rules: vec![(id, Reading::Rule(n))],
    };
    apply(&c, &read(NOW, 499), Some(&on())).unwrap();
    assert_eq!(firings(&c, id).len(), 0);
    apply(&c, &read(NOW + MINUTE, 812), Some(&on())).unwrap();
    assert_eq!(
        firings(&c, id),
        [(None, NOW + MINUTE, None, None, "sent".into())]
    );
    let fired = payload(&c, 0);
    assert_eq!(fired["rule"]["kind"], "span.latency");
    assert_eq!(fired["rule"]["query"], "segment:true");
    assert_eq!(fired["firing"]["value"], 812);
    assert_eq!(fired["firing"]["threshold"], 500);
    assert_eq!(
        fired["link"],
        format!("https://davy.example/ui/rules/{id}").as_str()
    );
    for at in [2, 12] {
        apply(&c, &read(NOW + at * MINUTE, 0), Some(&on())).unwrap();
    }
    assert_eq!(told(&c), ["rule.fired", "rule.resolved"]);
}

#[test]
fn the_open_firings_of_a_rule_are_read_through_their_index() {
    let c = memory();
    let plan = plan(&c, OPEN);
    assert!(
        plan.iter().any(|l| l.contains("rule_firings_open")),
        "{plan:?}"
    );
}

/// Issues `ids`, each with three events a minute before `at`.
fn burst(c: &Connection, ids: std::ops::RangeInclusive<i64>, at: i64) {
    for n in ids {
        issue(c, n, "error", at - MINUTE);
        events(c, n, &[at - MINUTE; 3]);
    }
}

#[test]
fn a_draft_made_live_closes_its_draft_firing_and_the_next_pass_sends() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Draft);
    burst(&c, 1..=1, NOW);
    pass(&c, id, NOW);
    assert_eq!(firings(&c, id)[0].4, "draft");
    store::make_live(&c, id, None, NOW + 10_000)
        .unwrap()
        .unwrap();
    pass(&c, id, NOW + MINUTE);
    assert_eq!(
        firings(&c, id),
        [
            (Some(1), NOW, Some(NOW + 10_000), None, "draft".into()),
            (Some(1), NOW + MINUTE, None, None, "sent".into()),
        ]
    );
    // The draft's firing closed without a word.
    assert_eq!(told(&c), ["rule.fired"]);
}

#[test]
fn a_flood_sends_up_to_the_cap_and_a_suppressed_firing_is_sent_once_the_cap_frees() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    c.execute("UPDATE rules SET max_per_hour=2 WHERE id=?1", [id])
        .unwrap();
    burst(&c, 1..=5, NOW);
    pass(&c, id, NOW);
    let outcomes: Vec<String> = firings(&c, id).into_iter().map(|f| f.4).collect();
    assert_eq!(
        outcomes,
        ["sent", "sent", "suppressed", "suppressed", "suppressed"]
    );
    assert_eq!(told(&c), ["rule.fired", "rule.fired"]);
    // An hour on, issue 3 floods still: its suppressed firing closes and
    // one that is sent opens, as the cap has room again.
    let later = NOW + 61 * MINUTE;
    events(&c, 3, &[later - MINUTE; 3]);
    pass(&c, id, later);
    let three: Vec<Row> = firings(&c, id)
        .into_iter()
        .filter(|f| f.0 == Some(3))
        .collect();
    assert_eq!(
        three,
        [
            (Some(3), NOW, Some(later), None, "suppressed".into()),
            (Some(3), later, None, None, "sent".into()),
        ]
    );
    assert_eq!(told(&c), ["rule.fired", "rule.fired", "rule.fired"]);
}

#[test]
fn a_suppressed_firing_stays_while_the_cap_is_full() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    c.execute("UPDATE rules SET max_per_hour=1 WHERE id=?1", [id])
        .unwrap();
    burst(&c, 1..=2, NOW);
    pass(&c, id, NOW);
    pass(&c, id, NOW + MINUTE);
    let outcomes: Vec<(Option<i64>, String)> =
        firings(&c, id).into_iter().map(|f| (f.2, f.4)).collect();
    assert_eq!(
        outcomes,
        [(None, "sent".into()), (None, "suppressed".into())]
    );
    assert_eq!(told(&c), ["rule.fired"]);
}

#[test]
fn a_rule_whose_row_cannot_be_read_is_skipped_and_the_job_goes_on() {
    let c = memory();
    let broken = flooded(&c);
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    c.execute("UPDATE rules SET condition='{' WHERE id=?1", [broken])
        .unwrap();
    let reading = Reading::Frequency(read(&c, (id, 1), TEN, NOW, false).unwrap());
    let found = Found {
        at: NOW,
        rules: vec![(broken, reading.clone()), (id, reading)],
    };
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::unlimited(64);
    let installed = crate::self_report::install(&sink);
    apply(&c, &found, Some(&on())).unwrap();
    drop(installed);
    assert_eq!(firings(&c, broken).len(), 0);
    assert_eq!(firings(&c, id).len(), 1);
    let warned = lines
        .try_iter()
        .filter(|l| {
            l.message
                .starts_with(&format!("rule {broken} is not evaluated"))
        })
        .count();
    assert_eq!(warned, 1);
}
