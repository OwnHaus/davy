//! A monitor as the `monitors` MCP tool shows it: its target without a
//! credential, the fields of its kind, its last check, its open incident,
//! its certificate and domain, and the windows that cover it ("MCP tools"
//! of "More kinds of uptime checks" in `docs/design.md`). Never a header
//! value, a body, a heartbeat token, a query string or a login: the
//! headers and body are read only to name and count them.

use super::http_store::{Raw, ReadError};
use super::maintenance::Scope;
use super::maintenance_list;
use super::{
    State, Target, cert, checkin_store, dns_store, domain_store, expiry, store, tcp_store,
};
use crate::alert::days_left;
use crate::event::Timestamp;
use crate::time::rfc3339_ms;
use anyhow::Result;
use rusqlite::types::FromSql;
use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use serde::Serialize;
use std::collections::HashMap;
use std::time::Duration;

/// `url` without its login, query and fragment, as the web UI and the
/// `monitors` tool show it.
#[must_use]
pub fn shown_url(url: &str) -> Option<String> {
    let mut u = url::Url::parse(url).ok()?;
    u.set_username("").ok()?;
    u.set_password(None).ok()?;
    u.set_query(None);
    u.set_fragment(None);
    Some(u.into())
}

/// The most checks one monitor shows.
pub const MAX_CHECKS: usize = 100;

/// The most monitors one read shows.
pub const MAX_LIMIT: usize = 200;

/// Which monitors to show, and how many of their newest checks.
#[derive(Clone, Copy, Debug)]
pub struct Pick {
    /// A project's id, or every project.
    pub project: Option<i64>,
    /// A monitor's id, or every monitor.
    pub monitor: Option<i64>,
    /// How many of each monitor's newest checks, `None` for none.
    pub checks: Option<usize>,
    /// Only monitors of a higher id, to read the next page.
    pub after: Option<i64>,
    /// The most monitors to show.
    pub limit: usize,
}

impl Default for Pick {
    fn default() -> Self {
        Self {
            project: None,
            monitor: None,
            checks: None,
            after: None,
            limit: MAX_LIMIT,
        }
    }
}

/// What [`read`] reads in one transaction: the monitors `Pick` names and
/// every window.
#[derive(Debug)]
pub struct Read {
    pub monitors: Vec<Shown>,
    /// Monitors of a higher id than the last one shown are left.
    pub more: bool,
    pub windows: Vec<maintenance_list::Listed>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "UptimeMonitor"))]
pub struct Shown {
    pub id: i64,
    pub project: String,
    #[serde(skip)]
    pub project_id: i64,
    /// The first column of its row that cannot be read.
    #[serde(skip)]
    pub unreadable: Option<&'static str>,
    /// `None`, as each field a row holds, when its column cannot be read.
    pub name: Option<String>,
    /// `http`, `heartbeat`, `tcp` or `dns`.
    #[cfg_attr(test, ts(type = r#""http" | "heartbeat" | "tcp" | "dns" | null"#))]
    pub kind: Option<&'static str>,
    pub state: Option<State>,
    /// The URL of an HTTP monitor without login, query and fragment,
    /// `host:port` of a TCP monitor, `name TYPE` of a DNS monitor, and
    /// `None` for a heartbeat, whose ping URL is its credential, and for
    /// a row that cannot be read.
    pub target: Option<String>,
    #[serde(flatten)]
    pub parts: Parts,
    pub every_s: Option<i64>,
    pub timeout_s: Option<i64>,
    pub last_check: Option<Check>,
    pub incident: Option<Incident>,
    pub certificate: Option<Certificate>,
    pub domain: Option<Domain>,
    /// The ids of the windows that cover it, which the answer lists.
    pub windows: Vec<i64>,
    /// The newest checks, newest first, when the pick asked for them.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub checks: Option<Vec<Check>>,
}

/// The fields of a monitor's kind. No key is a key of [`Shown`], as the
/// fields share one object.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "UptimeParts"))]
#[serde(untagged)]
pub enum Parts {
    /// What an HTTP monitor sends: header names and the body's size.
    Http(store::Request),
    Heartbeat {
        schedule: String,
        /// The slug its check-ins carry, `None` for a ping URL only.
        slug: Option<String>,
    },
    Tcp {
        host: String,
        port: u16,
        tls: bool,
    },
    Dns {
        dns_name: String,
        #[serde(rename = "type")]
        record: &'static str,
        expect: Vec<String>,
        resolver: Option<String>,
    },
    /// The row holds what Davy cannot read as its kind. The text names a
    /// column and never holds a value.
    Unreadable {
        unreadable: String,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "UptimeCheck"))]
pub struct Check {
    pub at: String,
    pub ok: bool,
    pub status: Option<i64>,
    pub ms: Option<i64>,
    pub reason: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "UptimeIncident"))]
pub struct Incident {
    pub id: i64,
    pub started_at: String,
    pub reason: Option<String>,
    /// The window that holds or held its alert.
    pub held_by: Option<i64>,
    /// When its held `monitor.down` goes out, `None` once the hold ended
    /// or was released and the alert went out.
    pub held_until: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "UptimeCertificate"))]
pub struct Certificate {
    /// The `host:port` that served it.
    pub host: Option<String>,
    pub expires_at: Option<String>,
    pub days_left: Option<i64>,
    /// `None` while its warning is off.
    pub warns_at: Option<String>,
    /// Its `notAfter` is 9999-12-31, past the last time Davy writes, so
    /// its dates are `None`.
    pub never_expires: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "UptimeDomain"))]
pub struct Domain {
    pub name: String,
    /// `pending`, `ok`, `no_data` or `failed`.
    #[cfg_attr(test, ts(type = r#""pending" | "ok" | "no_data" | "failed""#))]
    pub state: &'static str,
    pub expires_at: Option<String>,
    pub days_left: Option<i64>,
    /// `None` while its warning is off or its expiry is unknown.
    pub warns_at: Option<String>,
    /// Davy's text for a failed lookup, or for a `404` under `no_data`.
    pub error: Option<String>,
}

/// The monitors `pick` names, lowest id first, and every window, at `now`,
/// in one read transaction so both are of one moment. A project being
/// removed is left out with its windows.
pub fn read(c: &Transaction<'_>, pick: Pick, now: Timestamp) -> Result<Read> {
    let windows = windows(c, now)?;
    let covers = Covers::of(&windows);
    let mut monitors = rows(c, pick, now)?;
    let more = monitors.len() > pick.limit;
    monitors.truncate(pick.limit);
    for m in &mut monitors {
        if let Some(n) = pick.checks {
            m.checks = Some(checks(c, m.id, n.min(MAX_CHECKS))?);
        }
        let read = match m.kind {
            Some("tcp") => tcp(tcp_store::read(c, m.id))?,
            Some("dns") => dns(dns_store::read(c, m.id))?,
            _ => None,
        };
        if let Some((target, parts)) = read {
            (m.target, m.parts) = (target, parts);
        }
        if let Some(column) = m.unreadable {
            m.parts = Parts::unreadable(format!(
                "monitor {}: the column {column} holds no valid value",
                m.id
            ));
        }
        if matches!(m.parts, Parts::Unreadable { .. }) {
            m.target = None;
        }
        m.windows = covers.of_monitor(&windows, m);
    }
    Ok(Read {
        monitors,
        more,
        windows,
    })
}

/// Every window at `now`, as [`read`] lists them: a window of a project
/// being removed is left out.
pub fn windows(c: &Transaction<'_>, now: Timestamp) -> Result<Vec<maintenance_list::Listed>> {
    let removed: Vec<i64> = c
        .prepare("SELECT id FROM removed_projects")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut windows = maintenance_list::list(c, now)?;
    windows.retain(|l| {
        !l.shown
            .as_ref()
            .is_some_and(|s| matches!(s.window.scope, Scope::Project(p) if removed.contains(&p)))
    });
    Ok(windows)
}

/// The id of the project `slug`, `None` when there is none or it is being
/// removed.
pub fn project(c: &Connection, slug: &str) -> Result<Option<i64>> {
    Ok(c.query_row(
        "SELECT id FROM projects WHERE slug=?1 AND id NOT IN (SELECT id FROM removed_projects)",
        [slug],
        |r| r.get(0),
    )
    .optional()?)
}

const COLUMNS: &str = "SELECT m.id,p.slug,p.id,m.name,m.kind,m.state,m.every_s,m.timeout_s,
    m.slug,m.every_s,m.months,m.cron,m.zone,
    m.url,m.method,m.headers,m.body,m.expect,m.keyword,m.statuses,m.redirects,m.timeout_s,
    m.domain,m.domain_expiry_s,d.state,d.expires_at,d.error,
    m.tls_expiry_s,m.tls_host,m.tls_valid_from,m.tls_not_after,
    i.id,i.started_at,i.reason,i.held_by,i.held_until,
    k.at,k.ok,k.status,k.ms,k.reason
    FROM monitors m JOIN projects p ON p.id=m.project_id
    LEFT JOIN rdap_domains d ON d.name=m.domain
    LEFT JOIN incidents i ON i.id=(SELECT max(id) FROM incidents WHERE monitor_id=m.id AND resolved_at IS NULL)
    LEFT JOIN checks k ON k.rowid=(SELECT rowid FROM checks WHERE monitor_id=m.id ORDER BY at DESC LIMIT 1)
    WHERE m.project_id NOT IN (SELECT id FROM removed_projects)
    AND (?1 IS NULL OR m.project_id=?1) AND (?2 IS NULL OR m.id=?2) AND (?3 IS NULL OR m.id>?3)
    ORDER BY m.id LIMIT ?4";

/// The rows `pick` names, one more than its limit to tell whether more
/// are left.
fn rows(c: &Connection, pick: Pick, now: Timestamp) -> Result<Vec<Shown>> {
    let limit = i64::try_from(pick.limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut q = c.prepare(COLUMNS)?;
    let rows = q.query_map(
        rusqlite::params![pick.project, pick.monitor, pick.after, limit],
        |r| row(r, now),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The cells of one row, each read on its own, so one that cannot be read
/// leaves the others shown. The first names its column in
/// [`Parts::Unreadable`].
struct Cells<'a, 'r> {
    r: &'a Row<'r>,
    bad: Option<&'static str>,
}

impl Cells<'_, '_> {
    fn get<T: FromSql>(&mut self, i: usize, column: &'static str) -> Option<T> {
        let read = self.r.get(i);
        if read.is_err() {
            self.bad.get_or_insert(column);
        }
        read.ok()
    }

    /// A cell that may be NULL.
    fn null<T: FromSql>(&mut self, i: usize, column: &'static str) -> Option<T> {
        self.get::<Option<T>>(i, column).flatten()
    }
}

fn row(r: &Row<'_>, now: Timestamp) -> rusqlite::Result<Shown> {
    let id: i64 = r.get(0)?;
    let mut cells = Cells { r, bad: None };
    let kind = cells
        .get::<String>(4, "kind")
        .and_then(|k| KINDS.into_iter().find(|known| *known == k));
    if kind.is_none() {
        cells.bad.get_or_insert("kind");
    }
    let (target, parts) = match kind {
        Some("http") => (
            cells
                .null::<String>(13, "url")
                .as_deref()
                .and_then(shown_url),
            http(id, &Raw::at(r, 13)),
        ),
        Some("heartbeat") => (
            None,
            Parts::Heartbeat {
                schedule: checkin_store::schedule_at(r, 9)
                    .map_or_else(|_| "invalid stored schedule".to_owned(), |s| s.to_string()),
                slug: cells.null(8, "slug"),
            },
        ),
        // A TCP or DNS monitor is read after the row, by its store's own
        // reader.
        _ => (
            None,
            Parts::unreadable(format!(
                "monitor {id}: the column kind holds no valid value"
            )),
        ),
    };
    let mut shown = Shown {
        id,
        project: r.get(1)?,
        project_id: r.get(2)?,
        unreadable: None,
        name: cells.get(3, "name"),
        kind,
        state: cells.get(5, "state"),
        target,
        parts,
        every_s: cells.null(6, "every_s"),
        timeout_s: cells.null(7, "timeout_s"),
        last_check: last_check(r, 36)?,
        incident: incident(&mut cells, 31, now),
        certificate: certificate(&mut cells, 27, now),
        domain: domain(&mut cells, 22, now),
        windows: Vec::new(),
        checks: None,
    };
    shown.unreadable = cells.bad;
    Ok(shown)
}

const KINDS: [&str; 4] = ["http", "heartbeat", "tcp", "dns"];

impl Parts {
    fn unreadable(why: String) -> Self {
        Self::Unreadable { unreadable: why }
    }
}

/// What HTTP monitor `id` sends, or the first of `raw`'s columns that
/// cannot be read. Store errors can quote a value, so none is shown.
fn http(id: i64, raw: &Raw) -> Parts {
    let request = store::Request::of(id, raw);
    if !matches!(request, store::Request::Unreadable { .. }) {
        return Parts::Http(request);
    }
    let failed = [
        ("url", raw.url(id).is_err()),
        ("method", raw.method(id).is_err()),
        ("headers", raw.headers(id).is_err()),
        ("body", raw.body(id).is_err()),
        ("expect", raw.expect(id).is_err()),
        ("statuses", raw.statuses(id).is_err()),
        ("redirects", raw.redirects(id).is_err()),
        ("timeout_s", raw.timeout(id).is_err()),
    ]
    .into_iter()
    .find_map(|(column, failed)| failed.then_some(column));
    Parts::unreadable(match failed {
        Some(column) => format!("HTTP monitor {id}: the column {column} holds no valid value"),
        None => format!(
            "HTTP monitor {id}: the columns method, headers, body and keyword form no request Davy sends"
        ),
    })
}

/// The target and parts of a TCP monitor from its store's read, `None`
/// when the row is no longer one.
fn tcp(read: Result<Option<Target>, ReadError>) -> Result<Option<(Option<String>, Parts)>> {
    Ok(match read {
        Ok(Some(Target::Tcp {
            host, port, tls, ..
        })) => Some((
            Some(tcp_store::written(&host, port)),
            Parts::Tcp {
                host: host.to_string(),
                port,
                tls,
            },
        )),
        Ok(_) => None,
        Err(ReadError::Unreadable(e)) => Some((None, Parts::unreadable(format!("{e:#}")))),
        Err(ReadError::Database(e)) => return Err(e),
    })
}

/// The target and parts of a DNS monitor from its store's read, `None`
/// when the row is no longer one.
fn dns(read: Result<Option<Target>, ReadError>) -> Result<Option<(Option<String>, Parts)>> {
    Ok(match read {
        Ok(Some(Target::Dns {
            name,
            record,
            expect,
            resolver,
            ..
        })) => Some((
            Some(dns_store::written(&name, record)),
            Parts::Dns {
                dns_name: name.as_str().to_owned(),
                record: record.as_str(),
                expect: expect.iter().map(ToString::to_string).collect(),
                resolver: resolver.map(|r| r.to_string()),
            },
        )),
        Ok(_) => None,
        Err(ReadError::Unreadable(e)) => Some((None, Parts::unreadable(format!("{e:#}")))),
        Err(ReadError::Database(e)) => return Err(e),
    })
}

/// The `n` newest checks of monitor `id`, newest first.
fn checks(c: &Connection, id: i64, n: usize) -> Result<Vec<Check>> {
    let mut q = c.prepare_cached(
        "SELECT at,ok,status,ms,reason FROM checks WHERE monitor_id=?1 ORDER BY at DESC LIMIT ?2",
    )?;
    let rows = q.query_map(
        rusqlite::params![id, i64::try_from(n).unwrap_or(i64::MAX)],
        |r| {
            Ok(Check {
                at: rfc3339_ms(r.get(0)?),
                ok: r.get(1)?,
                status: r.get(2)?,
                ms: r.get(3)?,
                reason: r.get(4)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The newest check from column `at`: `at`, `ok`, `status`, `ms` and
/// `reason`, `None` before the first. Read as strictly as [`checks`].
fn last_check(r: &Row<'_>, at: usize) -> rusqlite::Result<Option<Check>> {
    let Some(when) = r.get::<_, Option<Timestamp>>(at)? else {
        return Ok(None);
    };
    Ok(Some(Check {
        at: rfc3339_ms(when),
        ok: r.get(at + 1)?,
        status: r.get(at + 2)?,
        ms: r.get(at + 3)?,
        reason: r.get(at + 4)?,
    }))
}

/// The open incident from column `at`: `id`, `started_at`, `reason`,
/// `held_by` and `held_until`. A hold that ended at `now` or before, or
/// was released, has no `held_until` and keeps `held_by`.
fn incident(cells: &mut Cells<'_, '_>, at: usize, now: Timestamp) -> Option<Incident> {
    let id = cells.null(at, "incidents.id")?;
    Some(Incident {
        id,
        started_at: rfc3339_ms(cells.get(at + 1, "incidents.started_at")?),
        reason: cells.null(at + 2, "incidents.reason"),
        held_by: cells.null(at + 3, "incidents.held_by"),
        held_until: cells
            .null::<Timestamp>(at + 4, "incidents.held_until")
            .filter(|until| *until > now)
            .map(rfc3339_ms),
    })
}

/// The certificate from column `at`: `tls_expiry_s`, `tls_host`,
/// `tls_valid_from` and `tls_not_after`. `None` until a check stored one.
/// It warns, as the checker does, only with a threshold of 0 or more and
/// a start.
fn certificate(cells: &mut Cells<'_, '_>, at: usize, now: Timestamp) -> Option<Certificate> {
    let secs: Option<i64> = cells.null(at, "tls_expiry_s");
    let host = cells.null(at + 1, "tls_host");
    let from: Option<Timestamp> = cells.null(at + 2, "tls_valid_from");
    let to: Timestamp = cells.null(at + 3, "tls_not_after")?;
    if to == cert::NO_EXPIRY {
        return Some(Certificate {
            host,
            expires_at: None,
            days_left: None,
            warns_at: None,
            never_expires: true,
        });
    }
    let threshold = secs.and_then(|s| u64::try_from(s).ok().map(Duration::from_secs));
    Some(Certificate {
        host,
        expires_at: Some(rfc3339_ms(to)),
        days_left: Some(days_left(to, now)),
        warns_at: threshold
            .zip(from)
            .map(|(t, from)| rfc3339_ms(expiry::warns_at((from, to), t))),
        never_expires: false,
    })
}

/// The domain from column `at`, as [`domain_store::listed_at`] reads it.
/// It warns, as the checker does, only with a threshold above 0.
fn domain(cells: &mut Cells<'_, '_>, at: usize, now: Timestamp) -> Option<Domain> {
    let readable = cells.get::<Option<String>>(at, "domain").is_some()
        && cells
            .get::<Option<i64>>(at + 1, "domain_expiry_s")
            .is_some()
        && cells
            .get::<Option<String>>(at + 2, "rdap_domains.state")
            .is_some()
        && cells
            .get::<Option<Timestamp>>(at + 3, "rdap_domains.expires_at")
            .is_some()
        && cells
            .get::<Option<String>>(at + 4, "rdap_domains.error")
            .is_some();
    if !readable {
        return None;
    }
    let d = domain_store::listed_at(cells.r, at).ok()??;
    let threshold = d
        .expiry_s
        .filter(|s| *s > 0)
        .map(|s| Duration::from_secs(s.cast_unsigned()));
    Some(Domain {
        name: d.name,
        state: d.state,
        expires_at: d.expires_at.map(rfc3339_ms),
        days_left: d.expires_at.map(|e| days_left(e, now)),
        warns_at: d
            .expires_at
            .zip(threshold)
            .map(|(e, t)| rfc3339_ms(expiry::domain_warns_at(e, t))),
        error: d.error,
    })
}

/// The windows of a read by the project and the monitors they cover,
/// indexed once so each monitor finds its own without a pass over all.
/// A window that cannot be read covers nothing.
struct Covers {
    projects: HashMap<i64, Vec<usize>>,
    monitors: HashMap<i64, Vec<usize>>,
}

impl Covers {
    fn of(windows: &[maintenance_list::Listed]) -> Self {
        let mut covers = Self {
            projects: HashMap::new(),
            monitors: HashMap::new(),
        };
        for (at, l) in windows.iter().enumerate() {
            match l.shown.as_ref().map(|s| &s.window.scope) {
                Some(Scope::Project(p)) => covers.projects.entry(*p).or_default().push(at),
                Some(Scope::Monitors(ids)) => {
                    for id in ids {
                        covers.monitors.entry(*id).or_default().push(at);
                    }
                }
                None => {}
            }
        }
        covers
    }

    /// The ids of the windows that cover monitor `m`, through its project
    /// or by its id, in the order of `windows`. Each is there once, as a
    /// window covers a project or lists each monitor once.
    fn of_monitor(&self, windows: &[maintenance_list::Listed], m: &Shown) -> Vec<i64> {
        let mut at: Vec<usize> = [self.projects.get(&m.project_id), self.monitors.get(&m.id)]
            .into_iter()
            .flatten()
            .flatten()
            .copied()
            .collect();
        at.sort_unstable();
        at.into_iter()
            .filter_map(|i| windows.get(i).map(|l| l.id))
            .collect()
    }
}
