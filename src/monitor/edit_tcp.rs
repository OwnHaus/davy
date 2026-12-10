//! The TCP part of `davy monitor edit`: the stored columns of a TCP check,
//! and the check with an edit applied ("Shared rules for the new kinds" in
//! `docs/design.md`).

use super::{Edit, kept};
use crate::monitor::{MAX_TIMEOUT, Target, name::Host, tcp_store::stored_host};
use anyhow::{Result, bail};
use rusqlite::Row;
use std::time::Duration;

/// The columns of a stored TCP check. A value of the wrong type reads as
/// missing, so an edit can replace the column that holds it. `tls` is
/// `None` for such a value and `Some(false)` for NULL, as the check reads
/// it.
pub(super) struct Raw {
    host: Option<String>,
    port: Option<i64>,
    tls: Option<bool>,
    timeout: Option<i64>,
}

impl Raw {
    /// The columns `host`, `port` and `tls` of `r` from index `first`, and
    /// `timeout_s` at index `timeout`.
    pub(super) fn at(r: &Row<'_>, first: usize, timeout: usize) -> Self {
        Self {
            host: r.get(first).ok().flatten(),
            port: r.get(first + 1).ok().flatten(),
            tls: r
                .get::<_, Option<bool>>(first + 2)
                .ok()
                .map(|tls| tls.unwrap_or(false)),
            timeout: r.get(timeout).ok().flatten(),
        }
    }

    /// Whether the check makes a TLS handshake, `None` when the column
    /// holds a value of the wrong type.
    pub(super) fn tls(&self) -> Option<bool> {
        self.tls
    }

    fn stored_tls(&self, id: i64) -> Result<bool> {
        self.tls
            .ok_or_else(|| anyhow::anyhow!("TCP monitor {id} has no valid tls"))
    }

    /// The host and port, with the host only in the form Davy stores, so
    /// the target the check reads is the one the row names.
    fn address(&self, id: i64) -> Result<(Host, u16)> {
        let host = self.host.as_deref().and_then(stored_host);
        let port = self
            .port
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p != 0);
        match (host, port) {
            (Some(host), Some(port)) => Ok((host, port)),
            _ => bail!("TCP monitor {id} has no valid host and port"),
        }
    }

    fn timeout(&self, id: i64) -> Result<Duration> {
        self.timeout
            .and_then(|s| u64::try_from(s).ok())
            .map(Duration::from_secs)
            .filter(|t| (Duration::from_secs(1)..=MAX_TIMEOUT).contains(t))
            .ok_or_else(|| anyhow::anyhow!("TCP monitor {id} has no valid timeout"))
    }
}

/// The stored TCP check `raw` of monitor `id` with `e` applied. What the
/// edit does not name stays as stored. An HTTP, heartbeat or DNS flag is
/// refused, as a monitor keeps its kind.
pub(super) fn merged(id: i64, raw: &Raw, e: &Edit) -> Result<Target> {
    if e.changes_request() {
        bail!(
            "monitor {id} is a TCP check, so it has no URL, request or keyword. \
             A monitor keeps its kind: add an HTTP check and remove this one"
        );
    }
    if e.changes_heartbeat() {
        bail!(
            "monitor {id} is a TCP check, so it has no grace period or slug. \
             A monitor keeps its kind: add a heartbeat and remove this one"
        );
    }
    if e.changes_dns() {
        bail!(
            "monitor {id} is a TCP check, so it takes no --dns, --type, --expect or --resolver. \
             A monitor keeps its kind: add a DNS check and remove this one"
        );
    }
    let (host, port) = match &e.tcp {
        Some(address) => address.clone(),
        None => kept(raw.address(id), "--tcp")?,
    };
    let timeout = match e.timeout {
        Some(timeout) => timeout,
        None => kept(raw.timeout(id), "--timeout")?,
    };
    let tls = match e.tls {
        Some(tls) => tls,
        None => kept(raw.stored_tls(id), "--tls or --no-tls")?,
    };
    Ok(Target::Tcp {
        host,
        port,
        tls,
        timeout,
    })
}
