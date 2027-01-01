//! Literal rows the tests of the evaluator share: two projects, three
//! channels, issues with their events and hourly counts, and rules.

use super::{Condition, Name, Params, Rule, Severity, State, Targets, writer::OnEvents};
use crate::{
    store,
    traces::{Span, SpanKind, SpanSource, SpanStatus},
};
use rusqlite::{Connection, params};

/// 2026-11-25T10:00:00Z, the start of an hour.
pub const HOUR: i64 = 1_795_600_800_000;
pub const MINUTE: i64 = 60_000;

/// `shop`, 1, and `blog`, 2, with the confirmed channels 1, a webhook of
/// shop, 2, Slack of every project, and 3, e-mail of shop.
pub fn memory() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    fill(&c);
    c
}

/// The projects and channels of [`memory`] in the store `c`.
pub fn fill(c: &Connection) {
    for slug in ["shop", "blog"] {
        store::create_project(c, slug).unwrap();
    }
    c.execute_batch(
        "INSERT INTO channels(id, project_id, kind, url, secret, created_at, confirmed_at) VALUES
           (1, 1, 'webhook', 'https://hooks.example/a', 's', 1, 1),
           (2, NULL, 'slack', 'https://hooks.slack.com/b', NULL, 1, 1),
           (3, 1, 'email', 'mailto:ops@example.com', NULL, 1, 1);",
    )
    .unwrap();
}

/// The writer's state of a server, which decides rules on events.
pub fn on() -> OnEvents {
    OnEvents::new(&url::Url::parse("https://davy.example/").unwrap())
}

/// Issue `id` of shop at `level`, unresolved and last seen at `last_seen`.
pub fn issue(c: &Connection, id: i64, level: &str, last_seen: i64) {
    c.execute(
        "INSERT INTO issues(id,project_id,grouping_version,fingerprint,title,level,status,first_seen,last_seen,event_count)
         VALUES (?1,1,1,'f'||?1,'TypeError: x is undefined',?2,'unresolved',?3,?3,0)",
        params![id, level, last_seen],
    )
    .unwrap();
}

/// An event of issue `id` at each of `at`, counted in its hour and on
/// its issue as the writer counts it.
pub fn events(c: &Connection, id: i64, at: &[i64]) {
    for &t in at {
        c.execute(
            "INSERT INTO events(project_id,issue_id,event_id,timestamp,received_at,level)
             VALUES (1,?1,lower(hex(randomblob(16))),?2,?2,'error')",
            params![id, t],
        )
        .unwrap();
        c.execute(
            "INSERT INTO issue_hourly(issue_id,hour,count) VALUES (?1,?2,1)
             ON CONFLICT(issue_id,hour) DO UPDATE SET count=count+1",
            params![id, t.div_euclid(3_600_000) * 3_600_000],
        )
        .unwrap();
        c.execute(
            "UPDATE issues SET last_seen=max(last_seen, ?2), event_count=event_count+1 WHERE id=?1",
            params![id, t],
        )
        .unwrap();
    }
}

/// Adds a rule of shop of `kind` with `params` telling `targets` in
/// `state`, and gives its id.
pub fn rule(c: &Connection, kind: &str, params: Params, targets: &[i64], state: State) -> i64 {
    let rule = Rule::new(
        Name::parse("checkout errors").unwrap(),
        Condition::parse(kind, params).unwrap(),
        Targets::parse(targets.to_vec()).unwrap(),
        Severity::Critical,
        None,
        state,
    )
    .unwrap();
    super::store::add(c, "shop", &rule, "cli", HOUR - 1)
        .unwrap()
        .unwrap()
}

/// The parameters of a frequency rule of `threshold` events in `window`.
pub fn frequency(threshold: i64, window: &str) -> Params {
    Params {
        threshold: Some(threshold),
        window: Some(window.to_owned()),
        ..Params::default()
    }
}

/// The parameters of a span rule of `threshold` over the last 10 minutes,
/// for `min_spans` spans or more.
pub fn spans(threshold: i64, min_spans: i64) -> Params {
    Params {
        min_spans: Some(min_spans),
        ..frequency(threshold, "10m")
    }
}

/// `n` requests of project `project`, each a trace of its own that ends at
/// `at` ms: the last takes 900 ms and the others 100, and the first
/// `failed` failed.
pub fn requests(project: i64, at: i64, n: u32, failed: u32) -> Vec<Span> {
    (1..=n)
        .map(|i| {
            let mut trace_id = [0x77; 16];
            trace_id[..4].copy_from_slice(&i.to_le_bytes());
            let mut span_id = [0x77; 8];
            span_id[..4].copy_from_slice(&i.to_le_bytes());
            Span {
                project_id: project,
                trace_id,
                span_id,
                parent_span_id: None,
                end: at * 1_000_000,
                duration: if i == n { 900_000_000 } else { 100_000_000 },
                name: "GET /cart".into(),
                op: None,
                service: Some("api".into()),
                kind: SpanKind::Server,
                status: if i <= failed {
                    SpanStatus::Error
                } else {
                    SpanStatus::Ok
                },
                segment: true,
                source: SpanSource::SpanV2,
                attributes: Vec::new(),
                resource: None,
            }
        })
        .collect()
}

pub fn number(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// The plan SQLite picks for `sql`, its parameters unbound.
pub fn plan(c: &Connection, sql: &str) -> Vec<String> {
    let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let unbound = rusqlite::params_from_iter(std::iter::repeat_n(
        rusqlite::types::Null,
        q.parameter_count(),
    ));
    q.query_map(unbound, |r| r.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}
