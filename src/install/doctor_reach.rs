//! The doctor check `reach`: the addresses checks and channels may connect
//! to, as the `--reach` doctor was given sets them. Doctor cannot read the
//! running server's flags, so the detail says which reach it judged with.
//! With `public` it names each HTTP monitor and webhook, Slack or Teams
//! channel whose URL the server refuses without asking DNS, and each TCP
//! monitor whose host it refuses so, this host's own addresses included,
//! as it fails at every run. It names each DNS monitor whose resolver it
//! refuses, the first nameserver of `/etc/resolv.conf` for a monitor
//! without `--resolver`. It names them by id only, because a channel URL
//! is a credential.

use super::{Check, Status, not_ok, ok};
use crate::{
    monitor::{dns_check, dns_store, tcp_store::stored_host},
    net::Reach,
};

use rusqlite::{
    hooks::{AuthContext, Authorization},
    types::FromSqlError,
};
use std::net::IpAddr;
use std::path::Path;

const NAME: &str = "reach";
const ANY: &str = "with --reach any, as given to doctor: checks and channels may connect to \
                   any address, this host and its network included";
const PUBLIC: &str = "with --reach public, as given to doctor: checks and channels connect \
                      only to public addresses that are not this host's own";

/// The reach of the server of the data directory `data`, which `d` names
/// for a shell.
pub(super) fn reach(data: &Path, reach: Reach, d: &str) -> Check {
    reading(data, reach, d, Path::new(dns_check::RESOLV_CONF))
}

/// Like `reach`, with `resolv_conf` in place of `/etc/resolv.conf`.
fn reading(data: &Path, reach: Reach, d: &str, resolv_conf: &Path) -> Check {
    if reach == Reach::Any {
        return ok(NAME, ANY);
    }
    let host = match crate::net::host_addrs() {
        Ok(host) => host,
        Err(e) => {
            return not_ok(
                NAME,
                Status::Fail,
                format!("{PUBLIC}, but the addresses of this host were not read: {e}"),
                "davy serve --reach public refuses to start without them; run it with --reach any"
                    .to_owned(),
            );
        }
    };
    if !data.join(crate::store::DB_FILE).exists() {
        return check(&Refused::default(), d);
    }
    match crate::query::open(data).and_then(|mut c| {
        // The reader hides URLs from agent SQL. Doctor runs for the
        // operator and prints no URL, only the ids it refuses.
        c.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
        Ok(Refused {
            http: refused(&c, "SELECT id,url FROM monitors WHERE kind='http'", &host)?,
            tcp: refused_tcp(&c, &host)?,
            dns: refused_dns(&c, &host, resolv_conf)?,
            // A PagerDuty channel sends to a fixed host at a public
            // address whatever --reach says, so only these follow it.
            channels: refused(
                &c,
                "SELECT id,url FROM channels WHERE kind IN ('webhook','slack','teams')",
                &host,
            )?,
        })
    }) {
        Ok(refused) => check(&refused, d),
        Err(e) => not_ok(
            NAME,
            Status::Warn,
            format!("the checks and channels were not read: {e:#}"),
            format!("make {d} readable by the user doctor runs as"),
        ),
    }
}

/// The ids of the rows of `sql`, an id and a URL each, whose URL
/// `Reach::Public` refuses on a host with the addresses `host`.
fn refused(c: &rusqlite::Connection, sql: &str, host: &[IpAddr]) -> rusqlite::Result<Vec<i64>> {
    let mut q = c.prepare(sql)?;
    let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut ids = vec![];
    for row in rows {
        let (id, url) = row?;
        if Reach::Public.refuses(&url, host) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The id and the text of the second column of each row of `sql`. A
/// value that is not text, or not UTF-8, reads as `Err` for that row
/// alone, so one such row does not hide the others.
type Texts = Vec<(i64, Result<Option<String>, FromSqlError>)>;

fn texts(c: &rusqlite::Connection, sql: &str) -> rusqlite::Result<Texts> {
    let mut q = c.prepare(sql)?;
    let rows = q.query_map([], |r| {
        let text = r.get_ref(1)?.as_str_or_null().map(|t| t.map(str::to_owned));
        Ok((r.get::<_, i64>(0)?, text))
    })?;
    rows.collect()
}

/// The ids of the TCP monitors whose host `Reach::Public` refuses on a
/// host with the addresses `host`. A host that does not parse, is not
/// in the form Davy stores or is not text is not refused here, as its
/// check is down as unreadable.
fn refused_tcp(c: &rusqlite::Connection, host: &[IpAddr]) -> rusqlite::Result<Vec<i64>> {
    let mut ids = vec![];
    for (id, target) in texts(c, "SELECT id,host FROM monitors WHERE kind='tcp'")? {
        let target = target.ok().flatten().as_deref().and_then(stored_host);
        if target.is_some_and(|t| Reach::Public.refuses_host(&t, host)) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The ids of the DNS monitors whose resolver `Reach::Public` refuses on
/// a host with the addresses `host`, or that ask the first nameserver of
/// `resolv_conf` when it refuses that one. A resolver that is not in the
/// form Davy stores or is not text is not refused here, as its check is
/// down as unreadable.
fn refused_dns(
    c: &rusqlite::Connection,
    host: &[IpAddr],
    resolv_conf: &Path,
) -> rusqlite::Result<Vec<i64>> {
    let system = dns_check::system_resolver(resolv_conf);
    let mut ids = vec![];
    for (id, stored) in texts(c, "SELECT id,resolver FROM monitors WHERE kind='dns'")? {
        let resolver = match stored {
            Ok(Some(stored)) => dns_store::stored_resolver(&stored),
            Ok(None) => system,
            Err(_not_text) => None,
        };
        if resolver.is_some_and(|r| Reach::Public.refuses_resolver(r, host)) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The ids of the HTTP, TCP and DNS monitors and of the channels that
/// `Reach::Public` refuses.
#[derive(Debug, Default)]
struct Refused {
    http: Vec<i64>,
    tcp: Vec<i64>,
    dns: Vec<i64>,
    channels: Vec<i64>,
}

/// A warning naming the refused monitors and channels, else ok.
fn check(refused: &Refused, d: &str) -> Check {
    let mut monitors = [
        refused.http.as_slice(),
        refused.tcp.as_slice(),
        refused.dns.as_slice(),
    ]
    .concat();
    monitors.sort_unstable();
    let channels = refused.channels.as_slice();
    if monitors.is_empty() && channels.is_empty() {
        return ok(NAME, PUBLIC);
    }
    let ids = |what: &str, ids: &[i64]| {
        (!ids.is_empty()).then(|| {
            let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
            format!("{what} {}", ids.join(", "))
        })
    };
    let named: Vec<String> = [ids("monitors", &monitors), ids("channels", channels)]
        .into_iter()
        .flatten()
        .collect();
    not_ok(
        NAME,
        Status::Warn,
        format!(
            "{PUBLIC}, so these fail with \"address is not public\" at every run: {}",
            named.join("; ")
        ),
        fix(refused, d),
    )
}

/// How to fix what `refused` names. Without a TCP or DNS monitor among
/// them, the fix reads as it did before those kinds existed.
fn fix(refused: &Refused, d: &str) -> String {
    let url = format!("a public URL with davy monitor edit ID --url URL --data {d}");
    let channel = format!(
        "replace each channel: davy channel remove ID --data {d}, then add it with a public URL"
    );
    if refused.tcp.is_empty() && refused.dns.is_empty() {
        return format!("give each monitor {url}, and {channel}");
    }
    let mut fixes = Vec::new();
    if !refused.http.is_empty() {
        fixes.push(format!("give each HTTP monitor {url}"));
    }
    if !refused.tcp.is_empty() {
        fixes.push(format!(
            "give each TCP monitor a public host with davy monitor edit ID --tcp HOST:PORT \
             --data {d}"
        ));
    }
    if !refused.dns.is_empty() {
        fixes.push(format!(
            "give each DNS monitor a public resolver on port 53 with davy monitor edit ID \
             --resolver 9.9.9.9 --data {d}"
        ));
    }
    if !refused.channels.is_empty() {
        fixes.push(channel);
    }
    fixes.join("; ")
}

#[cfg(test)]
#[path = "doctor_reach_tests.rs"]
mod tests;
