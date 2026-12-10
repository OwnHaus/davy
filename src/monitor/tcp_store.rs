//! The columns of a TCP monitor: the host and port it connects to and
//! whether it makes a TLS handshake ("TCP checks" in `docs/design.md`).

use super::{Target, http_store::ReadError, name::Host};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::time::Duration;

/// Migration 37. `host` is a DNS name or an IP address as
/// [`Host`]'s `Display` writes it, an IPv6 address without brackets.
/// `tls` is 1 for a check that makes a TLS handshake. The columns are
/// `NULL` on every other kind.
pub const MIGRATION: &str = "ALTER TABLE monitors ADD COLUMN host TEXT;
ALTER TABLE monitors ADD COLUMN port INTEGER;
ALTER TABLE monitors ADD COLUMN tls INTEGER;";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "ALTER TABLE monitors DROP COLUMN tls; ALTER TABLE monitors DROP COLUMN port; ALTER TABLE monitors DROP COLUMN host;";

/// A TCP monitor's target as `davy monitor list` shows it and its check
/// names it, `host:port` with an IPv6 address in brackets, in SQL over
/// the columns of `monitors`. `NULL` for every other kind.
pub const TARGET_SQL: &str =
    "CASE WHEN kind='tcp' THEN iif(instr(host,':')>0,'['||host||']',host)||':'||port END";

/// `host:port` as [`TARGET_SQL`] writes it, an IPv6 address in brackets.
#[must_use]
pub fn written(host: &Host, port: u16) -> String {
    match host {
        Host::Ip(std::net::IpAddr::V6(ip)) => format!("[{ip}]:{port}"),
        _ => format!("{host}:{port}"),
    }
}

/// The host a row holds, when it is in the form [`write`] stores it, the
/// one [`TARGET_SQL`] and [`written`] agree on, so the certificate of a
/// check is stored against the target the row names. Any other form, such
/// as uppercase, a trailing dot or an IPv6 address in brackets, is `None`.
#[must_use]
pub fn stored_host(stored: &str) -> Option<Host> {
    Host::parse(stored)
        .ok()
        .filter(|host| host.to_string() == stored)
}

/// Stores the columns of a TCP check in monitor `id`'s row, the name of a
/// DNS check in `host`, or clears them for a monitor of another kind.
pub(super) fn write(c: &Connection, id: i64, target: &Target) -> Result<()> {
    let (host, port, tls) = match target {
        Target::Tcp {
            host, port, tls, ..
        } => (Some(host.to_string()), Some(*port), Some(*tls)),
        // A DNS check keeps its name in `host`, as design.md's migration
        // 38 has it, so one column holds what a check is pointed at.
        Target::Dns { name, .. } => (Some(name.as_str().to_owned()), None, None),
        Target::Http(_) | Target::Heartbeat { .. } => (None, None, None),
    };
    c.execute(
        "UPDATE monitors SET host=?2,port=?3,tls=?4 WHERE id=?1",
        params![id, host, port, tls],
    )?;
    Ok(())
}

/// Monitor `id`'s target as its row holds it now. None when the monitor is
/// gone, is not a TCP check or belongs to a project being removed. A row
/// whose host, port, tls or timeout does not parse, or whose host is not in
/// the form [`stored_host`] takes, is
/// [`ReadError::Unreadable`], with an error naming the column and no value.
pub fn read(c: &Connection, id: i64) -> Result<Option<Target>, ReadError> {
    type Columns = (
        rusqlite::Result<String>,
        rusqlite::Result<i64>,
        rusqlite::Result<Option<bool>>,
        rusqlite::Result<i64>,
    );
    let database = |e: rusqlite::Error| ReadError::Database(e.into());
    // Each value converts on its own inside the query, so a value of the
    // wrong type stays apart from a failure of SQLite.
    let row: Option<Columns> = c
        .prepare_cached(
            "SELECT host,port,tls,timeout_s FROM monitors
             WHERE id=?1 AND kind='tcp' AND project_id NOT IN (SELECT id FROM removed_projects)",
        )
        .map_err(database)?
        .query_row([id], |r| Ok((r.get(0), r.get(1), r.get(2), r.get(3))))
        .optional()
        .map_err(database)?;
    let Some((host, port, tls, timeout)) = row else {
        return Ok(None);
    };
    let fail = |column: &str| {
        ReadError::Unreadable(anyhow::anyhow!(
            "TCP monitor {id}: the column {column} holds no valid value"
        ))
    };
    let host = host
        .ok()
        .as_deref()
        .and_then(stored_host)
        .ok_or_else(|| fail("host"))?;
    let port = port
        .ok()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .ok_or_else(|| fail("port"))?;
    let tls = tls.map_err(|_not_a_bool| fail("tls"))?.unwrap_or(false);
    let timeout = timeout
        .ok()
        .and_then(|s| u64::try_from(s).ok())
        .map(Duration::from_secs)
        .filter(|t| (Duration::from_secs(1)..=super::MAX_TIMEOUT).contains(t))
        .ok_or_else(|| fail("timeout_s"))?;
    Ok(Some(Target::Tcp {
        host,
        port,
        tls,
        timeout,
    }))
}
