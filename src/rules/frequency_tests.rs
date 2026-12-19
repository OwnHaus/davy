use super::*;
use crate::rules::{
    State,
    fixture::{HOUR, MINUTE, events, frequency as params, issue, memory, number, plan, rule},
};

/// Ten minutes from 10:30 to 10:40, and a threshold of three.
const NOW: i64 = HOUR + 40 * MINUTE;
const TEN: Frequency = Frequency {
    threshold: 3,
    window_ms: 10 * MINUTE,
    level: None,
};

#[test]
fn a_count_at_the_threshold_fires_and_one_under_it_does_not() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    issue(&c, 1, "error", NOW - MINUTE);
    events(&c, 1, &[NOW - 9 * MINUTE, NOW - 5 * MINUTE, NOW - MINUTE]);
    // Three events, one of them before the window: two count.
    issue(&c, 2, "error", NOW - MINUTE);
    events(&c, 2, &[NOW - 11 * MINUTE, NOW - 5 * MINUTE, NOW - MINUTE]);
    // Five events: the count stops at the threshold.
    issue(&c, 3, "error", NOW);
    events(&c, 3, &[NOW - 4, NOW - 3, NOW - 2, NOW - 1, NOW]);
    let read = read(&c, (id, 1), TEN, NOW, false).unwrap();
    assert_eq!(read.over, [(3, 3), (1, 3)]);
    assert_eq!(read.under, [(2, 2)]);
    assert!(!read.capped);
}

#[test]
fn the_hourly_sum_spares_the_exact_count_under_the_threshold() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    issue(&c, 1, "error", NOW - MINUTE);
    // Four events the hourly counts do not show, as if they were behind:
    // a sum under the threshold never reads the events.
    c.execute_batch(&format!(
        "INSERT INTO events(project_id,issue_id,event_id,timestamp,received_at,level) VALUES
           (1,1,'a',{t},{t},'error'),(1,1,'b',{t},{t},'error'),
           (1,1,'c',{t},{t},'error'),(1,1,'d',{t},{t},'error');
         INSERT INTO issue_hourly(issue_id,hour,count) VALUES (1,{HOUR},1);",
        t = NOW - MINUTE
    ))
    .unwrap();
    let spared = read(&c, (id, 1), TEN, NOW, false).unwrap();
    assert_eq!((spared.over, spared.under), (vec![], vec![(1, 1)]));
    // `davy rule test` counts them all the same.
    let exact = read(&c, (id, 1), TEN, NOW, true).unwrap();
    assert_eq!((exact.over, exact.under), (vec![(1, 3)], vec![]));
}

#[test]
fn a_level_leaves_out_lower_issues_and_an_open_firing_is_read_after_it_went_quiet() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    issue(&c, 1, "warning", NOW);
    events(&c, 1, &[NOW, NOW, NOW]);
    issue(&c, 2, "fatal", NOW);
    events(&c, 2, &[NOW, NOW, NOW]);
    // Last seen an hour ago, with a firing still open.
    issue(&c, 3, "error", NOW - 60 * MINUTE);
    c.execute(
        "INSERT INTO rule_firings(rule_id,issue_id,opened_at,value,outcome) VALUES (?1,3,1,3,'sent')",
        [id],
    )
    .unwrap();
    let error = Frequency {
        level: Some(Level::Error),
        ..TEN
    };
    let read = read(&c, (id, 1), error, NOW, false).unwrap();
    assert_eq!((read.over, read.under), (vec![(2, 3)], vec![(3, 0)]));
}

#[test]
fn more_than_200_issues_read_the_newest_200_and_say_so() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    for n in 1..=201 {
        issue(&c, n, "error", NOW - 201 + n);
    }
    let read = read(&c, (id, 1), TEN, NOW, false).unwrap();
    assert!(read.capped);
    assert_eq!(read.under.len(), MAX_CANDIDATES);
    assert_eq!(read.under.first(), Some(&(201, 0)));
    assert!(!read.under.iter().any(|(id, _)| *id == 1));
    // 200 are not capped.
    c.execute("DELETE FROM issues WHERE id=1", []).unwrap();
    assert!(!read_capped(&c, id));
    assert_eq!(number(&c, "SELECT count(*) FROM issues"), 200);
}

#[test]
fn issues_seen_far_ahead_take_no_candidate_place() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    // 201 issues a client stamped a year ahead, and one with a burst now.
    for n in 1..=201 {
        issue(&c, n, "error", NOW + 365 * 24 * 60 * MINUTE);
    }
    issue(&c, 202, "error", NOW);
    events(&c, 202, &[NOW - MINUTE; 3]);
    // And one seen a day ahead, as far as a candidate may be.
    issue(&c, 203, "error", NOW + AHEAD_MS);
    events(&c, 203, &[NOW - MINUTE; 3]);
    let read = read(&c, (id, 1), TEN, NOW, false).unwrap();
    assert_eq!(read.over, [(203, 3), (202, 3)]);
    assert_eq!(read.under, []);
    assert!(!read.capped);
}

#[test]
fn an_event_at_the_start_of_the_window_counts() {
    let c = memory();
    let id = rule(&c, "issue.frequency", params(3, "10m"), &[1], State::Live);
    issue(&c, 1, "error", NOW);
    events(&c, 1, &[NOW - 10 * MINUTE, NOW - MINUTE, NOW]);
    issue(&c, 2, "error", NOW);
    events(&c, 2, &[NOW - 10 * MINUTE - 1, NOW - MINUTE, NOW]);
    let read = read(&c, (id, 1), TEN, NOW, true).unwrap();
    assert_eq!((read.over, read.under), (vec![(1, 3)], vec![(2, 2)]));
}

fn read_capped(c: &Connection, id: i64) -> bool {
    read(c, (id, 1), TEN, NOW, false).unwrap().capped
}

#[test]
fn every_read_of_a_frequency_rule_goes_through_an_index() {
    let c = memory();
    for (sql, index) in [
        (CANDIDATES, "issues_project_sorts"),
        (OPEN_ISSUES, "rule_firings_open"),
        (HOURLY, "sqlite_autoindex_issue_hourly_1"),
        (EXACT, "events_issue_timestamp"),
    ] {
        let plan = plan(&c, sql);
        assert!(plan.iter().any(|l| l.contains(index)), "{sql}: {plan:?}");
        if sql == CANDIDATES {
            // Both ends of the range bound the index walk.
            assert!(
                plan.iter()
                    .any(|l| l.contains("last_seen>? AND last_seen<?")),
                "{plan:?}"
            );
        }
        assert!(
            !plan
                .iter()
                .any(|l| (l.starts_with("SCAN") && !l.contains("subquery"))
                    || l.contains("TEMP B-TREE")),
            "{sql}: {plan:?}"
        );
    }
}
