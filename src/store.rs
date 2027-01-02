/// The schema of the first release. It runs on every open, before and outside
/// the migration lock, so it never changes: new tables and indexes go into
/// `MIGRATIONS`.
const SCHEMA: &str = "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS projects(id INTEGER PRIMARY KEY, slug TEXT UNIQUE NOT NULL, public_key TEXT UNIQUE NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS issues(id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects(id), grouping_version INTEGER NOT NULL, fingerprint TEXT NOT NULL, title TEXT NOT NULL, culprit TEXT, level TEXT NOT NULL, status TEXT NOT NULL, resolved_in_release TEXT, resolved_at INTEGER, regressed_at INTEGER, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, event_count INTEGER NOT NULL, UNIQUE(project_id, grouping_version, fingerprint));
CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects(id), issue_id INTEGER NOT NULL REFERENCES issues(id), event_id TEXT NOT NULL, timestamp INTEGER NOT NULL, received_at INTEGER NOT NULL, level TEXT NOT NULL, release TEXT, environment TEXT, trace_id TEXT, user_id TEXT, payload BLOB, UNIQUE(project_id, event_id));
CREATE TABLE IF NOT EXISTS issue_hourly(issue_id INTEGER NOT NULL REFERENCES issues(id), hour INTEGER NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(issue_id, hour));
CREATE INDEX IF NOT EXISTS events_issue ON events(issue_id, id DESC);";
mod latest;
mod migrate;
mod migrations;
pub mod new_issues;
mod projects;
mod reads;
mod writer;
use crate::{
    alert,
    event::{ErrorEvent, Timestamp},
    grouping::group,
    rules::apply as rules,
};
use anyhow::Result;
use latest::Latest;
use migrations::MIGRATIONS;
use new_issues::NewIssues;
pub use projects::{create_project, live_project, project_by_slug, project_for_key, project_id};
pub use reads::{
    EventRow, Issue, IssueDetail, ReleaseCount, issue, issue_releases, issues, payload,
    recent_events,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::path::Path;
use tokio::sync::oneshot;
pub use writer::{Queued, Refused, Writer, queue, queue_and_wait, submit, sweep_every};
#[cfg(test)]
pub(crate) use writer::{write_batch, write_batch_with};

/// The queue of jobs from people in the web UI, apart from ingest, so a full
/// ingest queue does not refuse a login.
pub const UI_QUEUE: usize = 64;

/// Where jobs for the writer go.
pub type Sender = crossbeam_channel::Sender<Write>;

#[derive(Debug, PartialEq, Eq)]
pub enum IssueStatus {
    Unresolved,
    Resolved {
        in_release: Option<String>,
        at: Timestamp,
    },
    Ignored,
}
impl IssueStatus {
    /// Applies a new event and returns `at` when the event reopens a resolved
    /// issue. `release` is the event's release and when Davy first saw it.
    pub fn on_event(
        &mut self,
        release: Option<(&str, Timestamp)>,
        at: Timestamp,
    ) -> Option<Timestamp> {
        let Self::Resolved {
            in_release,
            at: resolved_at,
        } = self
        else {
            return None;
        };
        let reopens = release.is_none_or(|(version, first_seen)| {
            in_release.as_deref() == Some(version) || first_seen > *resolved_at
        });
        reopens.then(|| {
            *self = Self::Unresolved;
            at
        })
    }
    fn load(status: &str, in_release: Option<String>, at: Option<Timestamp>) -> Self {
        match status {
            "resolved" => Self::Resolved {
                in_release,
                at: at.unwrap_or(0),
            },
            "ignored" => Self::Ignored,
            _ => Self::Unresolved,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unresolved => "unresolved",
            Self::Resolved { .. } => "resolved",
            Self::Ignored => "ignored",
        }
    }
}
/// The database file in a data directory.
pub const DB_FILE: &str = "davy.sqlite";
/// The `user_version` of a database with every migration run.
#[expect(
    clippy::cast_possible_truncation,
    reason = "there are a few dozen migrations, not 2^32"
)]
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;
/// How long a connection waits for another one's write lock.
pub const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Opens the database in `data`, and creates a missing `data` readable by
/// its owner only, because it holds events, logs and keys. Pending migrations
/// run only while no other process has the database open, see
/// `docs/design.md`, "Migrations". Refuses while a restore runs on `data` or
/// one stopped halfway, see [`crate::backup::swap::idle`].
pub fn open(data: &Path) -> Result<Connection> {
    drop(crate::backup::swap::idle(data)?);
    let mut dir = std::fs::DirBuilder::new();
    dir.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.create(data)?;
    let mut c = migrate::open(&data.join(DB_FILE), migrate::WAIT)?;
    init(&mut c)?;
    Ok(c)
}
/// Keeps the temporary files of `c` in memory, as the writer thread's
/// connection needs: [`Writer::start_with`] calls it. Inserting or deleting
/// an event fires the triggers on `events`, so SQLite keeps a statement
/// journal, a copy of each page the statement changes, and with the default
/// `temp_store` one that outgrows 64 KiB goes to a temporary file, which
/// every later statement of the transaction then writes too. Every
/// statement the writer runs is bounded by its batch, so what it keeps in
/// memory is bounded too. Migrations run on a connection of their own, and
/// read connections keep the default, so a large sort of the `sql` tool or
/// the web UI spills to disk. Timings under "Errors" in docs/design.md.
pub fn temp_in_memory(c: &Connection) -> rusqlite::Result<()> {
    c.pragma_update(None, "temp_store", "MEMORY")
}
/// Opens the database in `data` for a command that changes a few rows,
/// such as `davy drop live`: it creates neither the directory nor the
/// database and runs no migration. A missing store, or one an older or a
/// newer Davy wrote, is an error that says what to run.
pub fn open_current(data: &Path) -> Result<Connection> {
    let path = exists(data)?;
    let c = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(BUSY_TIMEOUT)?;
    c.pragma_update(None, "foreign_keys", true)?;
    current(data, c.query_row("PRAGMA user_version", [], |r| r.get(0))?)?;
    Ok(c)
}
/// The database file in `data`, or an error that says to start a server
/// there first, for a command that does not create one. Refuses as
/// [`open`] does.
pub(crate) fn exists(data: &Path) -> Result<std::path::PathBuf> {
    drop(crate::backup::swap::idle(data)?);
    let path = data.join(DB_FILE);
    anyhow::ensure!(
        path.exists(),
        "no database in {}: run davy serve --data {} first",
        data.display(),
        data.display()
    );
    Ok(path)
}
/// Whether another process has the database in `data` open, such as a
/// server. Only for a database that exists.
pub fn in_use(data: &Path) -> Result<bool> {
    migrate::in_use(&data.join(DB_FILE))
}
/// Writes a database into the directory `data` that lacks only the newest
/// migration, like one the previous Davy wrote. It is built from the first
/// schema and the migrations before the newest, so it stays one behind when
/// later releases add some.
#[cfg(test)]
pub(crate) fn one_behind(data: &Path) -> u32 {
    std::fs::create_dir_all(data).unwrap();
    let c = Connection::open(data.join(DB_FILE)).unwrap();
    c.execute_batch(SCHEMA).unwrap();
    let behind = MIGRATIONS.len() - 1;
    for sql in &MIGRATIONS[..behind] {
        c.execute_batch(sql).unwrap();
    }
    c.execute_batch(&format!("PRAGMA user_version={behind}"))
        .unwrap();
    u32::try_from(behind).unwrap()
}
/// Refuses a database at schema `version` that this build did not
/// migrate to: a newer one, see [`refuse_newer`], or an older one, which
/// a server upgrades.
pub(crate) fn current(data: &Path, version: u32) -> Result<()> {
    refuse_newer(version)?;
    anyhow::ensure!(
        version >= SCHEMA_VERSION,
        "the database in {} is from an older Davy: run davy serve --data {} once to upgrade it",
        data.display(),
        data.display()
    );
    Ok(())
}
/// Creates the schema and runs pending migrations. The server and a CLI
/// process may open the same directory at once, so the version is read inside
/// a write transaction.
pub fn init(c: &mut Connection) -> Result<()> {
    refuse_newer(c.query_row("PRAGMA user_version", [], |r| r.get(0))?)?;
    c.execute_batch(SCHEMA)?;
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let done: u32 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    refuse_newer(done)?;
    for (version, sql) in (1_u32..).zip(MIGRATIONS).filter(|(v, _)| *v > done) {
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", version)?;
    }
    tx.commit()?;
    Ok(())
}
/// Refuses a store that a newer Davy migrated past `MIGRATIONS`. This one
/// would ignore what those migrations added, such as the projects' own
/// retention and `id_floor`, and could delete logs a project keeps or give
/// a new issue the id of a deleted one.
pub(crate) fn refuse_newer(done: u32) -> Result<()> {
    anyhow::ensure!(
        done <= SCHEMA_VERSION,
        "a newer Davy has upgraded this data directory to schema version {done}, and this one knows versions up to {SCHEMA_VERSION}. Run that release or a newer one, or restore the backup taken before the upgrade"
    );
    Ok(())
}
/// Writes one event in a transaction of its own.
pub fn insert(c: &Connection, project: i64, e: &ErrorEvent) -> Result<()> {
    let mut latest = Latest::default();
    add(c, project, e, &mut latest, &mut NewIssues::default())?;
    latest.keep(c)
}
/// Writes one event. `latest` gives the newest event of each issue its
/// payload when the transaction ends.
fn add<'a>(
    c: &Connection,
    project: i64,
    e: &'a ErrorEvent,
    latest: &mut Latest<'a>,
    issues: &mut NewIssues,
) -> Result<()> {
    let duplicate: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE project_id=?1 AND event_id=?2)",
        params![project, e.event_id.0],
        |r| r.get(0),
    )?;
    if duplicate {
        return Ok(());
    }
    let g = group(e);
    // A person discarded the issue: count the event, store nothing.
    if crate::discard::discarded(c, project, g.version, &g.fingerprint)? {
        return Ok(crate::discard::count(c, project, e.received_at)?);
    }
    let Some(opened) = new_issues::open(c, project, &g, e, issues)? else {
        let day = crate::retention::DAY_MS;
        let day_ms = e.received_at.div_euclid(day) * day;
        return crate::items::client_report::add_own(
            c,
            project,
            day_ms,
            new_issues::OVER_CAP,
            "error",
            1,
        );
    };
    let (id,count,status,release,at,title,culprit): (i64,i64,String,Option<String>,Option<i64>,String,Option<String>) = c.query_row("SELECT id,event_count,status,resolved_in_release,resolved_at,title,culprit FROM issues WHERE project_id=?1 AND grouping_version=?2 AND fingerprint=?3", params![project,g.version,g.fingerprint], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)))?;
    let mut status = IssueStatus::load(&status, release, at);
    let seen = match &e.release {
        Some(version) => {
            c.execute(
                "INSERT INTO releases(project_id,version,first_seen) VALUES (?1,?2,?3) ON CONFLICT DO NOTHING",
                params![project, version, e.received_at],
            )?;
            let first_seen: Timestamp = c.query_row(
                "SELECT first_seen FROM releases WHERE project_id=?1 AND version=?2",
                params![project, version],
                |r| r.get(0),
            )?;
            Some((version.as_str(), first_seen))
        }
        None => None,
    };
    let regressed = status.on_event(seen, e.received_at);
    let status = status.as_str();
    let kept = latest::sampled(count);
    let payload = kept.then(|| latest::compress(e)).transpose()?;
    c.execute("INSERT INTO events(project_id,issue_id,event_id,timestamp,received_at,level,release,environment,trace_id,user_id,payload) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",params![project,id,e.event_id.0,e.timestamp,e.received_at,e.level.as_str(),e.release,e.environment,e.trace_id,e.user_id,payload])?;
    latest.after(id, c.last_insert_rowid(), e, kept);
    c.execute("UPDATE issues SET event_count=event_count+1,first_seen=min(first_seen,?2),last_seen=max(last_seen,?2),status=?3,regressed_at=coalesce(?4,regressed_at),resolved_at=CASE WHEN ?4 IS NOT NULL THEN NULL ELSE resolved_at END,resolved_in_release=CASE WHEN ?4 IS NOT NULL THEN NULL ELSE resolved_in_release END WHERE id=?1",params![id,e.timestamp,status,regressed])?;
    c.execute("INSERT INTO issue_hourly(issue_id,hour,count) VALUES (?1,?2,1) ON CONFLICT(issue_id,hour) DO UPDATE SET count=count+1", params![id,e.timestamp.div_euclid(3_600_000)*3_600_000])?;
    if opened || regressed.is_some() {
        let issue = alert::Issue {
            id,
            title,
            culprit,
            level: e.level.as_str().to_owned(),
            release: e.release.clone(),
        };
        let notice = if opened {
            alert::Notice::IssueNew(issue)
        } else {
            alert::Notice::IssueRegressed(issue)
        };
        crate::rules::writer::on_issue(c, project, &notice, e, issues.rules.as_ref())?;
    }
    Ok(())
}
pub enum Job {
    Scrub {
        project: i64,
        policy: crate::scrub::Policy,
    },
    Ingest {
        project: i64,
        events: Vec<ErrorEvent>,
        /// What the request paid for the events. It goes back to the budget
        /// when the writer is done with the job, not when the client hangs up.
        held: crate::http::body::Held,
    },
    /// A new status for one or more issues, all of them or none.
    SetStatus {
        issues: crate::issues::IssueIds,
        status: IssueStatus,
    },
    Ping {
        monitor: i64,
        at: Timestamp,
        failed: bool,
    },
    /// Alerts for late monitors, and deleting what expired by `at`, errors
    /// by `error_days`.
    Sweep {
        at: Timestamp,
        error_days: crate::retention::ErrorDays,
    },
    /// Deletes the row of a removed project that holds nothing, in a
    /// transaction of its own, see [`crate::removal::forget`].
    Forget { at: Timestamp },
    /// A status page change an agent asked for over MCP.
    Status(crate::status::job::Job),
    /// New retention settings for one project, asked by a person or an
    /// agent.
    SetRetention(crate::retention::Change, crate::retention::By),
    /// The result of one HTTP check that started at `at`.
    Check {
        monitor: i64,
        at: Timestamp,
        checked: crate::monitor::check::Checked,
    },
    /// A result of the RDAP task: a bootstrap, or what a registry said of
    /// a domain.
    Rdap(crate::monitor::rdap_store::Write),
    /// The result of one attempt to send a notification.
    Delivery {
        /// The rows one send covered: one, or every row of a digest.
        ids: Vec<i64>,
        at: Timestamp,
        result: alert::Sent,
    },
    /// A step of an e-mail recipient's confirmation, see src/alert/confirm.rs.
    Confirm(alert::confirm::Change),
    /// Client reports, user feedback and sessions from one envelope.
    Items {
        project: i64,
        at: Timestamp,
        items: Vec<crate::items::SdkItem>,
    },
    /// What an agent reported with `submit_feedback`.
    Feedback {
        at: Timestamp,
        feedback: crate::feedback::Feedback,
    },
    /// A login, a logout or a new password from the web UI.
    Account(crate::accounts::store::Change),
    /// A check-in from a Sentry SDK, or why it was refused.
    CheckIn {
        project: i64,
        at: Timestamp,
        item: crate::monitor::checkin::Item,
    },
    /// The first time Davy saw `what`. A later one changes nothing.
    First {
        what: crate::firsts::First,
        at: Timestamp,
    },
    /// Records and bytes ingest accepted, see src/usage.rs.
    Usage(Vec<crate::usage::Row>),
    /// Logs the log writer stored and retention cut, see
    /// src/usage/stored.rs.
    LogDays(crate::logs::store::log_days::Flush),
    /// The spans stored per index day and project and the pairs trace
    /// retention cut, as [`Job::LogDays`] for logs.
    TraceDays(crate::logs::store::log_days::Flush),
    /// The series, names, folds and refusals of the series cap per day
    /// and project, see src/metrics/cap_store.rs.
    MetricDays(Vec<(jiff::civil::Date, i64, crate::metrics::cap::Day)>),
    /// The points metric drop rules dropped, or would drop, per day,
    /// rule and project, see [`crate::drops::counts::write_metric`].
    MetricDrops(Vec<(crate::drops::Key, crate::usage::Count)>),
    /// The pairs metric retention cut, as [`Job::TraceDays`] for spans.
    MetricMarks(crate::logs::store::log_days::Flush),
    /// A log search a person or an agent ran at `at`, which the savings
    /// view reads, see src/usage/savings/searches.rs.
    Search {
        at: Timestamp,
        search: crate::usage::savings::searches::Search,
    },
    /// A shadow rule an agent adds or removes over MCP, or a rule an agent
    /// a person unlocked makes live, see src/drops/agent.rs.
    Drop(crate::drops::AgentChange),
    /// A change to an agent token, see src/tokens.rs.
    Token(crate::tokens::Change),
    /// A row of the ledger, see src/ledger.rs.
    Ledger(crate::ledger::Entry),
    /// A change and its ledger row, which says how the change ended,
    /// written in the same transaction: a person's change from the web UI,
    /// and an agent's change that deletes data.
    Recorded {
        job: Box<Job>,
        entry: crate::ledger::Entry,
    },
    /// What the quota gate refused, see src/quota.rs.
    Quota(crate::quota::Flush),
    /// What a pass of the rule evaluator read, applied alone.
    Rules(crate::rules::apply::Found),
    /// An agent's change to alert rules over MCP.
    RuleAgent(crate::rules::agent::Job),
    /// A person's change to an alert rule or an issue's ticket from the
    /// web UI, always inside [`Job::Recorded`].
    RulePerson(crate::rules::person::Job),
}
impl Job {
    /// The project a job from a client writes to, which the writer skips
    /// once the project is being removed or gone.
    fn project(&self) -> Option<i64> {
        match self {
            Self::Ingest { project, .. }
            | Self::Items { project, .. }
            | Self::CheckIn { project, .. } => Some(*project),
            Self::Search { search, .. } => search.project,
            Self::Recorded { job, .. } => job.project(),
            _ => None,
        }
    }
    /// Whether the job changes a retention setting, so its batch holds the
    /// retention lock.
    pub fn sets_retention(&self) -> bool {
        match self {
            Self::SetRetention(..) => true,
            Self::Recorded { job, .. } => job.sets_retention(),
            _ => false,
        }
    }
    /// Whether the job changes `traces_days`, so it waits for the trace
    /// writer's lock, see [`crate::retention::TraceLock`].
    pub fn sets_trace_retention(&self) -> bool {
        match self {
            Self::SetRetention(change, _) => change.traces_days.is_some(),
            Self::Recorded { job, .. } => job.sets_trace_retention(),
            _ => false,
        }
    }
    /// Whether the job changes `metrics_days`, so it waits for the metric
    /// writer's lock, see [`crate::retention::MetricLock`].
    pub fn sets_metric_retention(&self) -> bool {
        match self {
            Self::SetRetention(change, _) => change.metrics_days.is_some(),
            Self::Recorded { job, .. } => job.sets_metric_retention(),
            _ => false,
        }
    }
}
pub type Outcome = std::result::Result<(), String>;
pub struct Write {
    pub job: Job,
    pub done: oneshot::Sender<Outcome>,
}
/// Alerts for late monitors, and deletes what expired by `at`.
fn sweep(c: &Connection, at: Timestamp, error_days: crate::retention::ErrorDays) -> Result<()> {
    crate::monitor::store::sweep(c, at)?;
    let lost =
        crate::retention::errors::sweep(c, at, error_days, crate::retention::errors::BUDGET)?;
    if let Some(line) = alert::resolves::dropped(lost) {
        crate::self_report::warn("sweep", format_args!("error retention: {line}"));
    }
    crate::removal::sweep(c, at)?;
    crate::accounts::store::sweep(c, at)?;
    crate::items::client_report::prune(c, at)?;
    crate::quota::prune(c, at)?;
    crate::items::session::prune(c, at)?;
    crate::usage::prune(c, at)?;
    crate::discard::prune(c, at)?;
    crate::usage::savings::searches::prune(c, at)?;
    crate::usage::stored::sweep(c, at)?;
    crate::drops::counts::prune(c, at)?;
    crate::rules::store::sweep(c, at)?;
    crate::tokens::prune(c, at)?;
    crate::ledger::prune(c, at)?;
    Ok(())
}
/// Whether `job`, a change an agent's call asked for as destructive, would
/// delete data as the store stands now, read before the writer applies it:
/// a cut of retention, or a rule made live. Another change may have come
/// first, so the ledger marks the row by what the change did, not by what
/// it was admitted as.
fn deletes(c: &Connection, job: &Job) -> Result<bool> {
    Ok(match job {
        Job::SetRetention(change, crate::retention::By::Unlocked(_, defaults)) => {
            crate::retention::destructive(c, change, *defaults)?.is_some()
        }
        Job::Drop(crate::drops::AgentChange::Live { .. }) => true,
        _ => false,
    })
}
/// `entry` of a [`Job::Recorded`] as the store stands before its job:
/// marked destructive only when the job would delete data, see
/// [`deletes`], and for a token's lock that also ends its publish unlock,
/// saying so.
fn found(c: &Connection, job: &Job, entry: &crate::ledger::Entry) -> Result<crate::ledger::Entry> {
    let mut found = entry.clone();
    found.destructive = entry.destructive && deletes(c, job)?;
    if let Job::Token(change) = job {
        found.summary = crate::ledger::describe::token_now(c, change)?.summary;
    }
    Ok(found)
}
/// Stores the events of one request.
fn ingest<'a>(
    c: &Connection,
    project: i64,
    events: &'a [ErrorEvent],
    latest: &mut Latest<'a>,
    issues: &mut NewIssues,
) -> Result<()> {
    for e in events {
        add(c, project, e, latest, issues)?;
        if e.symbolicated {
            crate::firsts::record(c, crate::firsts::First::Symbolicated, e.received_at)?;
        }
    }
    Ok(())
}
/// Runs one job. The outer error is a database failure that aborts the batch,
/// the inner one a problem with this job alone. A client's job for a project
/// being removed or gone, queued before its key was revoked, is skipped, see
/// src/removal.rs.
/// Applies `job` and adds its ledger row `entry`, with how it ended, in
/// the same transaction.
fn recorded<'a>(
    c: &Connection,
    job: &'a Job,
    entry: &crate::ledger::Entry,
    latest: &mut Latest<'a>,
    issues: &mut NewIssues,
) -> Result<Outcome> {
    let found = found(c, job, entry)?;
    let outcome = apply(c, job, latest, issues)?;
    let mut row = found.of_result(&outcome);
    row.destructive &= outcome.is_ok();
    match job {
        Job::RuleAgent(job) => crate::rules::agent::noted(job, &mut row),
        Job::RulePerson(job) => crate::rules::person::noted(job, &mut row),
        _ => {}
    }
    crate::ledger::add(c, &row)?;
    Ok(outcome)
}

fn apply<'a>(
    c: &Connection,
    job: &'a Job,
    latest: &mut Latest<'a>,
    issues: &mut NewIssues,
) -> Result<Outcome> {
    match job.project() {
        Some(project) if !crate::removal::accepts(c, project)? => Ok(Ok(())),
        _ => run(c, job, latest, issues),
    }
}
/// Runs one job that [`apply`] let through.
fn run<'a>(
    c: &Connection,
    job: &'a Job,
    latest: &mut Latest<'a>,
    issues: &mut NewIssues,
) -> Result<Outcome> {
    match job {
        Job::Ingest {
            project, events, ..
        } => Ok(Ok(ingest(c, *project, events, latest, issues)?)),
        Job::SetStatus { issues, status } => crate::issues::set_status(c, issues, status),
        Job::Ping {
            monitor,
            at,
            failed,
        } => {
            let found = crate::monitor::store::ping(c, *monitor, *at, *failed)?;
            Ok(found
                .then_some(())
                .ok_or_else(|| format!("no monitor {monitor}")))
        }
        Job::Sweep { at, error_days } => {
            sweep(c, *at, *error_days)?;
            Ok(Ok(()))
        }
        Job::Forget { at } => {
            crate::removal::forget(c, *at)?;
            Ok(Ok(()))
        }
        Job::Usage(rows) => Ok(Ok(crate::usage::write(c, rows)?)),
        Job::LogDays(flush) => Ok(Ok(crate::usage::stored::write(c, flush)?)),
        Job::TraceDays(flush) => Ok(Ok(crate::usage::stored::write_traces(c, flush)?)),
        Job::MetricDays(days) => Ok(Ok(crate::metrics::cap_store::write_days(c, days)?)),
        Job::MetricDrops(rows) => Ok(Ok(crate::drops::counts::write_metric(c, rows)?)),
        Job::MetricMarks(flush) => Ok(Ok(crate::usage::stored::write_metrics(c, flush)?)),
        Job::Search { at, search } => Ok(Ok(crate::usage::savings::searches::add(c, *at, search)?)),
        Job::Drop(change) => crate::drops::apply(c, change),
        Job::Quota(flush) => Ok(Ok(crate::quota::write(c, flush)?)),
        Job::Rules(found) => Ok(Ok(rules::apply(c, found, issues.rules.as_ref())?)),
        Job::RuleAgent(job) => crate::rules::agent::apply(c, job),
        Job::RulePerson(job) => crate::rules::person::apply(c, job, crate::time::now_ms()),
        Job::Check {
            monitor,
            at,
            checked,
        } => {
            crate::monitor::store::checked(c, *monitor, *at, checked)?;
            Ok(Ok(()))
        }
        Job::Rdap(write) => Ok(Ok(crate::monitor::rdap_store::apply(c, write)?)),
        Job::Delivery { ids, at, result } => {
            alert::store::delivered(c, ids, *at, result)?;
            Ok(Ok(()))
        }
        Job::Confirm(change) => alert::confirm::apply(c, change),
        Job::Items { project, at, items } => {
            crate::items::add(c, *project, *at, items)?;
            Ok(Ok(()))
        }
        Job::Feedback { at, feedback } => {
            crate::feedback::add(c, feedback, *at)?;
            Ok(Ok(()))
        }
        Job::Scrub { project, policy } => {
            let found = crate::scrub::settings::set(c, *project, policy)?;
            Ok(found
                .then_some(())
                .ok_or_else(|| format!("no project {project}")))
        }
        Job::Account(change) => crate::accounts::store::apply(c, change),
        Job::Token(change) => crate::tokens::apply(c, change),
        Job::Status(job) => crate::status::job::apply(c, job),
        Job::Ledger(entry) => Ok(Ok(crate::ledger::add(c, entry)?)),
        Job::Recorded { job, entry } => recorded(c, job, entry, latest, issues),
        Job::SetRetention(change, by) => Ok(crate::retention::set(c, change, *by)?.map(drop)),
        Job::First { what, at } => {
            crate::firsts::record(c, *what, *at)?;
            Ok(Ok(()))
        }
        Job::CheckIn { project, at, item } => {
            crate::monitor::checkin_store::apply(c, *project, *at, item)?;
            Ok(Ok(()))
        }
    }
}
#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
