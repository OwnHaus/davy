//! The domain a monitor names, and what Davy knows of its registration
//! ("Domain expiry" in `docs/design.md`).

use super::expiry::{Expiry, Registration};
use super::rdap::Failure;
use crate::event::Timestamp;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params, types::Value};
use serde::Serialize;
use std::time::Duration;

/// Migration 39. `monitors.domain` is the name a monitor watches,
/// `domain_expiry_s` how far ahead it warns, `NULL` for off. Of the
/// bootstrap file the store keeps when it was fetched and the pairs
/// `rdap::Bootstrap` read, an entry and its service's URL, never the file's
/// text. `rdap_domains` holds one row per domain that some monitor names,
/// shared by all of them, with no project. Its `error` holds only text Davy
/// writes (`rdap::Failure`), never a registry's.
pub const MIGRATION: &str = "ALTER TABLE monitors ADD COLUMN domain TEXT;
ALTER TABLE monitors ADD COLUMN domain_expiry_s INTEGER;
CREATE INDEX monitors_domain ON monitors(domain) WHERE domain IS NOT NULL;
CREATE TABLE rdap_bootstrap(id INTEGER PRIMARY KEY CHECK(id = 1), fetched_at INTEGER NOT NULL);
CREATE TABLE rdap_services(entry TEXT PRIMARY KEY, url TEXT NOT NULL);
CREATE TABLE rdap_domains(name TEXT PRIMARY KEY,
  state TEXT NOT NULL CHECK(state IN ('pending','ok','no_data','failed')),
  expires_at INTEGER, checked_at INTEGER, next_at INTEGER NOT NULL,
  failures INTEGER NOT NULL DEFAULT 0, error TEXT);
CREATE INDEX rdap_domains_next ON rdap_domains(next_at);";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP INDEX rdap_domains_next; DROP TABLE rdap_domains; DROP TABLE rdap_services; DROP TABLE rdap_bootstrap; DROP INDEX monitors_domain; ALTER TABLE monitors DROP COLUMN domain_expiry_s; ALTER TABLE monitors DROP COLUMN domain;";

/// Stores the domain of `expiry` and its threshold in monitor `id`'s row,
/// or clears them, and adds a `pending` row for a domain no monitor named
/// before, due at `now`, so the RDAP task finds it by `next_at`. A domain
/// that already has a row keeps it, with what the registry said.
pub(super) fn write(
    c: &Connection,
    id: i64,
    expiry: Option<&Expiry>,
    now: Timestamp,
) -> Result<()> {
    let domain = expiry.and_then(Expiry::domain);
    let name = domain.map(|(name, _)| name.as_str());
    let secs = domain
        .and_then(|(_, threshold)| threshold)
        .map(|d| d.as_secs().cast_signed());
    c.execute(
        "UPDATE monitors SET domain=?2,domain_expiry_s=?3 WHERE id=?1",
        params![id, name, secs],
    )?;
    if let Some(name) = name {
        c.execute(
            "INSERT OR IGNORE INTO rdap_domains(name,state,next_at) VALUES(?1,'pending',?2)",
            params![name, now],
        )?;
    }
    Ok(())
}

/// The domain monitor `id` names and its threshold, `None` for off, or
/// `None` when it names none. A value of another type, or a threshold
/// below zero, fails, so an edit can replace it.
pub(super) fn stored(c: &Connection, id: i64) -> Result<Option<(String, Option<Duration>)>> {
    let row: Option<(Value, Value)> = c
        .query_row(
            "SELECT domain,domain_expiry_s FROM monitors WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let threshold = |secs: i64| u64::try_from(secs).ok().map(Duration::from_secs);
    match row {
        None | Some((Value::Null, _)) => Ok(None),
        Some((Value::Text(name), Value::Null)) => Ok(Some((name, None))),
        Some((Value::Text(name), Value::Integer(secs))) if threshold(secs).is_some() => {
            Ok(Some((name, threshold(secs))))
        }
        Some(_) => bail!("the stored domain of monitor {id} cannot be read"),
    }
}

/// The registration of a row of `rdap_domains`, from its `state`,
/// `expires_at` and `error`. A missing row has not been asked for yet,
/// like `pending`. `no_data` with an error is a `404`, whose error is
/// `the registry does not know NAME`. A row in no form Davy writes reads
/// as a failure.
#[must_use]
pub fn registration(
    state: Option<&str>,
    expires_at: Option<Timestamp>,
    error: Option<String>,
) -> Registration {
    match (state, expires_at) {
        (None | Some("pending"), _) => Registration::Pending,
        (Some("ok"), Some(at)) => Registration::Expires(at),
        (Some("no_data"), _) => error.map_or(Registration::NoData, |text| {
            Registration::Unknown(Failure::stored(text))
        }),
        (Some("failed"), _) => Registration::Failed(Failure::stored(
            error.unwrap_or_else(|| "no reason stored".to_owned()),
        )),
        _ => Registration::Failed(Failure::stored("stored state cannot be read".to_owned())),
    }
}

/// A monitor's domain as `davy monitor list` shows it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ListedDomain {
    pub name: String,
    /// How far ahead the domain warns, `None` for off.
    pub expiry_s: Option<i64>,
    /// `pending`, `ok`, `no_data` or `failed`.
    pub state: &'static str,
    pub expires_at: Option<Timestamp>,
    /// Davy's text for a failure, or for a `404` under `no_data`.
    pub error: Option<String>,
    #[serde(skip)]
    pub registration: Registration,
}

/// The domain of a listed row from column `at`: `domain`,
/// `domain_expiry_s`, then `state`, `expires_at` and `error` of its row in
/// `rdap_domains`.
pub(super) fn listed_at(r: &Row<'_>, at: usize) -> rusqlite::Result<Option<ListedDomain>> {
    let Some(name) = r.get::<_, Option<String>>(at)? else {
        return Ok(None);
    };
    let state: Option<String> = r.get(at + 2)?;
    let registration = registration(state.as_deref(), r.get(at + 3)?, r.get(at + 4)?);
    let (state, expires_at, error) = match &registration {
        Registration::Pending => ("pending", None, None),
        Registration::Expires(at) => ("ok", Some(*at), None),
        Registration::NoData => ("no_data", None, None),
        Registration::Unknown(why) => ("no_data", None, Some(why.as_str().to_owned())),
        Registration::Failed(why) => ("failed", None, Some(why.as_str().to_owned())),
    };
    Ok(Some(ListedDomain {
        name,
        expiry_s: r.get(at + 1)?,
        state,
        expires_at,
        error,
        registration,
    }))
}
