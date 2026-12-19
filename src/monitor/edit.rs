//! Changes to a stored monitor that keep its ID, checks, incidents and
//! heartbeat token. The rules are in `docs/design.md`, "Editing a monitor".

use super::{
    CheckUrl, Expect, NewMonitor, Target,
    checkin::MonitorSlug,
    dns::RecordType,
    dns_store,
    http::{Body, Headers, HttpTarget, Method, Statuses},
    http_store,
    name::{DnsName, DomainName, Host},
    store::{self, Added},
    tcp_store,
};
use crate::{
    alert::{self, Incident, Notice},
    event::Timestamp,
};
use anyhow::{Context as _, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::{net::SocketAddr, time::Duration};

/// What `davy monitor edit` changes. `None` keeps what is stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Edit {
    /// Moves the monitor, with its checks and incidents, to this project.
    pub project: Option<i64>,
    pub name: Option<String>,
    pub every: Option<Duration>,
    pub url: Option<CheckUrl>,
    pub expect: Option<Expect>,
    pub timeout: Option<Duration>,
    pub method: Option<Method>,
    /// Replaces the whole list, as a merge with values nobody can read
    /// would leave unclear which ones are sent. Empty clears it.
    pub headers: Option<Headers>,
    /// `Some(None)` removes the body.
    pub body: Option<Option<Body>>,
    /// `Some(None)` counts every status below 400 as up again.
    pub statuses: Option<Option<Statuses>>,
    pub redirects: Option<bool>,
    /// How long before `notAfter` the certificate warns, `Some(None)` for
    /// off.
    pub tls_expiry: Option<Option<Duration>>,
    pub grace: Option<Duration>,
    /// `Some(None)` removes the slug.
    pub slug: Option<Option<MonitorSlug>>,
    /// The host and port a TCP check connects to.
    pub tcp: Option<(Host, u16)>,
    /// Whether a TCP check makes a TLS handshake.
    pub tls: Option<bool>,
    /// The name a DNS check asks for.
    pub dns: Option<DnsName>,
    /// The record type a DNS check asks for.
    pub record: Option<RecordType>,
    /// The expected values of a DNS check as written, read against the
    /// type the edit leaves. Empty clears them.
    pub dns_expect: Option<Vec<String>>,
    /// `Some(None)` asks the first nameserver of `/etc/resolv.conf` again.
    pub resolver: Option<Option<SocketAddr>>,
    /// The domain whose registration the monitor watches, `Some(None)` for
    /// none.
    pub domain: Option<Option<DomainName>>,
    /// How long before the domain's registration ends it warns,
    /// `Some(None)` for off.
    pub domain_expiry: Option<Option<Duration>>,
}

impl Edit {
    /// Whether the edit changes what only an HTTP check has: its URL,
    /// request or keyword.
    fn changes_request(&self) -> bool {
        self.url.is_some()
            || self.expect.is_some()
            || self.method.is_some()
            || self.headers.is_some()
            || self.body.is_some()
            || self.statuses.is_some()
            || self.redirects.is_some()
    }

    fn changes_http(&self) -> bool {
        self.changes_request() || self.timeout.is_some() || self.tls_expiry.is_some()
    }

    fn changes_heartbeat(&self) -> bool {
        self.grace.is_some() || self.slug.is_some()
    }

    fn changes_tcp(&self) -> bool {
        self.tcp.is_some() || self.tls.is_some()
    }

    fn changes_dns(&self) -> bool {
        self.dns.is_some()
            || self.record.is_some()
            || self.dns_expect.is_some()
            || self.resolver.is_some()
    }

    fn changes_domain(&self) -> bool {
        self.domain.is_some() || self.domain_expiry.is_some()
    }
}

/// A monitor as stored before the edit.
struct Stored {
    project: i64,
    /// Made by check-ins.
    sdk: bool,
    name: String,
    every: Duration,
    kind: Kind,
    token: Option<String>,
}

/// The kind of a stored monitor. An HTTP check's columns stay as stored,
/// so an edit parses only those it keeps.
enum Kind {
    Http(http_store::Raw),
    Tcp(tcp::Raw),
    Dns(dns::Raw),
    Heartbeat {
        grace: Duration,
        slug: Option<MonitorSlug>,
    },
}

impl Stored {
    fn slug(&self) -> Option<&MonitorSlug> {
        match &self.kind {
            Kind::Heartbeat { slug, .. } => slug.as_ref(),
            Kind::Http(_) | Kind::Tcp(_) | Kind::Dns(_) => None,
        }
    }

    /// Whether the monitor is a TCP check with TLS, `None` when its tls
    /// column holds a value of the wrong type.
    fn tls(&self) -> Option<bool> {
        match &self.kind {
            Kind::Tcp(raw) => raw.tls(),
            Kind::Heartbeat { .. } | Kind::Http(_) | Kind::Dns(_) => Some(false),
        }
    }
}

/// What [`edit`] did.
#[derive(Debug, PartialEq, Eq)]
pub struct Edited {
    /// What [`store::add`] returns for the monitor.
    pub monitor: Added,
    /// The names of the stored headers that a replacing list left out, so
    /// the edit can say they are no longer sent.
    pub dropped: Vec<String>,
}

/// Applies `e` to monitor `id` in place. Call it in a transaction: a move
/// can queue a notice.
pub fn edit(c: &Connection, id: i64, e: &Edit, now: Timestamp) -> Result<Edited> {
    let Some(old) = read(c, id)? else {
        bail!("no monitor {id}");
    };
    if old.sdk {
        let monitor = rename(c, id, &old, e)?;
        return Ok(Edited {
            monitor,
            dropped: Vec::new(),
        });
    }
    let (m, dropped) = merged(id, &old, e)?;
    let m = domain::merged(c, id, m, e)?;
    if let Some(Some(_)) = &e.slug {
        let pages = crate::status::store::pages_of_monitor(c, id)?;
        if !pages.is_empty() {
            bail!(
                "monitor {id} is a component of the status pages {}, and a monitor with a slug \
                 takes check-ins from anyone who holds its project's DSN. Remove the components \
                 first",
                pages.join(", ")
            );
        }
    }
    let project = e.project.unwrap_or(old.project);
    if let Target::Heartbeat {
        slug: Some(slug), ..
    } = &m.target
        && (project != old.project || old.slug() != Some(slug))
    {
        store::slug_free(c, project, slug.as_str())?;
    }
    // The warnings sent for the old certificate say nothing of the new
    // one, and the new project's channels have not heard them.
    let fresh = new_certificate(c, id, &m.target)?;
    if fresh || project != old.project {
        super::cert_store::forget(c, old.project, id)?;
    }
    write(c, id, project, &m, fresh)?;
    super::domain_store::write(c, id, m.expiry.as_ref(), now)?;
    // Turning TLS on starts the warning of a new TCP monitor with TLS, and
    // turning it off clears it.
    if e.tls_expiry.is_some() || e.tls.is_some_and(|tls| Some(tls) != old.tls()) {
        let tls = m.expiry.as_ref().and_then(super::expiry::Expiry::tls);
        c.execute(
            "UPDATE monitors SET tls_expiry_s=?2 WHERE id=?1",
            params![id, tls.map(|d| d.as_secs().cast_signed())],
        )?;
    }
    if m.every != old.every {
        // The interval in force from now, for the status rollup.
        c.execute(
            "INSERT OR REPLACE INTO monitor_every(monitor_id,since,every_s) VALUES(?1,?2,?3)",
            rusqlite::params![id, now, m.every.as_secs().cast_signed()],
        )?;
    }
    if project != old.project {
        carry_incident(c, id, (old.project, project), &m.name, now)?;
        super::hold::moved_monitor(c, id, now)?;
    }
    Ok(Edited {
        monitor: Added {
            id,
            target: listed(id, old.token, &m.target)?,
        },
        dropped,
    })
}

/// What `davy monitor list` shows as the target of monitor `id`.
fn listed(id: i64, token: Option<String>, target: &Target) -> Result<String> {
    Ok(match target {
        Target::Http(http) => http.url().as_str().to_owned(),
        Target::Tcp { host, port, .. } => tcp_store::written(host, *port),
        Target::Dns { name, record, .. } => dns_store::written(name, *record),
        Target::Heartbeat { .. } => {
            let token = token.with_context(|| format!("heartbeat {id} has no token"))?;
            format!("/api/heartbeat/{token}")
        }
    })
}

/// Whether `target` reads its certificate from another place than monitor
/// `id`'s row does now: another URL, another host and port, or none.
fn new_certificate(c: &Connection, id: i64, target: &Target) -> Result<bool> {
    let now = match target {
        Target::Http(http) => Some(http.url().as_str().to_owned()),
        Target::Tcp {
            host,
            port,
            tls: true,
            ..
        } => Some(tcp_store::written(host, *port)),
        Target::Tcp { .. } | Target::Dns { .. } | Target::Heartbeat { .. } => None,
    };
    let sql = format!(
        "SELECT coalesce(url,iif(tls=1,{},NULL)) IS NOT ?2 FROM monitors WHERE id=?1",
        tcp_store::TARGET_SQL
    );
    Ok(c.query_row(&sql, params![id, now], |r| r.get(0))?)
}

/// The stored monitor with `e` applied, held to the limits of `add`, and
/// the names of the stored headers a replacing list leaves out.
fn merged(id: i64, old: &Stored, e: &Edit) -> Result<(NewMonitor, Vec<String>)> {
    let mut dropped = Vec::new();
    let target = match &old.kind {
        Kind::Http(raw) => {
            if e.changes_heartbeat() {
                bail!(
                    "monitor {id} is an HTTP check, so it has no grace period or slug. \
                     A monitor keeps its kind: add a heartbeat and remove this one"
                );
            }
            refuse_new_kinds(id, "an HTTP check", e)?;
            let (target, names) = merged_http(id, raw, e)?;
            dropped = names;
            Target::Http(target)
        }
        Kind::Tcp(raw) => tcp::merged(id, raw, e)?,
        Kind::Dns(raw) => dns::merged(id, raw, e)?,
        Kind::Heartbeat { grace, slug } => {
            if e.tls_expiry.is_some() {
                bail!(
                    "monitor {id} is a heartbeat, which reads no certificate, so it takes no --tls-expiry"
                );
            }
            refuse_new_kinds(id, "a heartbeat", e)?;
            if e.changes_http() {
                bail!(
                    "monitor {id} is a heartbeat, so it has no URL, request, keyword or timeout. \
                     A monitor keeps its kind: add an HTTP check and remove this one"
                );
            }
            Target::Heartbeat {
                grace: e.grace.unwrap_or(*grace),
                slug: e.slug.clone().unwrap_or_else(|| slug.clone()),
            }
        }
    };
    let name = e.name.as_deref().unwrap_or(&old.name);
    let mut m = NewMonitor::new(name, target, Some(e.every.unwrap_or(old.every)))
        .map_err(anyhow::Error::msg)?;
    if let Some(tls) = e.tls_expiry {
        m = m.with_tls_expiry(tls).map_err(anyhow::Error::msg)?;
    }
    Ok((m, dropped))
}

/// Refuses the flags of a TCP or a DNS check on monitor `id`, which is
/// `a` kind of its own, as a monitor keeps its kind.
fn refuse_new_kinds(id: i64, a: &str, e: &Edit) -> Result<()> {
    if e.changes_tcp() {
        bail!(
            "monitor {id} is {a}, so it takes no --tcp or --tls. \
             A monitor keeps its kind: add a TCP check and remove this one"
        );
    }
    if e.changes_dns() {
        bail!(
            "monitor {id} is {a}, so it takes no --dns, --type, --expect or --resolver. \
             A monitor keeps its kind: add a DNS check and remove this one"
        );
    }
    Ok(())
}

/// The stored HTTP check with `e` applied, and the names of the stored
/// headers a replacing list leaves out. What the edit does not name stays
/// as stored, and the rules between the fields hold for the result, so a
/// keyword is refused on a HEAD check. Only the columns the edit keeps are
/// parsed, so one that no longer parses is replaced rather than read.
fn merged_http(id: i64, raw: &http_store::Raw, e: &Edit) -> Result<(HttpTarget, Vec<String>)> {
    let url = e
        .url
        .clone()
        .map_or_else(|| kept(raw.url(id), "--url"), Ok)?;
    let headers = e
        .headers
        .clone()
        .map_or_else(|| kept(raw.headers(id), "--header or --no-headers"), Ok)?;
    let body = e
        .body
        .clone()
        .map_or_else(|| kept(raw.body(id), "--body or --no-body"), Ok)?;
    if e.url.is_some() {
        stays_on_origin(id, raw, e, &url, &headers, body.as_ref())?;
    }
    let method = e
        .method
        .map_or_else(|| kept(raw.method(id), "--method"), Ok)?;
    if e.redirects == Some(true) && !method.follows_redirects() {
        bail!(
            "a {} check never follows a redirect, so --redirects has nothing to turn on. Give \
             --method GET, HEAD or OPTIONS with it",
            method.as_str()
        );
    }
    if let (Some(new), None, Some(b)) = (&e.headers, &e.body, &body)
        && !headers.has("content-type")
    {
        let (how, fix) = if new.is_empty() {
            ("clears", "Give --no-body as well")
        } else {
            (
                "replaces",
                "Give --header with a Content-Type as well, or --no-body",
            )
        };
        bail!(
            "monitor {id} keeps its body of {}, and the edit {how} every stored header, the \
             Content-Type the body needs among them. {fix}",
            bytes(b.size())
        );
    }
    let expect = match &e.expect {
        Some(expect) => expect.clone(),
        None => kept(raw.expect(id), "--keyword, --no-keyword or --status-only")?,
    };
    let redirects = e.redirects.map_or_else(
        || kept(raw.redirects(id), "--redirects or --no-redirects"),
        Ok,
    )?;
    let dropped = dropped(id, raw, e);
    let target = HttpTarget::new(
        url,
        method,
        headers,
        body,
        expect,
        e.statuses.clone().map_or_else(
            || kept(raw.statuses(id), "--expect-status or --no-expect-status"),
            Ok,
        )?,
        redirects,
        e.timeout
            .map_or_else(|| kept(raw.timeout(id), "--timeout"), Ok)?,
    )
    .map_err(anyhow::Error::msg)?;
    Ok((target, dropped))
}

/// Refuses an edit that moves the URL to another origin while it keeps a
/// header off the safe list or a body, as the new origin would get them.
/// A stored URL that no longer parses has no origin to stay within.
fn stays_on_origin(
    id: i64,
    raw: &http_store::Raw,
    e: &Edit,
    url: &CheckUrl,
    headers: &Headers,
    body: Option<&Body>,
) -> Result<()> {
    if raw.url(id).is_ok_and(|old| old.same_origin(url)) {
        return Ok(());
    }
    let names: Vec<&str> = match e.headers {
        Some(_) => Vec::new(),
        None => headers.credentials().collect(),
    };
    let body = body.filter(|_| e.body.is_none());
    let (mut sent, mut fixes) = (Vec::new(), Vec::new());
    match names.as_slice() {
        [] => {}
        [one] => sent.push(format!("the header {one}")),
        many => sent.push(format!("the headers {}", many.join(", "))),
    }
    if !names.is_empty() {
        fixes
            .push("Give --header, --bearer or --basic-auth again for the new URL, or --no-headers");
    }
    if let Some(b) = body {
        sent.push(format!("a body of {}", bytes(b.size())));
        fixes.push("Give --body again for the new URL, or --no-body");
    }
    if sent.is_empty() {
        return Ok(());
    }
    let them = if names.len() + usize::from(body.is_some()) == 1 {
        "it"
    } else {
        "them"
    };
    bail!(
        "monitor {id} sends {}, and --url moves {them} to another origin, which would get {them} \
         too. {}",
        sent.join(" and "),
        fixes.join(". ")
    )
}

fn bytes(n: usize) -> String {
    if n == 1 {
        "1 byte".to_owned()
    } else {
        format!("{n} bytes")
    }
}

/// The names of the stored headers that a replacing list leaves out, for
/// the note of the edit. None when the edit keeps or clears the list.
fn dropped(id: i64, raw: &http_store::Raw, e: &Edit) -> Vec<String> {
    let Some(new) = e.headers.as_ref().filter(|h| !h.is_empty()) else {
        return Vec::new();
    };
    match raw.headers(id) {
        Ok(old) => old
            .names()
            .filter(|name| !new.has(name))
            .map(str::to_owned)
            .collect(),
        // A stored list that does not parse is the one the edit repairs,
        // and its names are part of what does not parse.
        Err(_repaired) => Vec::new(),
    }
}

/// A stored column the edit keeps, or the error of its read with the flag
/// that replaces it.
fn kept<T>(read: Result<T>, flag: &str) -> Result<T> {
    read.map_err(|e| anyhow::anyhow!("{e:#}. Give {flag} to replace it"))
}

/// A monitor made by check-ins gets its schedule from them and is found by
/// project and slug, so its name is all an edit may change.
fn rename(c: &Connection, id: i64, old: &Stored, e: &Edit) -> Result<Added> {
    if e.project.is_some()
        || e.every.is_some()
        || e.changes_http()
        || e.changes_heartbeat()
        || e.changes_tcp()
        || e.changes_dns()
        || e.changes_domain()
    {
        bail!(
            "monitor {id} was made by check-ins, which set its schedule and find it by project \
             and slug, so only its name can change"
        );
    }
    if let Some(name) = &e.name {
        let name = super::monitor_name(name).map_err(anyhow::Error::msg)?;
        c.execute("UPDATE monitors SET name=?2 WHERE id=?1", params![id, name])?;
    }
    let slug = old
        .slug()
        .with_context(|| format!("monitor {id} was made by check-ins but has no slug"))?;
    Ok(Added {
        id,
        target: format!("check-in {}", slug.as_str()),
    })
}

fn read(c: &Connection, id: i64) -> Result<Option<Stored>> {
    let row = c
        .query_row(
            "SELECT project_id,source='sdk',name,every_s,heartbeat_token,grace_s,slug,kind,
             url,method,headers,body,expect,keyword,statuses,redirects,timeout_s,host,port,tls,
             dns_type,dns_expect,resolver
             FROM monitors WHERE id=?1",
            [id],
            |r| {
                let slug: Option<String> = r.get(6)?;
                let kind: String = r.get(7)?;
                let stored = Stored {
                    project: r.get(0)?,
                    sdk: r.get(1)?,
                    name: r.get(2)?,
                    every: secs(r.get(3)?),
                    token: r.get(4)?,
                    kind: match kind.as_str() {
                        "http" => Kind::Http(http_store::Raw::at(r, 8)),
                        "tcp" => Kind::Tcp(tcp::Raw::at(r, 17, 16)),
                        "dns" => Kind::Dns(dns::Raw::at(r, 17, 20, 16)),
                        _ => Kind::Heartbeat {
                            grace: secs(r.get(5)?),
                            slug: slug.as_deref().and_then(MonitorSlug::parse),
                        },
                    },
                };
                Ok(stored)
            },
        )
        .optional()?;
    Ok(row)
}

fn secs(s: Option<i64>) -> Duration {
    Duration::from_secs(s.and_then(|s| u64::try_from(s).ok()).unwrap_or(0))
}

/// Stores `m` for `project`. A heartbeat that expects a ping expects it
/// `every` plus `grace` after its last one, as [`store::ping`] sets it.
/// `fresh`, a certificate read from another place than before, clears the
/// stored one, as it says nothing of the new one.
fn write(c: &Connection, id: i64, project: i64, m: &NewMonitor, fresh: bool) -> Result<()> {
    let secs = |d: Duration| d.as_secs().cast_signed();
    let (url, expect, keyword, timeout, grace, slug) = match &m.target {
        Target::Http(http) => {
            let (expect, keyword) = store::expect_columns(http.expect());
            let timeout = Some(secs(http.timeout()));
            (
                Some(http.url().as_str()),
                Some(expect),
                keyword,
                timeout,
                None,
                None,
            )
        }
        Target::Tcp { timeout, .. } | Target::Dns { timeout, .. } => {
            (None, None, None, Some(secs(*timeout)), None, None)
        }
        Target::Heartbeat { grace, slug } => {
            let slug = slug.as_ref().map(MonitorSlug::as_str);
            (None, None, None, None, Some(secs(*grace)), slug)
        }
    };
    c.execute(
        "UPDATE monitors SET project_id=?2,name=?3,url=?4,expect=?5,keyword=?6,timeout_s=?7,every_s=?8,grace_s=?9,slug=?10,
         due_at=iif(due_at IS NULL,NULL,last_ping_at+(?8+coalesce(?9,0))*1000),
         tls_host=iif(?11,NULL,tls_host),tls_valid_from=iif(?11,NULL,tls_valid_from),
         tls_not_after=iif(?11,NULL,tls_not_after) WHERE id=?1",
        params![
            id,
            project,
            m.name,
            url,
            expect,
            keyword,
            timeout,
            secs(m.every),
            grace,
            slug,
            fresh
        ],
    )?;
    let http = match &m.target {
        Target::Http(http) => Some(http),
        Target::Tcp { .. } | Target::Dns { .. } | Target::Heartbeat { .. } => None,
    };
    http_store::write(c, id, http)?;
    tcp_store::write(c, id, &m.target)?;
    dns_store::write(c, id, &m.target)
}

/// Tells the channels of the new project about the incident a moved monitor
/// brings along, so the `monitor.up` that closes it is not the first they
/// hear of it. Channels of all projects heard of it when it opened. One a
/// maintenance window holds is told to nobody yet, and its release goes to
/// the channels of the project the monitor is in then. The PagerDuty
/// channels of the old project get its resolve.
fn carry_incident(
    c: &Connection,
    id: i64,
    (old, project): (i64, i64),
    name: &str,
    now: Timestamp,
) -> Result<()> {
    // The old project's channels hear no more of it, so PagerDuty closes
    // its incident there. A full outbox drops the resolve, counted in the
    // channel's `dropped`, as it drops any notice.
    alert::resolves::monitor_moved(c, id, old, project, now)?;
    let open = c
        .query_row(
            "SELECT id,reason,started_at FROM incidents WHERE monitor_id=?1 AND resolved_at IS NULL AND held_until IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((incident, reason, started_at)) = open {
        let notice = Notice::MonitorDown(Incident {
            id: incident,
            monitor: id,
            name: name.to_owned(),
            reason,
            started_at,
            released: None,
        });
        alert::store::notify_project(c, project, &notice, now)?;
    }
    Ok(())
}

#[path = "edit_dns.rs"]
mod dns;
#[path = "edit_domain.rs"]
mod domain;
#[path = "edit_tcp.rs"]
mod tcp;

#[cfg(test)]
#[path = "edit_tests.rs"]
mod tests;
