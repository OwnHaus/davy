//! The DNS part of `davy monitor edit`: the stored columns of a DNS check,
//! and the check with an edit applied ("Shared rules for the new kinds" in
//! `docs/design.md`).

use super::{Edit, kept};
use crate::monitor::{
    MAX_TIMEOUT, Target,
    dns::{DnsValue, RecordType},
    dns_store::{stored_resolver, stored_values},
    name::DnsName,
};
use anyhow::{Result, anyhow, bail};
use rusqlite::Row;
use std::{net::SocketAddr, time::Duration};

/// The columns of a stored DNS check. A value of the wrong type reads as
/// missing, so an edit can replace the column that holds it.
pub(super) struct Raw {
    name: Option<String>,
    record: Option<String>,
    expect: Column,
    resolver: Column,
    timeout: Option<i64>,
}

/// A text column that may be NULL, as `dns_expect` and `resolver` are.
enum Column {
    Null,
    Text(String),
    /// A value of another type than text.
    Wrong,
}

impl Column {
    fn at(r: &Row<'_>, index: usize) -> Self {
        match r.get::<_, Option<String>>(index) {
            Ok(None) => Self::Null,
            Ok(Some(text)) => Self::Text(text),
            Err(_wrong_type) => Self::Wrong,
        }
    }
}

impl Raw {
    /// The name in `host` at index `host`, the columns `dns_type`,
    /// `dns_expect` and `resolver` of `r` from index `first`, and
    /// `timeout_s` at index `timeout`.
    pub(super) fn at(r: &Row<'_>, host: usize, first: usize, timeout: usize) -> Self {
        Self {
            name: r.get(host).ok().flatten(),
            record: r.get(first).ok().flatten(),
            expect: Column::at(r, first + 1),
            resolver: Column::at(r, first + 2),
            timeout: r.get(timeout).ok().flatten(),
        }
    }

    fn name(&self, id: i64) -> Result<DnsName> {
        self.name
            .as_deref()
            .and_then(|s| DnsName::parse(s).ok().filter(|n| n.as_str() == s))
            .ok_or_else(|| anyhow!("DNS monitor {id} has no valid name"))
    }

    fn record(&self, id: i64) -> Result<RecordType> {
        self.record
            .as_deref()
            .and_then(|s| RecordType::parse(s).ok().filter(|t| t.as_str() == s))
            .ok_or_else(|| anyhow!("DNS monitor {id} has no valid record type"))
    }

    fn expect(&self, id: i64, record: RecordType) -> Result<Vec<DnsValue>> {
        match &self.expect {
            Column::Null => Some(Vec::new()),
            Column::Text(json) => stored_values(record, json),
            Column::Wrong => None,
        }
        .ok_or_else(|| anyhow!("DNS monitor {id} has no valid expected values"))
    }

    fn resolver(&self, id: i64) -> Result<Option<SocketAddr>> {
        match &self.resolver {
            Column::Null => Ok(None),
            Column::Text(s) => stored_resolver(s)
                .map(Some)
                .ok_or_else(|| anyhow!("DNS monitor {id} has no valid resolver")),
            Column::Wrong => bail!("DNS monitor {id} has no valid resolver"),
        }
    }

    /// Whether the row holds expected values, or ones that do not read.
    fn expects(&self) -> bool {
        match &self.expect {
            Column::Null => false,
            Column::Text(json) => {
                serde_json::from_str::<Vec<String>>(json).map_or(true, |v| !v.is_empty())
            }
            Column::Wrong => true,
        }
    }

    fn timeout(&self, id: i64) -> Result<Duration> {
        self.timeout
            .and_then(|s| u64::try_from(s).ok())
            .map(Duration::from_secs)
            .filter(|t| (Duration::from_secs(1)..=MAX_TIMEOUT).contains(t))
            .ok_or_else(|| anyhow!("DNS monitor {id} has no valid timeout"))
    }
}

/// The stored DNS check `raw` of monitor `id` with `e` applied. What the
/// edit does not name stays as stored. An HTTP, heartbeat or TCP flag is
/// refused, as a monitor keeps its kind.
pub(super) fn merged(id: i64, raw: &Raw, e: &Edit) -> Result<Target> {
    for (changes, what, kind) in [
        (
            e.changes_request(),
            "has no URL, request or keyword",
            "an HTTP check",
        ),
        (
            e.changes_heartbeat(),
            "has no grace period or slug",
            "a heartbeat",
        ),
        (e.changes_tcp(), "takes no --tcp or --tls", "a TCP check"),
    ] {
        if changes {
            bail!(
                "monitor {id} is a DNS check, so it {what}. \
                 A monitor keeps its kind: add {kind} and remove this one"
            );
        }
    }
    let name = match &e.dns {
        Some(name) => name.clone(),
        None => kept(raw.name(id), "--dns")?,
    };
    let record = match e.record {
        Some(record) => record,
        None => kept(raw.record(id), "--type")?,
    };
    let expect = match &e.dns_expect {
        Some(values) => {
            let values: Vec<&str> = values.iter().map(String::as_str).collect();
            DnsValue::parse_all(record, &values).map_err(anyhow::Error::msg)?
        }
        // Values written for one type would read as another, an address as
        // the text of a TXT record.
        None if e.record.is_some() && raw.record(id).ok() != Some(record) && raw.expects() => {
            bail!(
                "monitor {id} expects values of another record type. Give --expect with --type, \
                 or --no-expect"
            );
        }
        None => kept(raw.expect(id, record), "--expect or --no-expect")?,
    };
    let resolver = match e.resolver {
        Some(resolver) => resolver,
        None => kept(raw.resolver(id), "--resolver or --no-resolver")?,
    };
    let timeout = match e.timeout {
        Some(timeout) => timeout,
        None => kept(raw.timeout(id), "--timeout")?,
    };
    Ok(Target::Dns {
        name,
        record,
        expect,
        resolver,
        timeout,
    })
}
