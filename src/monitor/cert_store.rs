//! The columns of the certificate an HTTP check last got and of its
//! expiry warning, and the table of warnings sent ("TLS certificate
//! expiry" in `docs/design.md`). Each answer an HTTP check gets writes the
//! certificate it came over, or none for plain `http`.

use super::cert::Certificate;
use crate::event::Timestamp;
use anyhow::Result;
use rusqlite::{Connection, params};

/// Migration 36. `tls_expiry_s` is how long before `notAfter` a monitor
/// warns, `NULL` for off, and every HTTP monitor starts with 14 days.
/// `tls_host` is the host and port that served the last certificate, kept
/// only to look at, and its dates are unix milliseconds, a `notAfter` of
/// [`super::cert::NO_EXPIRY`] for a certificate that never expires.
/// `expiry_warnings` keeps, per project, subject and stage, the `notAfter`
/// last warned about. The subject of a certificate is the monitor's id in
/// decimal, so each monitor warns once per certificate and stage whatever
/// host served it, and the subject of a domain is the domain.
pub const MIGRATION: &str = "ALTER TABLE monitors ADD COLUMN tls_expiry_s INTEGER;
ALTER TABLE monitors ADD COLUMN tls_host TEXT;
ALTER TABLE monitors ADD COLUMN tls_valid_from INTEGER;
ALTER TABLE monitors ADD COLUMN tls_not_after INTEGER;
UPDATE monitors SET tls_expiry_s = 1209600 WHERE kind = 'http';
CREATE TABLE expiry_warnings(project_id INTEGER NOT NULL REFERENCES projects(id),
  what TEXT NOT NULL CHECK(what IN ('certificate','domain')), subject TEXT NOT NULL,
  stage INTEGER NOT NULL CHECK(stage IN (1,2)), not_after INTEGER NOT NULL,
  PRIMARY KEY(project_id, what, subject, stage));
CREATE INDEX expiry_warnings_after ON expiry_warnings(not_after);";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP TABLE expiry_warnings; ALTER TABLE monitors DROP COLUMN tls_not_after; ALTER TABLE monitors DROP COLUMN tls_valid_from; ALTER TABLE monitors DROP COLUMN tls_host; ALTER TABLE monitors DROP COLUMN tls_expiry_s;";

/// The warning threshold every new HTTP monitor starts with, in seconds,
/// as `--tls-expiry` is not there to change it yet.
pub(super) const DEFAULT_EXPIRY_S: i64 = super::expiry::DEFAULT_TLS.as_secs().cast_signed();

/// Stores `certificate` as the one monitor `id` last got. An answer over
/// plain `http` clears it, and an `https` one whose certificate cannot be
/// read leaves the stored one, as it says nothing of its dates.
pub(super) fn write(c: &Connection, id: i64, certificate: &Certificate) -> Result<()> {
    let (host, valid_from, not_after): (Option<&str>, Option<Timestamp>, Option<Timestamp>) =
        match certificate {
            Certificate::Read(s) => (
                Some(&s.host),
                Some(s.validity.not_before),
                Some(s.validity.not_after),
            ),
            Certificate::None => (None, None, None),
            Certificate::Unreadable => return Ok(()),
        };
    c.execute(
        "UPDATE monitors SET tls_host=?2,tls_valid_from=?3,tls_not_after=?4 WHERE id=?1",
        params![id, host, valid_from, not_after],
    )?;
    Ok(())
}
