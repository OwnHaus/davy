//! The domain part of `davy monitor edit` ("Domain expiry" and "Shared
//! rules for the new kinds" in `docs/design.md`).

use super::{Edit, kept};
use crate::monitor::{NewMonitor, Target, domain_store, expiry::DEFAULT_DOMAIN, name::DomainName};
use anyhow::{Result, anyhow, bail};
use rusqlite::Connection;

/// `m`, merged from monitor `id`, with the domain the edit leaves: the one
/// given, or the stored one, which the edited host must still fall under,
/// or the refusal names `--no-domain`. A threshold given applies to either,
/// and a new domain otherwise keeps the stored threshold, or takes 30 days
/// when none was stored. A heartbeat takes none of the domain flags.
pub(super) fn merged(c: &Connection, id: i64, m: NewMonitor, e: &Edit) -> Result<NewMonitor> {
    if matches!(m.target, Target::Heartbeat { .. }) && e.changes_domain() {
        bail!(
            "monitor {id} is a heartbeat, which has no host, so it takes no --domain, \
             --domain-expiry or --no-domain"
        );
    }
    let domain = match (&e.domain, e.domain_expiry) {
        (Some(None), _) => return Ok(m),
        (Some(Some(name)), Some(threshold)) => (name.clone(), threshold),
        (given, threshold) => {
            let stored = kept(
                domain_store::stored(c, id),
                "--domain with --domain-expiry, or --no-domain,",
            )?;
            match (given, stored) {
                (Some(Some(name)), stored) => (
                    name.clone(),
                    stored.map_or(Some(DEFAULT_DOMAIN), |(_, threshold)| threshold),
                ),
                (_, None) if threshold.is_some() => bail!(
                    "monitor {id} names no domain, so it takes no --domain-expiry. Give --domain \
                     with it"
                ),
                (_, None) => return Ok(m),
                (_, Some((name, stored))) => {
                    let name = kept(
                        DomainName::parse(&name).map_err(anyhow::Error::msg),
                        "--domain or --no-domain",
                    )?;
                    return m
                        .with_domain(Some((name.clone(), threshold.unwrap_or(stored))))
                        .map_err(|e| anyhow!("{e}. Drop {name} with --no-domain"));
                }
            }
        }
    };
    m.with_domain(Some(domain)).map_err(anyhow::Error::msg)
}
