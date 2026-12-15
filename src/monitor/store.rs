//! Monitor rows. The tables are created by the migrations in `crate::store`.

use super::{
    Change, Expect, HeartbeatToken, NewMonitor, Outcome, Reason, State, Target,
    check::{Checked, Due},
    checkin::MonitorSlug,
};
use crate::{
    alert::{self, Incident, Notice},
    event::Timestamp,
};
use anyhow::Result;
use rusqlite::{
    Connection, OptionalExtension, params,
    types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef},
};
use serde::Serialize;

pub const MAX_MONITORS: i64 = 1000;
/// A failed HTTP check is confirmed this soon instead of after `every`.
const CONFIRM_AFTER_MS: Timestamp = 10_000;

#[derive(Debug, PartialEq, Eq)]
pub struct Added {
    pub id: i64,
    /// The URL of an HTTP monitor, the ping path of a heartbeat,
    /// `/api/heartbeat/<token>`, `host:port` of a TCP monitor, or
    /// `name type` of a DNS monitor.
    pub target: String,
}

/// Errs when a monitor of `project` already takes check-ins for `slug`.
pub(super) fn slug_free(c: &Connection, project: i64, slug: &str) -> Result<()> {
    let in_use: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM monitors WHERE project_id=?1 AND slug=?2)",
        params![project, slug],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        !in_use,
        "the project already has a monitor with slug {slug}"
    );
    Ok(())
}

/// Stores the columns of `m`'s kind in monitor `id`'s new row: what an
/// HTTP check sends, the host and port of a TCP check, and how far ahead
/// the certificate warns. An HTTP monitor and a TCP monitor with TLS warn
/// 14 days ahead unless told otherwise. Every other monitor has no expiry
/// and stays `NULL`.
fn write_kind(c: &Connection, id: i64, m: &NewMonitor) -> Result<()> {
    match &m.target {
        Target::Http(http) => super::http_store::write(c, id, Some(http))?,
        Target::Tcp { .. } => super::tcp_store::write(c, id, &m.target)?,
        Target::Dns { .. } => {
            super::tcp_store::write(c, id, &m.target)?;
            super::dns_store::write(c, id, &m.target)?;
        }
        Target::Heartbeat { .. } => {}
    }
    if let Some(expiry) = &m.expiry {
        c.execute(
            "UPDATE monitors SET tls_expiry_s=?2 WHERE id=?1",
            params![id, expiry.tls().map(|d| d.as_secs().cast_signed())],
        )?;
    }
    Ok(())
}

/// The kind and listed target of a TCP or DNS check, `host:port` or
/// `name type`.
fn socket_target(target: &Target) -> (&'static str, String) {
    match target {
        Target::Tcp { host, port, .. } => ("tcp", super::tcp_store::written(host, *port)),
        Target::Dns { name, record, .. } => ("dns", super::dns_store::written(name, *record)),
        Target::Http(_) | Target::Heartbeat { .. } => ("", String::new()),
    }
}

/// Stores `m` for `project` in the `Pending` state.
pub fn add(c: &Connection, project: i64, m: &NewMonitor, now: Timestamp) -> Result<Added> {
    let secs = |d: std::time::Duration| d.as_secs().cast_signed();
    let (kind, url, expect, keyword, token, timeout, grace, target, slug) = match &m.target {
        Target::Http(http) => {
            let (expect, keyword) = expect_columns(http.expect());
            let timeout = Some(secs(http.timeout()));
            let target = http.url().as_str().to_owned();
            (
                "http",
                Some(http.url().as_str()),
                Some(expect),
                keyword,
                None,
                timeout,
                None,
                target,
                None,
            )
        }
        Target::Heartbeat { grace, slug } => {
            let token = HeartbeatToken::random();
            let target = format!("/api/heartbeat/{}", token.as_str());
            let grace = Some(secs(*grace));
            (
                "heartbeat",
                None,
                None,
                None,
                Some(token),
                None,
                grace,
                target,
                slug.as_ref().map(MonitorSlug::as_str),
            )
        }
        Target::Tcp { timeout, .. } | Target::Dns { timeout, .. } => {
            let (kind, target) = socket_target(&m.target);
            let timeout = Some(secs(*timeout));
            (kind, None, None, None, None, timeout, None, target, None)
        }
    };
    if let Some(slug) = slug {
        slug_free(c, project, slug)?;
    }
    // Monitors made by check-ins have a cap of their own, so a sender with
    // the public DSN cannot use up the room the operator needs.
    let inserted = c.execute(
        "INSERT INTO monitors(project_id,name,kind,url,expect,keyword,heartbeat_token,every_s,timeout_s,grace_s,state,created_at,slug)
         SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'pending',?11,?13 WHERE (SELECT count(*) FROM monitors WHERE source='cli') < ?12",
        params![
            project,
            m.name,
            kind,
            url,
            expect,
            keyword,
            token.as_ref().map(HeartbeatToken::as_str),
            secs(m.every),
            timeout,
            grace,
            now,
            MAX_MONITORS,
            slug
        ],
    )?;
    anyhow::ensure!(
        inserted == 1,
        "a data directory holds at most {MAX_MONITORS} monitors"
    );
    let id = c.last_insert_rowid();
    write_kind(c, id, m)?;
    super::domain_store::write(c, id, m.expiry.as_ref(), now)?;
    // The interval in force from now, which the status rollup judges each
    // gap between checks by.
    c.execute(
        "INSERT INTO monitor_every(monitor_id,since,every_s) VALUES(?1,?2,?3)",
        params![id, now, secs(m.every)],
    )?;
    Ok(Added { id, target })
}

/// The columns `expect` and `keyword` of `e`.
pub(super) fn expect_columns(e: &Expect) -> (&'static str, Option<&str>) {
    match e {
        Expect::Status => ("status", None),
        Expect::Keyword(k) => ("keyword", Some(k.as_str())),
        Expect::NoKeyword(k) => ("no_keyword", Some(k.as_str())),
    }
}

/// The [`Expect`] in the columns `expect` and `keyword` of monitor `id`.
pub(super) fn stored_expect(
    id: i64,
    expect: Option<&str>,
    keyword: Option<String>,
) -> Result<Expect> {
    Ok(match (expect, keyword) {
        (Some("status"), _) => Expect::Status,
        (Some("keyword"), Some(k)) => Expect::Keyword(k),
        (Some("no_keyword"), Some(k)) => Expect::NoKeyword(k),
        (Some(e @ ("keyword" | "no_keyword")), None) => {
            anyhow::bail!("HTTP monitor {id} has expect {e} without a keyword")
        }
        (Some(e), _) => anyhow::bail!(
            "HTTP monitor {id} has unknown expect {}",
            crate::text::printable(e, char::REPLACEMENT_CHARACTER)
        ),
        (None, _) => anyhow::bail!("HTTP monitor {id} has no expect"),
    })
}

/// The monitor a heartbeat token belongs to. None for a monitor of a
/// project being removed, which stops taking pings.
pub fn by_token(c: &Connection, token: &HeartbeatToken) -> Result<Option<i64>> {
    Ok(c.query_row(
        "SELECT id FROM monitors WHERE heartbeat_token=?1 AND project_id NOT IN (SELECT id FROM removed_projects)",
        [token.as_str()],
        |r| r.get(0),
    )
    .optional()?)
}

/// Records a heartbeat ping, a failure ping when `failed`. False when the
/// monitor is gone.
pub fn ping(c: &Connection, monitor: i64, at: Timestamp, failed: bool) -> Result<bool> {
    let outcome = if failed {
        Outcome::Down(Reason::Failed)
    } else {
        Outcome::Up
    };
    let found = record(c, monitor, at, outcome, None, None)?;
    if found {
        c.execute(
            "UPDATE monitors SET last_ping_at=?2,due_at=?2+(every_s+coalesce(grace_s,0))*1000 WHERE id=?1",
            params![monitor, at],
        )?;
    }
    Ok(found)
}

/// Opens an incident for each heartbeat that is not down and is past its
/// `due_at` at `at`, rolls the status days due, deletes expired history
/// within [`super::retention::BUDGET`], the expiry warnings 30 days past
/// their date, the domains no monitor names, the windows of listed
/// monitors with none left and the one-off windows 30 days past their end,
/// and sends the `monitor.down` of each incident whose hold ended by `at`.
/// A run that outlived its maximum runtime times out, a monitor with a slug
/// missed a check-in, and any other heartbeat is late.
pub fn sweep(c: &Connection, at: Timestamp) -> Result<()> {
    let late: Vec<(i64, Option<i64>, bool)> = c
        .prepare(
            "SELECT id,CASE WHEN run_started_at+coalesce(max_runtime_s,?2)*1000<?1 THEN coalesce(max_runtime_s,?2) END,
             slug IS NOT NULL FROM monitors WHERE kind='heartbeat' AND state<>'down' AND due_at<?1
             AND project_id NOT IN (SELECT id FROM removed_projects)",
        )?
        .query_map(params![at, super::checkin_store::default_max_runtime_s()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (monitor, timed_out, slug) in late {
        let reason = match (timed_out, slug) {
            (Some(secs), _) => Reason::TimedOut(secs.cast_unsigned() / 60),
            (None, true) => Reason::Missed,
            (None, false) => Reason::Late,
        };
        record(c, monitor, at, Outcome::Down(reason), None, None)?;
        c.execute(
            "UPDATE monitors SET due_at=NULL,run_id=NULL,run_started_at=NULL WHERE id=?1",
            [monitor],
        )?;
    }
    // A down monitor is not swept above, so a run left open while it is down
    // would block new runs and config until a matching end arrived.
    c.execute(
        "UPDATE monitors SET run_id=NULL,run_started_at=NULL WHERE state='down'
         AND run_started_at+coalesce(max_runtime_s,?2)*1000<?1",
        params![at, super::checkin_store::default_max_runtime_s()],
    )?;
    let held = roll(c, at)?;
    super::retention::prune(c, at, held, super::retention::BUDGET)?;
    super::cert_store::sweep(c, at)?;
    super::rdap_store::sweep(c)?;
    super::maintenance_store::sweep(c, at)?;
    super::hold::release(c, at)?;
    Ok(())
}

/// Rolls the status days due at `at` and returns the cutoff the deletes
/// of checks and incidents take. The sweep shares the writer's
/// transaction with ingest, so an error in the rollup is undone and
/// reported here, and the cutoff then keeps every row the rollup reads,
/// while late heartbeats, the other deletes and the ingest go on.
fn roll(c: &Connection, at: Timestamp) -> Result<i64> {
    c.execute_batch("SAVEPOINT rollup")?;
    match crate::status::rollup::roll(c, at, crate::status::rollup::BUDGET) {
        Ok(held) => {
            c.execute_batch("RELEASE rollup")?;
            Ok(held)
        }
        Err(e) => {
            c.execute_batch("ROLLBACK TO rollup; RELEASE rollup")?;
            crate::self_report::warn("monitor", format!("the status rollup failed: {e:#}"));
            Ok(i64::MIN)
        }
    }
}

/// The HTTP monitors due for a check at `now`, and the TCP and DNS
/// monitors with `tcp`, the longest waiting first. A monitor is due `every` after its
/// last check, or 10 s after it while it is `Failing`, and at once when it
/// was never checked. Each is its id only, as a check reads its row when it
/// starts.
pub fn due(c: &Connection, now: Timestamp, tcp: bool) -> Result<Vec<Due>> {
    let mut q = c.prepare_cached(
        "SELECT id FROM monitors WHERE (kind='http' OR (?3 AND kind IN ('tcp','dns'))) AND (last_check_at IS NULL
         OR last_check_at+CASE state WHEN 'failing' THEN ?2 ELSE every_s*1000 END<=?1)
        AND project_id NOT IN (SELECT id FROM removed_projects)
         ORDER BY coalesce(last_check_at,0),id",
    )?;
    let rows = q.query_map(params![now, CONFIRM_AFTER_MS, tcp], |r| {
        Ok(Due { id: r.get(0)? })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Stores the result of an HTTP, TCP or DNS check that started at `at`, and the
/// certificate of its answer, which `warns` judges for `monitor.expiring`.
/// False when the monitor is gone.
pub fn checked(
    c: &Connection,
    monitor: i64,
    at: Timestamp,
    checked: &Checked,
    warns: bool,
) -> Result<bool> {
    let kept = record(
        c,
        monitor,
        at,
        checked.outcome.clone(),
        checked.status,
        Some(checked.ms),
    )?;
    // A check without an answer says nothing of the certificate, so the
    // one stored stays. An HTTP check has an answer with its status, a TCP
    // check when its connection, and its handshake with TLS, was made.
    let answered = checked.status.is_some() || checked.outcome == Outcome::Up;
    if kept
        && answered
        && let Some(url) = &checked.url
        && super::cert_store::write(c, monitor, url, &checked.certificate)?
        && warns
    {
        super::cert_store::warn(c, monitor, at)?;
    }
    Ok(kept)
}

/// Stores one check row, moves the monitor to its next state and opens or
/// closes its incident with a notice. False when the monitor is gone, or
/// its project is being removed, so it stops acting at once.
pub(super) fn record(
    c: &Connection,
    monitor: i64,
    at: Timestamp,
    outcome: Outcome,
    status: Option<u16>,
    ms: Option<i64>,
) -> Result<bool> {
    let Some((state, project, name)) = c
        .query_row(
            "SELECT state,project_id,name FROM monitors WHERE id=?1 AND project_id NOT IN (SELECT id FROM removed_projects)",
            [monitor],
            |r| {
                Ok((
                    r.get::<_, State>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(false);
    };
    let reason = match &outcome {
        Outcome::Up => None,
        Outcome::Down(reason) => Some(reason.to_string()),
    };
    c.execute(
        "INSERT INTO checks(monitor_id,at,ok,status,ms,reason) VALUES (?1,?2,?3,?4,?5,?6)",
        params![monitor, at, reason.is_none(), status, ms, reason],
    )?;
    mark_rolled(c, monitor, at, at)?;
    let (next, change) = state.next(outcome);
    c.execute(
        "UPDATE monitors SET state=?2,last_check_at=?3,first_check_at=min(coalesce(first_check_at,?3),?3) WHERE id=?1",
        params![monitor, next, at],
    )?;
    let notices = match change {
        Some(Change::Opened(reason)) => Some(opened(c, monitor, &name, reason.to_string(), at)?),
        Some(Change::Resolved) => resolved(c, monitor, &name, at)?,
        None => None,
    };
    let Some(notices) = notices else {
        return Ok(true);
    };
    // The incident's times move the pages' `updated`, and stay in it after
    // the incident expires.
    crate::status::store::monitor_changed(c, monitor, at)?;
    for notice in notices {
        alert::store::notify(c, project, &notice, at)?;
    }
    Ok(true)
}

/// Opens an incident of `monitor` at `at` and returns its `monitor.down`,
/// or nothing when a maintenance window holds it.
fn opened(
    c: &Connection,
    monitor: i64,
    name: &str,
    reason: String,
    at: Timestamp,
) -> Result<Vec<Notice>> {
    let hold = super::hold::of(c, monitor, at)?;
    c.execute(
        "INSERT INTO incidents(monitor_id,started_at,reason,held_by,held_until) VALUES (?1,?2,?3,?4,?5)",
        params![monitor, at, reason, hold.map(|h| h.by), hold.map(|h| h.until)],
    )?;
    let incident = Incident {
        id: c.last_insert_rowid(),
        monitor,
        name: name.to_owned(),
        reason,
        released: None,
    };
    Ok(match hold {
        Some(_) => Vec::new(),
        None => vec![Notice::MonitorDown(incident)],
    })
}

/// Closes the open incident of `monitor` at `at` and returns its
/// `monitor.up`, or `None` when none is open. One closed while held sends
/// nothing, as nobody was told it was down. One whose hold ended before
/// the sweep sent its `monitor.down` sends that first.
fn resolved(
    c: &Connection,
    monitor: i64,
    name: &str,
    at: Timestamp,
) -> Result<Option<Vec<Notice>>> {
    let open = c
        .query_row(
            "SELECT id,reason,started_at,held_by,held_until FROM incidents WHERE monitor_id=?1 AND resolved_at IS NULL",
            [monitor],
            |r| {
                let incident = Incident {
                    id: r.get(0)?,
                    monitor,
                    name: name.to_owned(),
                    reason: r.get(1)?,
                    released: None,
                };
                Ok((incident, r.get::<_, Timestamp>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<Timestamp>>(4)?))
            },
        )
        .optional()?;
    let Some((incident, started, by, held_until)) = open else {
        return Ok(None);
    };
    mark_rolled(c, monitor, started, at)?;
    c.execute(
        "UPDATE incidents SET resolved_at=?2,held_until=NULL WHERE monitor_id=?1 AND resolved_at IS NULL",
        params![monitor, at],
    )?;
    Ok(Some(match held_until {
        Some(until) if at < until => Vec::new(),
        Some(_) => vec![
            super::hold::held_down(incident.clone(), by, started),
            Notice::MonitorUp(incident),
        ],
        None => vec![Notice::MonitorUp(incident)],
    }))
}

/// Marks each day from `from` to `to` that monitor `monitor` has rolled
/// already to roll again. A check lands in its day, and a resolved
/// incident changes every day it spans, so a day that a clock running
/// ahead rolled early is made again with what came after it.
fn mark_rolled(c: &Connection, monitor: i64, from: Timestamp, to: Timestamp) -> Result<()> {
    let day = crate::status::Day::of;
    c.execute(
        "INSERT OR IGNORE INTO status_reroll(monitor_id,day)
         SELECT monitor_id, day FROM status_daily WHERE monitor_id=?1 AND day BETWEEN ?2 AND ?3",
        params![monitor, day(from).0, day(to).0],
    )?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct Listed {
    pub id: i64,
    pub project: String,
    pub name: String,
    /// The URL of an HTTP monitor, the ping path of a heartbeat,
    /// `host:port` of a TCP monitor, or `check-in <slug>` for a monitor
    /// made by check-ins.
    pub target: String,
    /// The slug that check-ins for this monitor carry.
    pub slug: Option<String>,
    /// `cli` for a monitor made by `davy monitor add`, `sdk` for one made by
    /// check-ins.
    pub source: String,
    pub config_changes: i64,
    /// What a heartbeat expects, `every 1h` or `cron 0 * * * *, UTC`.
    pub schedule: Option<String>,
    pub state: State,
    pub last_check_at: Option<Timestamp>,
    /// When the open incident started.
    pub open_since: Option<Timestamp>,
    /// What an HTTP monitor sends. None for every other kind.
    #[serde(flatten)]
    pub request: Option<Request>,
    /// The domain the monitor names and its registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<super::domain_store::ListedDomain>,
}

/// What an HTTP monitor sends, as a listing shows it: the header names and
/// the size of the body, never a value.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "UptimeRequest"))]
#[serde(untagged)]
pub enum Request {
    Sends {
        #[cfg_attr(test, ts(type = "string"))]
        method: &'static str,
        headers: Vec<String>,
        body_bytes: Option<usize>,
        /// The expected statuses, such as `200-299,301`. None counts every
        /// status below 400 as up.
        statuses: Option<String>,
        /// Which redirects the check follows, as the checker picks its
        /// client: `all`, `same_origin` or `none`.
        redirects: super::http::Redirects,
    },
    /// The row holds what Davy cannot read as a request, with the error
    /// of the read, which names a header by name and never holds a value.
    Unreadable { unreadable: String },
}

impl Request {
    /// What monitor `id`'s columns `raw` send, or why they cannot be read.
    pub(super) fn of(id: i64, raw: &super::http_store::Raw) -> Self {
        match raw.target(id) {
            Ok(t) => Self::Sends {
                method: t.method().as_str(),
                headers: t.headers().names().map(str::to_owned).collect(),
                body_bytes: t.body().map(super::http::Body::size),
                statuses: t.statuses().map(ToString::to_string),
                redirects: t.follows(),
            },
            Err(e) => Self::Unreadable {
                unreadable: format!("{e:#}"),
            },
        }
    }
}

/// Every monitor, oldest first.
pub fn list(c: &Connection) -> Result<Vec<Listed>> {
    listed(c, None)
}

/// Monitor `id` as [`list`] shows it.
pub fn one(c: &Connection, id: i64) -> Result<Option<Listed>> {
    Ok(listed(c, Some(id))?.pop())
}

fn listed(c: &Connection, id: Option<i64>) -> Result<Vec<Listed>> {
    let mut q = c.prepare(&format!(
        "SELECT m.id,p.slug,m.name,coalesce(m.url,'/api/heartbeat/'||m.heartbeat_token,{tcp},{dns},'check-in '||m.slug),m.state,m.last_check_at,
         (SELECT started_at FROM incidents i WHERE i.monitor_id=m.id AND i.resolved_at IS NULL),
         m.slug,m.source,m.kind,m.every_s,m.months,m.cron,m.zone,m.config_changes,
         m.url,m.method,m.headers,m.body,m.expect,m.keyword,m.statuses,m.redirects,m.timeout_s,
         m.domain,m.domain_expiry_s,d.state,d.expires_at,d.error
         FROM monitors m JOIN projects p ON p.id=m.project_id LEFT JOIN rdap_domains d ON d.name=m.domain
         WHERE ?1 IS NULL OR m.id=?1 ORDER BY m.id",
        tcp = super::tcp_store::TARGET_SQL,
        dns = super::dns_store::TARGET_SQL,
    ))?;
    let rows = q.query_map([id], |r| {
        let (id, kind) = (r.get(0)?, r.get::<_, String>(9)?);
        let request = (kind == "http").then(|| Request::of(id, &super::http_store::Raw::at(r, 15)));
        let schedule = (kind == "heartbeat").then(|| {
            super::checkin_store::schedule_at(r, 10)
                .map_or_else(|_| "invalid stored schedule".to_owned(), |s| s.to_string())
        });
        Ok(Listed {
            id,
            project: r.get(1)?,
            name: r.get(2)?,
            target: r.get(3)?,
            slug: r.get(7)?,
            source: r.get(8)?,
            config_changes: r.get(14)?,
            schedule,
            state: r.get(4)?,
            last_check_at: r.get(5)?,
            open_since: r.get(6)?,
            request,
            domain: super::domain_store::listed_at(r, 24)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Deletes a monitor with its checks, incidents and certificate warnings.
/// False when there is none.
pub fn remove(c: &Connection, id: i64) -> Result<bool> {
    let project: Option<i64> = c
        .query_row("SELECT project_id FROM monitors WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(project) = project else {
        return Ok(false);
    };
    super::cert_store::forget(c, project, id)?;
    Ok(c.execute("DELETE FROM monitors WHERE id=?1", [id])? == 1)
}

impl ToSql for State {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for State {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let s = value.as_str()?;
        [Self::Pending, Self::Up, Self::Failing, Self::Down]
            .into_iter()
            .find(|state| state.as_str() == s)
            .ok_or_else(|| FromSqlError::Other(format!("unknown monitor state {s:?}").into()))
    }
}
