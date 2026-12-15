//! The columns of the certificate an HTTP or TCP check last got and of its
//! expiry warning, and the table of warnings sent ("TLS certificate
//! expiry" in `docs/design.md`). Each answer an HTTP check gets writes the
//! certificate it came over, or none for plain `http`, and so does each
//! connection a TCP check with TLS makes.

use super::{cert::Certificate, expiry::stage};
use crate::{
    alert::{Expiring, Notice, What},
    event::Timestamp,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::time::Duration;

/// Migration 36. `tls_expiry_s` is how long before `notAfter` a monitor
/// warns, `NULL` for off, and every HTTP monitor starts with 14 days.
/// `tls_host` is the host and port that served the last certificate, kept
/// only to look at, and its dates are unix milliseconds, a `notAfter` of
/// [`super::cert::NO_EXPIRY`] for a certificate that never expires.
/// `expiry_warnings` keeps, per project, subject and stage, the earliest
/// and the latest `notAfter` warned about. The subject of a certificate is
/// the monitor's id in decimal, so each monitor warns once per certificate
/// and stage whatever host served it, and the subject of a domain is the
/// domain.
pub const MIGRATION: &str = "ALTER TABLE monitors ADD COLUMN tls_expiry_s INTEGER;
ALTER TABLE monitors ADD COLUMN tls_host TEXT;
ALTER TABLE monitors ADD COLUMN tls_valid_from INTEGER;
ALTER TABLE monitors ADD COLUMN tls_not_after INTEGER;
UPDATE monitors SET tls_expiry_s = 1209600 WHERE kind = 'http';
CREATE TABLE expiry_warnings(project_id INTEGER NOT NULL REFERENCES projects(id),
  what TEXT NOT NULL CHECK(what IN ('certificate','domain')), subject TEXT NOT NULL,
  stage INTEGER NOT NULL CHECK(stage IN (1,2)),
  not_after_low INTEGER NOT NULL, not_after_high INTEGER NOT NULL,
  PRIMARY KEY(project_id, what, subject, stage));
CREATE INDEX expiry_warnings_after ON expiry_warnings(not_after_high);";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP TABLE expiry_warnings; ALTER TABLE monitors DROP COLUMN tls_not_after; ALTER TABLE monitors DROP COLUMN tls_valid_from; ALTER TABLE monitors DROP COLUMN tls_host; ALTER TABLE monitors DROP COLUMN tls_expiry_s;";

/// Stores `certificate` as the one monitor `id` last got from `url`, what
/// its check asked: the URL of an HTTP check, or `host:port` of a TCP
/// check with TLS. An answer over plain `http` clears it, and an `https`
/// one whose certificate cannot be read leaves the stored one, as it says
/// nothing of its dates. False when nothing was written, also when an edit
/// changed the target or turned TLS off while the check ran, as the old
/// target's certificate says nothing of the new one.
pub(super) fn write(c: &Connection, id: i64, url: &str, certificate: &Certificate) -> Result<bool> {
    let (host, valid_from, not_after): (Option<&str>, Option<Timestamp>, Option<Timestamp>) =
        match certificate {
            Certificate::Read(s) => (
                Some(&s.host),
                Some(s.validity.not_before),
                Some(s.validity.not_after),
            ),
            Certificate::None => (None, None, None),
            Certificate::Unreadable => return Ok(false),
        };
    let written = c.execute(
        &format!(
            "UPDATE monitors SET tls_host=?2,tls_valid_from=?3,tls_not_after=?4
             WHERE id=?1 AND (url=?5 OR (tls=1 AND {tcp}=?5))",
            tcp = super::tcp_store::TARGET_SQL
        ),
        params![id, host, valid_from, not_after, url],
    )?;
    Ok(written == 1)
}

/// Sends `monitor.expiring` when the certificate monitor `id` holds is,
/// at `at`, past its warning point or has less than a day left, for the
/// first time for its stage: when its `notAfter` is outside the range
/// already warned about for the stage, which it widens. A certificate
/// inside the range, such as one a rollback brings back, sends nothing.
/// The last stage stores the first too, and both send one notice. Nothing
/// goes while `tls_expiry_s` is off, nor for a `notAfter` [`KEPT_MS`] or
/// more past: the sweep deletes the warnings of such a date, so a
/// certificate still served long after it expired would send again after
/// every sweep. When a channel it goes to has no room for it, nothing is
/// written, so the next check sends it. Call it in the transaction that
/// wrote the certificate.
pub(super) fn warn(c: &Connection, id: i64, at: Timestamp) -> Result<()> {
    let row = c
        .query_row(
            &format!(
                "SELECT project_id,name,url,tls_expiry_s,tls_valid_from,tls_not_after,{tcp}
                 FROM monitors WHERE id=?1",
                tcp = super::tcp_store::TARGET_SQL
            ),
            [id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<Timestamp>>(4)?,
                    r.get::<_, Option<Timestamp>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((project, name, url, Some(secs), Some(from), Some(to), tcp)) = row else {
        return Ok(());
    };
    if at.saturating_sub(to) >= KEPT_MS {
        return Ok(());
    }
    let subject = named(url.as_deref(), tcp);
    let (Ok(secs), Some(subject)) = (u64::try_from(secs), subject) else {
        return Ok(());
    };
    let Some(last) = stage((from, to), Duration::from_secs(secs), at).row() else {
        return Ok(());
    };
    let key = id.to_string();
    if warned(c, project, "certificate", &key, last, to)? {
        return Ok(());
    }
    let notice = Notice::MonitorExpiring(Expiring {
        monitor: id,
        name,
        what: What::Certificate,
        subject,
        expires_at: to,
    });
    if !crate::alert::store::room(c, project, &notice)? {
        return Ok(());
    }
    for stage in 1..=last {
        c.execute(
            "INSERT INTO expiry_warnings(project_id,what,subject,stage,not_after_low,not_after_high)
             VALUES(?1,'certificate',?2,?3,?4,?4)
             ON CONFLICT(project_id,what,subject,stage) DO UPDATE
             SET not_after_low=min(not_after_low,?4),not_after_high=max(not_after_high,?4)
             WHERE ?4 NOT BETWEEN not_after_low AND not_after_high",
            params![project, key, stage, to],
        )?;
    }
    crate::alert::store::notify(c, project, &notice, at)
}

/// Whether `stage` of `subject`, a `what` of `project`, already warned of
/// a date range that holds `not_after`, so a warning of it sends nothing.
pub(super) fn warned(
    c: &Connection,
    project: i64,
    what: &str,
    subject: &str,
    stage: i64,
    not_after: Timestamp,
) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM expiry_warnings WHERE project_id=?1 AND what=?2 AND subject=?3
           AND stage=?4 AND ?5 BETWEEN not_after_low AND not_after_high)",
        params![project, what, subject, stage, not_after],
        |r| r.get(0),
    )?)
}

/// What a certificate warning names: for a monitor with `url` its
/// [`subject`], and for a TCP monitor its target `tcp` as typed,
/// `host:port`, as [`super::tcp_store::TARGET_SQL`] reads it.
#[must_use]
pub fn named(url: Option<&str>, tcp: Option<String>) -> Option<String> {
    url.and_then(subject).or(tcp)
}

/// The host the operator typed in `url`, with the port on an `https` URL,
/// which a certificate warning names. The port of an `http` URL is not the
/// one a redirect to `https` ends on, so it is left out.
#[must_use]
pub fn subject(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?;
    Some(match (url.scheme(), url.port_or_known_default()) {
        ("https", Some(port)) => format!("{host}:{port}"),
        _ => host.to_owned(),
    })
}

/// Deletes the certificate warnings of monitor `id` in `project`, on a
/// URL edit, a move to another project and its removal, so its next
/// certificate warns again.
pub(super) fn forget(c: &Connection, project: i64, id: i64) -> Result<()> {
    c.execute(
        "DELETE FROM expiry_warnings WHERE project_id=?1 AND what='certificate' AND subject=?2",
        params![project, id.to_string()],
    )?;
    Ok(())
}

/// How long after its `notAfter` a warning's row stays. A certificate or
/// a domain whose date is this far past warns of it no more.
pub(super) const KEPT_MS: Timestamp = 30 * 24 * 3600 * 1000;
/// The most rows one sweep deletes.
const SWEEP_ROWS: i64 = 1000;

/// Deletes up to 1,000 warnings whose latest `notAfter` is more than 30
/// days before `at`, through `expiry_warnings_after`.
pub(super) fn sweep(c: &Connection, at: Timestamp) -> Result<()> {
    c.execute(
        "DELETE FROM expiry_warnings WHERE rowid IN
         (SELECT rowid FROM expiry_warnings WHERE not_after_high<?1 ORDER BY not_after_high LIMIT ?2)",
        params![at.saturating_sub(KEPT_MS), SWEEP_ROWS],
    )?;
    Ok(())
}
