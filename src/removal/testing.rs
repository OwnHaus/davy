//! What the tests of removing a project share.

use super::{Args, OWNED, run};
use crate::{
    event::ErrorEvent,
    logs::store::log_days::{Flush, Mark, Segment},
    retention::Days,
    store::{self, Job, Write as Queued, Writer},
    time,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::BufRead, io::Cursor, path::PathBuf};

/// A server's writer on a data directory of its own, with projects `shop`
/// and `api`, and a connection to read what it wrote.
pub struct Server {
    pub root: PathBuf,
    pub writer: Writer,
    pub c: Connection,
}

impl Server {
    pub fn new(name: &str) -> Self {
        let root = crate::test_support::scratch(name);
        let writer = Writer::start(store::open(&root).unwrap(), 8).unwrap();
        let c = store::open(&root).unwrap();
        for slug in ["shop", "api"] {
            store::create_project(&c, slug).unwrap();
        }
        Self { root, writer, c }
    }

    /// Runs `job` on the writer, and returns how it ended.
    pub fn outcome(&self, job: Job) -> store::Outcome {
        let (done, outcome) = tokio::sync::oneshot::channel();
        self.writer.sender.send(Queued { job, done }).unwrap();
        outcome.blocking_recv().unwrap()
    }

    pub fn run(&self, job: Job) {
        self.outcome(job).unwrap();
    }

    pub fn ingest(&self, project: i64, messages: &[&str]) {
        self.run(ingest(project, messages));
    }

    pub fn sweep(&self) {
        self.sweep_at(time::now_ms());
    }

    /// A sweep at `at` and the job that deletes a removed project's row
    /// after it, as the server queues them.
    pub fn sweep_at(&self, at: i64) {
        let error_days = Days::new(90).unwrap().into();
        self.run(Job::Sweep { at, error_days });
        self.run(Job::Forget { at });
    }

    /// The passes of a sweep that delete a project being removed: the
    /// error sweep, [`super::sweep`] and [`super::forget`], without the
    /// others, which would prune what [`seed`] dated long ago.
    pub fn expire(&self) {
        let error_days = Days::new(90).unwrap().into();
        let budget = crate::retention::errors::BUDGET;
        let now = time::now_ms();
        crate::retention::errors::sweep(&self.c, now, error_days, budget).unwrap();
        super::sweep(&self.c, now).unwrap();
        super::forget(&self.c, now).unwrap();
    }

    pub fn number(&self, sql: &str) -> i64 {
        self.c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// `davy project remove` of `slug`, with `answer` typed on a terminal
    /// or none. Its standard output and error, or its error.
    pub fn remove(
        &self,
        slug: &str,
        yes: bool,
        answer: Option<&str>,
    ) -> Result<(Value, String), String> {
        let args = Args {
            slug: slug.to_owned(),
            data: self.root.clone(),
            yes,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut typed = answer.map(|a| Cursor::new(a.as_bytes().to_vec()));
        let answer = typed.as_mut().map(|t| t as &mut dyn BufRead);
        run(&mut out, &mut err, answer, &args).map_err(|e| format!("{e:#}"))?;
        let shown = serde_json::from_slice(&out).unwrap();
        Ok((shown, String::from_utf8(err).unwrap()))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.root));
    }
}

/// A client's job with an event of each of `messages` for `project`.
pub fn ingest(project: i64, messages: &[&str]) -> Job {
    let events = messages.iter().map(|m| error(m)).collect();
    let held = crate::http::body::Budget::new(0).hold();
    Job::Ingest {
        project,
        events,
        held,
    }
}

fn error(message: &str) -> ErrorEvent {
    let v = json!({"message": message, "environment": "prod", "release": "v1"});
    let mut e = ErrorEvent::parse(v).unwrap();
    e.received_at = time::now_ms();
    e.timestamp = e.received_at;
    e
}

/// Gives project `id` a row in each table of [`OWNED`], logs of a day
/// retention has not cut yet, a trace day and a metric day it cut, user feedback, a discarded issue, and a
/// monitor and a channel with a check and a notification that went out,
/// and an alert rule that tells the channel with a firing of an issue:
/// data in every store but its events.
pub fn seed(c: &Connection, id: i64) {
    let now = time::now_ms();
    for o in &OWNED {
        if !matches!(
            o.table,
            "drop_rules"
                | "log_days"
                | "trace_days"
                | "metric_days"
                | "notifications"
                | "expiry_warnings"
                | "maintenance"
        ) {
            seed_row(c, o.table, id);
        }
    }
    c.execute_batch(&format!(
        "INSERT INTO log_days(day, project_id, records, bytes) VALUES ('2026-11-30', {id}, 3, 2048);
         INSERT INTO trace_days(day, project_id, spans, bytes, cut) VALUES ('2026-11-30', {id}, 3, 2048, 1);
         INSERT INTO metric_days(day, project_id, series, cut) VALUES ('2026-11-30', {id}, 3, 1);
         INSERT INTO drop_rules(project_id, position, live, by, level, keep_percent, created_at, changed_at)
           VALUES ({id}, 1, 1, 'person', 5, 0, 1, 1);
         INSERT INTO user_feedback(project_id, received_at, issue_id, message)
           VALUES ({id}, {now}, (SELECT min(id) FROM issues WHERE project_id={id}), 'slow');
         UPDATE issues SET discarded_at=1 WHERE id=(SELECT max(id) FROM issues WHERE project_id={id});
         INSERT INTO latest_payloads(issue_id, event, payload)
           VALUES ((SELECT max(id) FROM issues WHERE project_id={id}), 0, x'00');
         INSERT INTO expiry_warnings(project_id, what, subject, stage, not_after_low, not_after_high)
           VALUES ({id}, 'certificate', 'api.example.com:443', 1, 1, 1);
         INSERT INTO maintenance(scope, project_id, starts_at, ends_at, created_at)
           VALUES ('project', {id}, 1, 2, 1);
         INSERT INTO monitors(project_id, name, kind, every_s, state, created_at)
           VALUES ({id}, 'cron', 'heartbeat', 60, 'pending', 1);
         INSERT INTO checks(monitor_id, at, ok) VALUES (last_insert_rowid(), 1, 1);
         INSERT INTO channels(project_id, kind, url, created_at) VALUES ({id}, 'webhook', 'https://example.com', 1);
         INSERT INTO notifications(channel_id, type, payload, created_at, next_at, sent_at, project_id)
           VALUES (last_insert_rowid(), 'issue', '{{}}', 1, 1, 1, {id});
         INSERT INTO rules(project_id, name, state, kind, condition, severity, max_per_hour, created_at, created_by)
           VALUES ({id}, 'new issues', 'live', 'issue.new', '{{}}', 'error', 20, 1, 'cli');
         INSERT INTO rule_targets(rule_id, channel_id)
           VALUES (last_insert_rowid(), (SELECT max(id) FROM channels WHERE project_id={id}));
         INSERT INTO rule_firings(rule_id, issue_id, opened_at, value, outcome)
           VALUES ((SELECT max(id) FROM rules WHERE project_id={id}),
             (SELECT min(id) FROM issues WHERE project_id={id}), 1, 1, 'sent');
         INSERT INTO issue_links(issue_id, channel_id, kind, state, url, external_id, created_at, created_by)
           VALUES ((SELECT min(id) FROM issues WHERE project_id={id}),
             (SELECT max(id) FROM channels WHERE project_id={id}), 'github', 'open',
             'https://github.com/acme/shop/issues/1', '#1', 1, 'rule 1');
         INSERT INTO issue_link_rounds(issue_id, channel_id, round)
           VALUES ((SELECT min(id) FROM issues WHERE project_id={id}),
             (SELECT max(id) FROM channels WHERE project_id={id}), 1);"
    ))
    .unwrap();
}

/// Marks every log and span of project `id` cut, as retention does once
/// their days passed, and full passes of both on a day after the removal.
pub fn cut(c: &Connection, id: i64) {
    for days in ["log_days", "trace_days", "metric_days"] {
        c.execute(
            &format!("UPDATE {days} SET cut=1 WHERE project_id=?1"),
            [id],
        )
        .unwrap();
    }
    pass(c, time::day_of(time::now_ns()).tomorrow().unwrap());
}

/// Writes what the log, the trace and the metric writer queue after full
/// retention passes that started on `day` and cut every day they had to.
pub fn pass(c: &Connection, day: jiff::civil::Date) {
    log_pass(c, day);
    trace_pass(c, day);
    metric_pass(c, day);
}

/// [`pass`] of the log writer alone.
pub fn log_pass(c: &Connection, day: jiff::civil::Date) {
    crate::usage::stored::write(c, &passed(day)).unwrap();
}

/// [`pass`] of the trace writer alone.
pub fn trace_pass(c: &Connection, day: jiff::civil::Date) {
    crate::usage::stored::write_traces(c, &passed(day)).unwrap();
}

/// [`pass`] of the metric writer alone.
pub fn metric_pass(c: &Connection, day: jiff::civil::Date) {
    crate::usage::stored::write_metrics(c, &passed(day)).unwrap();
}

fn passed(day: jiff::civil::Date) -> Flush {
    let segments = vec![Segment {
        rows: Vec::new(),
        marks: vec![Mark::Pass(day)],
    }];
    Flush {
        segments,
        ..Flush::default()
    }
}

/// A row of `table` for project `id`, every other column that needs a
/// value given one of its type.
pub fn seed_row(c: &Connection, table: &str, id: i64) {
    let mut q = c
        .prepare("SELECT name, type FROM pragma_table_info(?1) WHERE name<>'project_id' AND \"notnull\" AND dflt_value IS NULL")
        .unwrap();
    let columns: Vec<(String, String)> = q
        .query_map([table], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let (mut names, mut values) = (vec!["project_id".to_owned()], vec![id.to_string()]);
    for (n, (name, kind)) in columns.into_iter().enumerate() {
        names.push(name);
        values.push(match kind.as_str() {
            "TEXT" => "'seed'".to_owned(),
            "BLOB" => format!("x'{id:02x}'"),
            _ => format!("{}", id * 100 + i64::try_from(n).unwrap()),
        });
    }
    let sql = format!(
        "INSERT OR IGNORE INTO {table}({}) VALUES ({})",
        names.join(", "),
        values.join(", ")
    );
    c.execute(&sql, []).unwrap();
}

/// The rows of project `id` in each table with a `project_id` column, the
/// tables with none left out, and the rows that point at its monitors,
/// channels, issues and rules.
pub fn held(c: &Connection, id: i64) -> BTreeMap<String, i64> {
    let mut held = BTreeMap::new();
    let mut count = |name: String, sql: String| {
        let n: i64 = c.query_row(&sql, [id], |r| r.get(0)).unwrap();
        if n > 0 {
            held.insert(name, n);
        }
    };
    for table in keyed(c, "project_id") {
        count(
            table.clone(),
            format!("SELECT count(*) FROM {table} WHERE project_id=?1"),
        );
    }
    for (table, column, parent) in [
        ("checks", "monitor_id", "monitors"),
        ("notifications of channels", "channel_id", "channels"),
        ("issue_hourly", "issue_id", "issues"),
        ("issue_days", "issue_id", "issues"),
        ("issue_tags", "issue_id", "issues"),
        ("latest_payloads", "issue_id", "issues"),
        ("issue_links", "issue_id", "issues"),
        ("issue_link_rounds", "issue_id", "issues"),
        ("rule_targets", "rule_id", "rules"),
        ("rule_firings", "rule_id", "rules"),
    ] {
        let from = table.split(' ').next().unwrap();
        count(
            table.to_owned(),
            format!(
                "SELECT count(*) FROM {from} WHERE {column} IN (SELECT id FROM {parent} WHERE project_id=?1)"
            ),
        );
    }
    held
}

/// The tables with a column named `column`.
pub fn keyed(c: &Connection, column: &str) -> Vec<String> {
    let mut q = c
        .prepare(
            "SELECT s.name FROM sqlite_schema s, pragma_table_info(s.name) i
             WHERE s.type='table' AND i.name=?1 ORDER BY s.name",
        )
        .unwrap();
    q.query_map([column], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// What [`seed`] and two events of two issues give a project.
pub fn seeded() -> BTreeMap<String, i64> {
    let one = |t: &str| (t.to_owned(), 1);
    let mut all: BTreeMap<String, i64> = OWNED.iter().map(|o| one(o.table)).collect();
    let pointing = [
        "user_feedback",
        "monitors",
        "checks",
        "channels",
        "notifications of channels",
        "latest_payloads",
        "issue_links",
        "issue_link_rounds",
        "rules",
        "rule_targets",
        "rule_firings",
    ];
    all.extend(pointing.map(one));
    let more = [
        ("events", 2),
        ("issues", 2),
        ("releases", 2),
        // A row per issue the triggers on `events` keep, and the seeded one.
        ("event_hourly", 3),
        ("issue_hourly", 2),
        ("issue_days", 2),
        ("issue_tags", 4),
    ];
    all.extend(more.map(|(t, n)| (t.to_owned(), n)));
    all
}

pub fn key(c: &Connection, id: i64) -> String {
    c.query_row("SELECT public_key FROM projects WHERE id=?1", [id], |r| {
        r.get(0)
    })
    .unwrap()
}
