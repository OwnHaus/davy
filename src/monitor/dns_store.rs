//! The columns of a DNS monitor: the name in `host`, the record type, the
//! expected values and the resolver ("DNS checks" in `docs/design.md`).

use super::{
    Target,
    dns::{self, DnsValue, MAX_DNS_VALUES, Printable, RecordType},
    http_store::ReadError,
    name::DnsName,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::{net::SocketAddr, time::Duration};

/// Migration 38. `dns_type` is the record type as `A` or `TXT`,
/// `dns_expect` a JSON array of the expected values in the form their
/// `Display` writes, and `resolver` `ip:port` with an IPv6 address in
/// brackets, `NULL` for the first nameserver of `/etc/resolv.conf`. The
/// name goes in `host`, which migration 37 added. The columns are `NULL`
/// on every other kind.
pub const MIGRATION: &str = "ALTER TABLE monitors ADD COLUMN dns_type TEXT;
ALTER TABLE monitors ADD COLUMN dns_expect TEXT;
ALTER TABLE monitors ADD COLUMN resolver TEXT;";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "ALTER TABLE monitors DROP COLUMN resolver; ALTER TABLE monitors DROP COLUMN dns_expect; ALTER TABLE monitors DROP COLUMN dns_type;";

/// A DNS monitor's target as `davy monitor list` shows it, `name type`, in
/// SQL over the columns of `monitors`. `NULL` for every other kind.
pub const TARGET_SQL: &str = "CASE WHEN kind='dns' THEN host||' '||dns_type END";

/// `name type` as [`TARGET_SQL`] writes it.
#[must_use]
pub fn written(name: &DnsName, record: RecordType) -> String {
    format!("{} {}", name.as_str(), record.as_str())
}

/// Stores the type, expected values and resolver of a DNS check in
/// monitor `id`'s row, or clears them for a monitor of another kind. The
/// name is stored by `tcp_store::write`, as it owns `host`.
pub(super) fn write(c: &Connection, id: i64, target: &Target) -> Result<()> {
    let (record, expect, resolver) = match target {
        Target::Dns {
            record,
            expect,
            resolver,
            ..
        } => {
            let values: Vec<String> = expect.iter().map(ToString::to_string).collect();
            (
                Some(record.as_str()),
                Some(serde_json::to_string(&values)?),
                resolver.map(|r| r.to_string()),
            )
        }
        Target::Http(_) | Target::Heartbeat { .. } | Target::Tcp { .. } => (None, None, None),
    };
    c.execute(
        "UPDATE monitors SET dns_type=?2,dns_expect=?3,resolver=?4 WHERE id=?1",
        params![id, record, expect, resolver],
    )?;
    Ok(())
}

/// Monitor `id`'s target as its row holds it now. None when the monitor is
/// gone, is not a DNS check or belongs to a project being removed. A row
/// whose name, type, expected values, resolver or timeout does not parse,
/// or is not in the form [`write`] stores, is [`ReadError::Unreadable`],
/// with an error naming the column and no value.
pub fn read(c: &Connection, id: i64) -> Result<Option<Target>, ReadError> {
    type Columns = (
        rusqlite::Result<String>,
        rusqlite::Result<String>,
        rusqlite::Result<Option<String>>,
        rusqlite::Result<Option<String>>,
        rusqlite::Result<i64>,
    );
    let database = |e: rusqlite::Error| ReadError::Database(e.into());
    // Each value converts on its own inside the query, so a value of the
    // wrong type stays apart from a failure of SQLite.
    let row: Option<Columns> = c
        .prepare_cached(
            "SELECT host,dns_type,dns_expect,resolver,timeout_s FROM monitors
             WHERE id=?1 AND kind='dns' AND project_id NOT IN (SELECT id FROM removed_projects)",
        )
        .map_err(database)?
        .query_row([id], |r| {
            Ok((r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        })
        .optional()
        .map_err(database)?;
    let Some((name, record, expect, resolver, timeout)) = row else {
        return Ok(None);
    };
    let fail = |column: &str| {
        ReadError::Unreadable(anyhow::anyhow!(
            "DNS monitor {id}: the column {column} holds no valid value"
        ))
    };
    let name = name
        .ok()
        .and_then(|s| DnsName::parse(&s).ok().filter(|n| n.as_str() == s))
        .ok_or_else(|| fail("host"))?;
    let record = record
        .ok()
        .and_then(|s| RecordType::parse(&s).ok().filter(|t| t.as_str() == s))
        .ok_or_else(|| fail("dns_type"))?;
    let expect = expect
        .map_err(|_not_text| fail("dns_expect"))?
        .map_or_else(|| Some(Vec::new()), |s| stored_values(record, &s))
        .ok_or_else(|| fail("dns_expect"))?;
    let resolver = resolver
        .map_err(|_not_text| fail("resolver"))?
        .map(|s| stored_resolver(&s).ok_or_else(|| fail("resolver")))
        .transpose()?;
    let timeout = timeout
        .ok()
        .and_then(|s| u64::try_from(s).ok())
        .map(Duration::from_secs)
        .filter(|t| (Duration::from_secs(1)..=super::MAX_TIMEOUT).contains(t))
        .ok_or_else(|| fail("timeout_s"))?;
    Ok(Some(Target::Dns {
        name,
        record,
        expect,
        resolver,
        timeout,
    }))
}

/// The values of a `dns_expect` JSON array, each in the form [`write`]
/// stores it. A TXT value is read without the limit on what a person
/// writes, as its escaped form may be longer than the bytes it stands for.
pub(super) fn stored_values(record: RecordType, json: &str) -> Option<Vec<DnsValue>> {
    let values: Vec<String> = serde_json::from_str(json).ok()?;
    if values.len() > MAX_DNS_VALUES {
        return None;
    }
    values
        .iter()
        .map(|s| {
            let value = match record {
                RecordType::Txt => DnsValue::Txt(Printable::parse(s).ok()?),
                _ => DnsValue::parse(record, s).ok()?,
            };
            (value.to_string() == *s).then_some(value)
        })
        .collect()
}

/// A resolver in the form [`write`] stores it.
pub fn stored_resolver(stored: &str) -> Option<SocketAddr> {
    dns::parse_resolver(stored)
        .ok()
        .filter(|r| r.to_string() == stored)
}
