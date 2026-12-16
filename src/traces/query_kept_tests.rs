//! Each query answers only what retention keeps: no span of a project
//! past its days, none of a removed project, hot or cold.

use super::{
    super::{Retention, State, cold::turn::tests::ten_days_back, tests::span},
    By, Kept, Order, Sort, SpanQuery, StatsQuery, TraceQuery, search_for, stats_for, trace_for,
};
use crate::{
    logs::store::aggregate::Key,
    time::{DAY_NS, midnight},
};
use jiff::civil::Date;
use std::{collections::HashMap, path::Path, time::Duration};

/// An hour, so a loaded machine cuts no read short.
const HOUR: Duration = Duration::from_secs(3_600);

/// The projects of the spans each query answers under `kept`: a search,
/// span stats by project and the lookup of the trace of `i % 3 == 0`.
fn answered(root: &Path, kept: &Kept) -> (Vec<i64>, Vec<String>, Vec<i64>) {
    let q = SpanQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: Vec::new(),
        order: Order::Newest,
        limit: 100,
        kept: kept.clone(),
    };
    let mut found: Vec<i64> = search_for(root, &q, HOUR)
        .unwrap()
        .spans
        .iter()
        .map(|s| s.project_id)
        .collect();
    found.sort_unstable();
    found.dedup();
    let q = StatsQuery {
        project: None,
        since: 0,
        until: i64::MAX,
        text: Vec::new(),
        by: By::Project,
        sort: Sort::Count,
        top: 10,
        values: Vec::new(),
        kept: kept.clone(),
    };
    let groups = stats_for(root, &q, HOUR).unwrap().groups;
    let groups = groups
        .iter()
        .map(|g| match &g.key {
            Key::Num(n) => format!("{n}:{}", g.count),
            Key::Text(t) => format!("{t}:{}", g.count),
        })
        .collect();
    let mut trace = span(1, 0).trace_id;
    trace[15] = 0;
    let q = TraceQuery {
        trace,
        project: None,
        at: None,
        kept: kept.clone(),
    };
    let mut in_trace: Vec<i64> = trace_for(root, &q, HOUR, HOUR)
        .unwrap()
        .spans
        .iter()
        .map(|s| s.project_id)
        .collect();
    in_trace.sort_unstable();
    in_trace.dedup();
    (found, groups, in_trace)
}

/// What each rule leaves of the test day, from a clock set by the day so
/// that no answer depends on when the test runs.
fn each_rule(root: &Path, day: Date) {
    let all = (vec![1, 2], vec!["1:15".into(), "2:15".into()], vec![1, 2]);
    assert_eq!(answered(root, &Kept::default()), all);
    // Six days on, project 1 keeps 5 days and the day is past them.
    let later = midnight(day) + 6 * DAY_NS;
    let past = Kept::new(30, HashMap::from([(1, 5)]), later);
    let two = (vec![2], vec!["2:15".to_owned()], vec![2]);
    assert_eq!(answered(root, &past), two);
    assert_eq!(answered(root, &Kept::new(30, HashMap::new(), later)), all);
    // Every project is past a default of 5 days but project 2, kept 7.
    let own = Kept::new(5, HashMap::from([(2, 7)]), later);
    assert_eq!(answered(root, &own), two);
    // Project 2 removed the same day: its spans of today go too.
    let noon = midnight(day) + DAY_NS / 2;
    let removed = Kept::new(30, HashMap::from([(2, 0)]), noon);
    let one = (vec![1], vec!["1:15".to_owned()], vec![1]);
    assert_eq!(answered(root, &removed), one);
}

fn cold(root: &Path, state: &mut State, r: &mut Retention, day: Date) {
    state.turn_cold(day, r).unwrap();
    assert!(!root.join(day.to_string()).exists(), "the day is cold");
}

#[test]
fn queries_answer_only_what_retention_keeps_hot_and_cold() {
    let (root, mut state, mut r, day) = ten_days_back("span-query-kept");
    each_rule(&root, day);
    cold(&root, &mut state, &mut r, day);
    each_rule(&root, day);
}

#[test]
fn since_is_the_first_day_a_project_keeps() {
    let day = Date::constant(2026, 12, 1);
    let now = midnight(day) + DAY_NS / 2;
    let kept = Kept::new(30, HashMap::from([(1, 5), (2, 40), (3, 0)]), now);
    let at = |d| midnight(Date::constant(2026, 11, d));
    assert_eq!(kept.since(Some(1)), at(26));
    assert_eq!(kept.since(Some(4)), midnight(Date::constant(2026, 11, 1)));
    // Without a project, the longest any keeps: 40 days.
    assert_eq!(kept.since(None), midnight(Date::constant(2026, 10, 22)));
    assert_eq!(kept.since(Some(3)), midnight(day));
    assert_eq!(Kept::default().since(Some(1)), i64::MIN);
}
