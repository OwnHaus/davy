//! The domain part of the doctor check `expiry`: each monitor whose domain
//! is at or past its warning point, with the days left, each domain with
//! no data from its registry, each domain whose lookups have failed for
//! more than 3 days, with the last error, and a bootstrap older than 14
//! days or never fetched, all while a monitor names a domain. Doctor reads
//! what the RDAP task of `davy serve` stored, so it asks no registry.

use crate::alert::{Expiring, What};
use crate::event::Timestamp;
use crate::monitor::{domain_store, expiry, expiry::Registration, rdap_store};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use std::time::Duration;

/// Failed lookups warn once they have failed for longer than this.
const FAILING_MS: Timestamp = 3 * rdap_store::DAY_MS;
/// A bootstrap older than this warns.
const BOOTSTRAP_MS: Timestamp = 14 * rdap_store::DAY_MS;

/// A monitor of a live project that names a domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Naming {
    pub id: i64,
    pub name: String,
    pub domain: String,
    /// How long before the registration ends it warns, `None` for off.
    pub warn: Option<Duration>,
}

/// What the RDAP task stored of a domain a monitor names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Looked {
    pub name: String,
    pub registration: Registration,
    /// The date of the last answer, kept while lookups fail.
    pub expires_at: Option<Timestamp>,
    /// The last answer, or the first failure of the failures in a row.
    pub checked_at: Option<Timestamp>,
}

/// The domains doctor judges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Domains {
    pub monitors: Vec<Naming>,
    pub looked: Vec<Looked>,
    pub bootstrap_at: Option<Timestamp>,
}

/// What the domains add to the check: warnings with their fixes, or the
/// detail of an ok check. Empty while no monitor names a domain.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Part {
    pub warnings: Vec<String>,
    pub fixes: Vec<&'static str>,
    pub detail: Option<String>,
}

/// The monitors of live projects that name a domain, by id, the rows of
/// their domains, by name, and the time of the bootstrap.
pub(super) fn read(c: &Connection) -> Result<Domains> {
    let live = "project_id NOT IN (SELECT id FROM removed_projects)";
    let monitors = c
        .prepare(&format!(
            "SELECT id,name,domain,domain_expiry_s FROM monitors
             WHERE domain IS NOT NULL AND {live} ORDER BY id"
        ))?
        .query_map([], |r| {
            let secs: Option<i64> = r.get(3)?;
            Ok(Naming {
                id: r.get(0)?,
                name: r.get(1)?,
                domain: r.get(2)?,
                warn: secs.and_then(|s| u64::try_from(s).ok().map(Duration::from_secs)),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let looked = c
        .prepare(&format!(
            "SELECT name,state,expires_at,checked_at,error FROM rdap_domains
             WHERE name IN (SELECT domain FROM monitors WHERE {live}) ORDER BY name"
        ))?
        .query_map([], |r| {
            let state: Option<String> = r.get(1)?;
            Ok(Looked {
                name: r.get(0)?,
                registration: domain_store::registration(state.as_deref(), r.get(2)?, r.get(4)?),
                expires_at: r.get(2)?,
                checked_at: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let bootstrap_at = c
        .query_row(
            "SELECT fetched_at FROM rdap_bootstrap WHERE id=1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(Domains {
        monitors,
        looked,
        bootstrap_at,
    })
}

/// The part of `domains` at `now`.
pub(super) fn check(domains: &Domains, now: Timestamp) -> Part {
    if domains.monitors.is_empty() {
        return Part::default();
    }
    let mut part = Part::default();
    let mut warn = |lines: Vec<String>, fix: &'static str| {
        if !lines.is_empty() {
            part.warnings.extend(lines);
            part.fixes.push(fix);
        }
    };
    warn(
        near(domains, now),
        "renew each domain named at its registrar, or check that it renews on auto-renew; \
         the next lookup reads the new date within a day",
    );
    warn(
        no_data(domains),
        "a domain without data warns of nothing: name the registered domain with \
         davy monitor edit ID --domain NAME, or watch its date at the registrar",
    );
    warn(
        failing(domains, now),
        "check that davy serve reaches the registry over HTTPS; it asks again by its backoff",
    );
    warn(
        bootstrap(domains, now),
        "check that davy serve runs with --unstable-uptime and reaches data.iana.org over HTTPS",
    );
    if part.warnings.is_empty() {
        part.detail = Some(nearest(domains, now));
    }
    part
}

/// A monitor's dated domain, with the date the task last read for it.
fn dated(domains: &Domains) -> impl Iterator<Item = (&Naming, Duration, Timestamp)> {
    domains.monitors.iter().filter_map(|m| {
        let warn = m.warn?;
        let row = domains.looked.iter().find(|l| l.name == m.domain)?;
        Some((m, warn, row.expires_at?))
    })
}

fn text(m: &Naming, expires_at: Timestamp, now: Timestamp) -> String {
    let expiring = Expiring {
        monitor: m.id,
        name: m.name.clone(),
        what: What::Domain,
        subject: m.domain.clone(),
        expires_at,
    };
    format!("monitor {} ({}): {}", m.id, m.name, expiring.text(now))
}

/// Each monitor whose domain is at or past its warning point.
fn near(domains: &Domains, now: Timestamp) -> Vec<String> {
    dated(domains)
        .filter(|(_, warn, at)| expiry::domain_stage(*at, *warn, now) != expiry::Stage::Fine)
        .map(|(m, _, at)| text(m, at, now))
        .collect()
}

/// Each domain with no data, or that its registry does not know.
fn no_data(domains: &Domains) -> Vec<String> {
    domains
        .looked
        .iter()
        .filter(|l| {
            matches!(
                l.registration,
                Registration::NoData | Registration::Unknown(_)
            )
        })
        .map(|l| format!("domain {}: {}", l.name, l.registration))
        .collect()
}

/// Each domain whose lookups have failed for more than 3 days.
fn failing(domains: &Domains, now: Timestamp) -> Vec<String> {
    domains
        .looked
        .iter()
        .filter_map(|l| {
            let Registration::Failed(why) = &l.registration else {
                return None;
            };
            let since = now.saturating_sub(l.checked_at?);
            (since > FAILING_MS).then(|| {
                let days = since / rdap_store::DAY_MS;
                format!(
                    "domain {}: lookups have failed for {days} days: {why}",
                    l.name
                )
            })
        })
        .collect()
}

/// The bootstrap, when it was never fetched or is older than 14 days.
fn bootstrap(domains: &Domains, now: Timestamp) -> Vec<String> {
    match domains.bootstrap_at {
        None => vec!["the RDAP bootstrap was never fetched, so no domain is looked up".to_owned()],
        Some(at) if now.saturating_sub(at) > BOOTSTRAP_MS => vec![format!(
            "the RDAP bootstrap is {} days old",
            now.saturating_sub(at) / rdap_store::DAY_MS
        )],
        Some(_) => Vec::new(),
    }
}

/// The detail of an ok check: the nearest date a monitor warns about.
fn nearest(domains: &Domains, now: Timestamp) -> String {
    match dated(domains).min_by_key(|(m, _, at)| (*at, m.id)) {
        Some((m, _, at)) => format!(
            "every domain is before its warning point; the nearest is {}",
            text(m, at, now)
        ),
        None => "no domain a monitor warns about has a date yet".to_owned(),
    }
}

#[cfg(test)]
#[path = "doctor_expiry_domain_tests.rs"]
mod tests;
