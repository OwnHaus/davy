//! Metric drop rules: stored beside the log rules, put in force by the
//! same reload, judged only by the metric judge, and their counts kept in
//! `drop_daily` while the rule is.

use super::super::{By, Judge, Key, Seen, Spec, add, counts, load, reload, remove, set_live};
use super::*;
use crate::{
    logs::{LogLevel, LogRecord, LogSource},
    store,
    usage::Count,
};
use jiff::civil::date;
use rusqlite::Connection;
use std::collections::HashMap;

/// 2026-11-25T10:00:00Z in milliseconds.
const NOON_MS: i64 = 1_795_600_800_000;

fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "shop").unwrap();
    c
}

/// Adds `spec` to project 1 as a person's rule, shadow or `live`.
fn added(c: &Connection, spec: &Spec, live: bool) -> i64 {
    add(c, 1, spec, live, By::Person, NOON_MS)
        .unwrap()
        .unwrap()
        .id
}

fn metric(name: &str) -> Spec {
    Spec::metric(name, None, None).unwrap()
}

fn line(message: &str) -> LogRecord {
    LogRecord {
        project_id: 1,
        timestamp: NOON_MS * 1_000_000,
        observed_at: NOON_MS * 1_000_000,
        source: LogSource::Otlp,
        level: LogLevel::Info,
        level_unknown: false,
        message: message.into(),
        service: None,
        trace_id: None,
        span_id: None,
        attributes: serde_json::Map::new(),
    }
}

/// The live rule that drops a point of `name`, and the shadow rules that
/// would, as the metric judge sees project 1.
fn judged(j: &MetricJudge, name: &str, service: Option<&str>) -> (Option<i64>, Vec<i64>) {
    let Some(rules) = j.rules(1) else {
        return (None, Vec::new());
    };
    let mut shadow = Vec::new();
    let live = rules.judge(name, service, |id| shadow.push(id));
    (live, shadow)
}

#[test]
fn a_metric_rule_refuses_keep() {
    let refused = Spec::metric("jobs", None, Some("10")).unwrap_err();
    assert_eq!(
        refused,
        "keep is for log lines: a metric rule drops every point it names, which a kept share would make a wrong sum"
    );
    assert!(Spec::metric("jo*bs", None, None).is_err());
    assert!(Spec::metric("jobs**", None, None).is_err());
    for name in [" * ", "**", " *** "] {
        assert_eq!(
            Spec::metric(name, None, None).unwrap_err(),
            "metric is only *, which names every metric: name one, or what the names begin with before the *",
            "{name:?}"
        );
    }
}

/// One reload puts a rule made live in force for the log writer and the
/// HTTP layer alike: a log rule and a metric rule flipped together drop
/// from the next line and the next point.
#[test]
fn a_rule_made_live_reaches_the_log_and_the_metric_judge_in_one_reload() {
    let c = memory();
    let log = added(
        &c,
        &Spec::new(None, None, Some("boom"), None, None).unwrap(),
        false,
    );
    let jobs = added(&c, &metric("jobs"), false);
    let live = Live::default();
    reload(&c, &live).unwrap();
    let mut logs = Judge::new(live.clone());
    let points = MetricJudge::new(live.clone());
    logs.refresh();
    assert!(logs.keep(&line("boom"), &mut Seen::default()));
    assert_eq!(judged(&points, "jobs", None), (None, vec![jobs]));

    assert!(set_live(&c, log, true, NOON_MS).unwrap());
    assert!(set_live(&c, jobs, true, NOON_MS).unwrap());
    reload(&c, &live).unwrap();
    logs.refresh();
    assert!(!logs.keep(&line("boom"), &mut Seen::default()));
    assert_eq!(judged(&points, "jobs", None), (Some(jobs), vec![]));
}

/// A metric rule is compiled apart from the log rules: a line whose
/// message is the metric's name is kept and counted by no rule.
#[test]
fn the_log_judge_never_matches_a_metric_rule() {
    let c = memory();
    added(&c, &metric("boom"), true);
    added(&c, &metric("b*"), false);
    let live = Live::default();
    reload(&c, &live).unwrap();
    let mut logs = Judge::new(live);
    logs.refresh();
    assert!(logs.keep(&line("boom"), &mut Seen::default()));
    assert_eq!(logs.take(), HashMap::new());
}

/// The first live rule drops; with none, each shadow rule counts. A rule
/// with a service names only that service's points, one ending in `*` the
/// names it begins.
#[test]
fn the_first_live_rule_drops_and_each_shadow_rule_counts() {
    let c = memory();
    let queue = added(&c, &metric("queue.*"), false);
    let depth = added(&c, &metric("queue.depth"), false);
    let api = added(
        &c,
        &Spec::metric("queue.depth", Some("api"), None).unwrap(),
        true,
    );
    let live = Live::default();
    reload(&c, &live).unwrap();
    let j = MetricJudge::new(live);
    assert_eq!(judged(&j, "queue.depth", Some("api")), (Some(api), vec![]));
    assert_eq!(
        judged(&j, "queue.depth", Some("worker")),
        (None, vec![queue, depth])
    );
    assert_eq!(judged(&j, "queue.age", None), (None, vec![queue]));
    assert_eq!(judged(&j, "jobs", None), (None, vec![]));
    assert!(j.rules(2).is_none(), "a project without rules");
}

fn stored(c: &Connection) -> Vec<(i64, bool, i64, i64)> {
    let mut q = c
        .prepare("SELECT rule_id, live, records, bytes FROM drop_daily ORDER BY rule_id, live")
        .unwrap();
    q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Metric counts land in `drop_daily` while their rule is a metric rule,
/// stay out of the log lines' filtered count, and go with their rule.
#[test]
fn metric_drop_counts_live_as_long_as_their_rule() {
    let c = memory();
    let jobs = added(&c, &metric("jobs"), true);
    let log = added(
        &c,
        &Spec::new(None, None, Some("boom"), None, None).unwrap(),
        true,
    );
    let day = date(2026, 11, 25);
    let key = |rule, live| Key {
        day,
        rule,
        live,
        project: 1,
    };
    let rows = [
        (key(jobs, true), Count::new(3, 90)),
        (key(jobs, false), Count::new(1, 30)),
        (key(log, true), Count::new(5, 500)),
        (key(99, true), Count::new(7, 700)),
    ];
    counts::write_metric(&c, &rows).unwrap();
    counts::write_metric(&c, &rows[..1]).unwrap();
    assert_eq!(stored(&c), [(jobs, false, 1, 30), (jobs, true, 6, 180)]);
    counts::write(&c, &rows[2..3]).unwrap();
    let filtered = counts::filtered_between(&c, day, day, Some(1)).unwrap();
    assert_eq!(filtered[&1], Count::new(5, 500), "the log rule's alone");

    assert!(remove(&c, jobs).unwrap());
    assert_eq!(stored(&c), [(log, true, 5, 500)]);
    counts::write_metric(&c, &rows[..1]).unwrap();
    assert_eq!(stored(&c), [(log, true, 5, 500)], "its rule is gone");
    assert_eq!(load(&c, Some(1), NOON_MS).unwrap().len(), 1);
}

/// A remove that fails halfway leaves the rule and its counts, and one
/// inside a caller's transaction goes with that transaction.
#[test]
fn a_remove_is_whole_or_nothing() {
    let c = memory();
    let jobs = added(&c, &metric("jobs"), true);
    let day = date(2026, 11, 25);
    let row = Key {
        day,
        rule: jobs,
        live: true,
        project: 1,
    };
    counts::write_metric(&c, &[(row, Count::new(3, 90))]).unwrap();
    c.execute_batch(
        "CREATE TEMP TRIGGER keep BEFORE DELETE ON drop_rules BEGIN SELECT RAISE(ABORT, 'kept'); END",
    )
    .unwrap();
    assert!(remove(&c, jobs).is_err());
    assert_eq!(stored(&c), [(jobs, true, 3, 90)], "the counts stay");
    c.execute_batch("DROP TRIGGER keep").unwrap();

    c.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(remove(&c, jobs).unwrap());
    assert_eq!(stored(&c), []);
    c.execute_batch("ROLLBACK").unwrap();
    assert_eq!(stored(&c), [(jobs, true, 3, 90)], "the caller undid it");
    assert_eq!(load(&c, Some(1), NOON_MS).unwrap().len(), 1);
}
