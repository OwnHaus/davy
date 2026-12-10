//! The doctor check `expiry`: each HTTP or TCP monitor whose certificate is at
//! or past its warning point, with the days left, and, as a note, each
//! monitor on an `http` URL whose last check ended on `https`. Ok with the
//! nearest date otherwise, which leaves out a certificate that never
//! expires. Doctor reads the certificate the last check stored, so it says
//! nothing of a monitor not checked yet.

use super::{Check, Status, not_ok, ok};
use crate::alert::{Expiring, What};
use crate::event::Timestamp;
use crate::monitor::{cert, cert_store, expiry, tcp_store};
use anyhow::Result;
use rusqlite::{
    Connection,
    hooks::{AuthContext, Authorization},
};
use std::path::Path;
use std::time::Duration;

const NAME: &str = "expiry";

/// A monitor's certificate as its last check stored it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Held {
    id: i64,
    name: String,
    /// The URL of an HTTP monitor.
    url: Option<String>,
    /// The target of a TCP monitor, `host:port`.
    tcp: Option<String>,
    /// How long before `notAfter` it warns, `None` for off.
    warn: Option<Duration>,
    valid: (Timestamp, Timestamp),
}

/// The check of the data directory `data`, which `d` names for a shell,
/// at `now`.
pub(super) fn expiry(data: &Path, d: &str, now: Timestamp) -> Check {
    if !data.join(crate::store::DB_FILE).exists() {
        return check(&[], now);
    }
    match crate::query::open(data).and_then(|mut c| {
        // The reader hides URLs from agent SQL. Doctor runs for the
        // operator and prints only the host of each.
        c.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
        read(&c)
    }) {
        Ok(held) => check(&held, now),
        Err(e) => not_ok(
            NAME,
            Status::Warn,
            format!("the certificates were not read: {e:#}"),
            format!("make {d} readable by the user doctor runs as"),
        ),
    }
}

/// The certificates the HTTP and TCP monitors of live projects hold, by
/// id.
pub(super) fn read(c: &Connection) -> Result<Vec<Held>> {
    let mut q = c.prepare(&format!(
        "SELECT id,name,url,{target},tls_expiry_s,tls_valid_from,tls_not_after FROM monitors
         WHERE kind IN ('http','tcp') AND coalesce(url,{target}) IS NOT NULL
         AND tls_valid_from IS NOT NULL AND tls_not_after IS NOT NULL
         AND project_id NOT IN (SELECT id FROM removed_projects) ORDER BY id",
        target = tcp_store::TARGET_SQL
    ))?;
    let rows = q.query_map([], |r| {
        let secs: Option<i64> = r.get(4)?;
        Ok(Held {
            id: r.get(0)?,
            name: r.get(1)?,
            url: r.get(2)?,
            tcp: r.get(3)?,
            warn: secs.and_then(|s| u64::try_from(s).ok().map(Duration::from_secs)),
            valid: (r.get(5)?, r.get(6)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The check of the certificates `held` at `now`.
pub(super) fn check(held: &[Held], now: Timestamp) -> Check {
    let text = |h: &Held| -> String {
        // The subject the warning of the monitor names.
        let subject = cert_store::named(h.url.as_deref(), h.tcp.clone()).unwrap_or_default();
        let expiring = Expiring {
            monitor: h.id,
            name: h.name.clone(),
            what: What::Certificate,
            subject,
            expires_at: h.valid.1,
        };
        format!("monitor {} ({}): {}", h.id, h.name, expiring.text(now))
    };
    let warned = |h: &&Held| {
        h.warn
            .is_some_and(|w| expiry::stage(h.valid, w, now) != expiry::Stage::Fine)
    };
    let past: Vec<String> = held.iter().filter(warned).map(text).collect();
    let clear: Vec<String> = held
        .iter()
        .filter(|h| h.url.as_deref().is_some_and(|u| u.starts_with("http:")))
        .map(|h| format!("monitor {} ({})", h.id, h.name))
        .collect();
    let note = if clear.is_empty() {
        String::new()
    } else {
        format!(
            ". Note: {} checks an http URL that ends on https, so its first request goes in \
             the clear; its https URL checks the same site without it",
            clear.join(", ")
        )
    };
    if !past.is_empty() {
        return not_ok(
            NAME,
            Status::Warn,
            format!("{}{note}", past.join("; ")),
            "renew each certificate named; the next check reads the new one",
        );
    }
    // Davy's timestamps end in 2262, so the date of a certificate that
    // never expires would print wrong.
    let watched = || held.iter().filter(|h| h.warn.is_some());
    let nearest = watched()
        .filter(|h| h.valid.1 != cert::NO_EXPIRY)
        .min_by_key(|h| (h.valid.1, h.id));
    let detail = match nearest {
        Some(h) => format!(
            "every certificate is before its warning point; the nearest is {}",
            text(h)
        ),
        None if watched().next().is_some() => {
            "no certificate a monitor warns about ever expires".to_owned()
        }
        None => "no monitor holds a certificate it warns about".to_owned(),
    };
    ok(NAME, format!("{detail}{note}"))
}

#[cfg(test)]
#[path = "doctor_expiry_tests.rs"]
mod tests;
