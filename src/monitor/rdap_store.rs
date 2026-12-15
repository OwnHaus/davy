//! The rows of the RDAP task ("Domain expiry" in `docs/design.md`): what
//! it reads to pick its next request, what the writer stores of each
//! answer, the cadence and backoff that answer sets, and the domain
//! warnings it sends through `expiry_warnings`.

use super::cert_store::KEPT_MS;
use super::expiry::{Registration, domain_stage};
use super::name::DomainName;
use super::rdap;
use crate::{
    alert::{Expiring, Notice, What},
    event::Timestamp,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::time::Duration;

const HOUR_MS: Timestamp = 3600 * 1000;
pub const DAY_MS: Timestamp = 24 * HOUR_MS;
/// How long a domain with no data waits before it is asked again.
pub const NO_DATA_MS: Timestamp = 7 * DAY_MS;
/// How old the bootstrap gets before it is fetched again.
pub const BOOTSTRAP_EVERY_MS: Timestamp = 7 * DAY_MS;
/// The waits after the first to fifth failure in a row; later ones wait a
/// day.
const BACKOFF_HOURS: [Timestamp; 5] = [1, 2, 4, 8, 16];
/// The shortest and the longest wait a `Retry-After` sets. Under a minute
/// is read as a minute, so a registry cannot make the task ask every 2 s.
const RETRY_AFTER_MS: (Timestamp, Timestamp) = (60 * 1000, DAY_MS);
/// How far into the last day before a date the lookup that warns of it
/// comes.
const INTO_LAST_DAY_MS: Timestamp = 60 * 1000;
/// The most rows of domains no monitor names that one sweep deletes.
const SWEEP_ROWS: i64 = 1000;

/// What the RDAP task hands the writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Write {
    /// A bootstrap fetched at `at`, as the pairs of
    /// [`rdap::Bootstrap::pairs`], which replace those stored.
    Bootstrap {
        at: Timestamp,
        pairs: Vec<(String, String)>,
    },
    /// What the registry said of domain `name` when asked at `at`, with the
    /// wait of a `Retry-After` on a `429`.
    Domain {
        name: String,
        at: Timestamp,
        registration: Registration,
        retry_after: Option<Duration>,
    },
}

/// Stores `write` in the writer's transaction.
pub fn apply(c: &Connection, write: &Write) -> Result<()> {
    match write {
        Write::Bootstrap { at, pairs } => {
            c.execute("DELETE FROM rdap_services", [])?;
            let mut insert =
                c.prepare_cached("INSERT OR IGNORE INTO rdap_services(entry,url) VALUES(?1,?2)")?;
            for (entry, url) in pairs.iter().take(rdap::MAX_BOOTSTRAP_ENTRIES) {
                insert.execute(params![entry, url])?;
            }
            c.execute(
                "INSERT INTO rdap_bootstrap(id,fetched_at) VALUES(1,?1)
                 ON CONFLICT(id) DO UPDATE SET fetched_at=excluded.fetched_at",
                [at],
            )?;
            Ok(())
        }
        Write::Domain {
            name,
            at,
            registration,
            retry_after,
        } => {
            if looked(c, name, *at, registration, *retry_after)? && !warn(c, name, *at)? {
                c.execute(
                    "UPDATE rdap_domains SET next_at=min(next_at,?2) WHERE name=?1",
                    params![name, at.saturating_add(HOUR_MS)],
                )?;
            }
            Ok(())
        }
    }
}

/// When a domain is asked again after its `failures`-th failure in a row,
/// counted from 1.
#[must_use]
pub fn backoff(failures: i64) -> Timestamp {
    usize::try_from(failures.saturating_sub(1))
        .ok()
        .and_then(|at| BACKOFF_HOURS.get(at))
        .map_or(DAY_MS, |hours| hours * HOUR_MS)
}

/// The wait a `Retry-After` of `wait` sets, a minute to a day.
#[must_use]
pub fn retry_after(wait: Duration) -> Timestamp {
    let (low, high) = RETRY_AFTER_MS;
    Timestamp::try_from(wait.as_millis())
        .unwrap_or(Timestamp::MAX)
        .clamp(low, high)
}

/// Writes an answer into the row of `name`. False when the row is gone,
/// as the sweep deleted it while the request ran. An answer, a date, no
/// data or a `404`, clears the failures and sets `checked_at` to `at`. No
/// data keeps a stored date that is still ahead, as a registry may leave
/// the event out for a while, and then asks again in a day rather than a
/// week. A failure counts one more, keeps the date of an earlier answer,
/// and sets `checked_at` to `at` only when it starts a run of failures, so
/// doctor can tell how long the lookups have failed. A known date moves a
/// lookup the cadence or the backoff sets to [`last_day`].
fn looked(
    c: &Connection,
    name: &str,
    at: Timestamp,
    registration: &Registration,
    wait: Option<Duration>,
) -> Result<bool> {
    let Some((failures, known)) = c
        .query_row(
            "SELECT failures,expires_at FROM rdap_domains WHERE name=?1",
            [name],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Timestamp>>(1)?)),
        )
        .optional()?
    else {
        return Ok(false);
    };
    let ahead = known.filter(|&expires| expires > at);
    let no_data = |error: Option<&'_ str>| {
        let next = last_day(ahead.map_or(NO_DATA_MS, |_| DAY_MS), ahead, at);
        ("no_data", ahead, next, 0, error.map(str::to_owned))
    };
    let (state, expires, next, failures, error) = match registration {
        Registration::Expires(expires) => {
            let next = last_day(DAY_MS, Some(*expires), at);
            ("ok", Some(*expires), next, 0, None)
        }
        Registration::NoData => no_data(None),
        Registration::Unknown(why) => no_data(Some(why.as_str())),
        Registration::Failed(why) => {
            let failures = failures.saturating_add(1);
            let next = wait.map_or_else(|| last_day(backoff(failures), known, at), retry_after);
            (
                "failed",
                known,
                next,
                failures,
                Some(why.as_str().to_owned()),
            )
        }
        Registration::Pending => return Ok(false),
    };
    let written = c.execute(
        "UPDATE rdap_domains SET state=?2,expires_at=?3,
         checked_at=CASE WHEN ?2='failed' AND state='failed' THEN checked_at ELSE ?4 END,
         next_at=?5,failures=?6,error=?7 WHERE name=?1",
        params![
            name,
            state,
            expires,
            at,
            at.saturating_add(next),
            failures,
            error
        ],
    )?;
    Ok(written == 1)
}

/// `wait` from `at`, or less, so that a lookup comes a minute into the
/// last day before `expires`, when the warning "within a day" is due,
/// while that minute is still ahead.
fn last_day(wait: Timestamp, expires: Option<Timestamp>, at: Timestamp) -> Timestamp {
    let Some(expires) = expires else {
        return wait;
    };
    let until = expires
        .saturating_sub(DAY_MS)
        .saturating_add(INTO_LAST_DAY_MS)
        .saturating_sub(at);
    if until > 0 { wait.min(until) } else { wait }
}

/// Sends `monitor.expiring` for domain `name` when its stored date is, at
/// `at`, past the warning point of a monitor that names it, once per
/// project, domain and stage, as [`super::cert_store::warn`] does for a
/// certificate. In each project the monitor with the earliest warning
/// point comes first, and a stage another monitor of the project already
/// warned of for this date sends nothing. Monitors whose warning is off,
/// projects being removed and a date [`KEPT_MS`] or more past send
/// nothing: the sweep deletes the warnings of such a date, so they would
/// send again on every lookup. A warning a channel has no room for writes
/// nothing and makes it false, so the lookup comes again within an hour
/// and sends it then.
fn warn(c: &Connection, name: &str, at: Timestamp) -> Result<bool> {
    let expires: Option<Timestamp> = c
        .query_row(
            "SELECT expires_at FROM rdap_domains WHERE name=?1",
            [name],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(expires) = expires.filter(|&expires| at.saturating_sub(expires) < KEPT_MS) else {
        return Ok(true);
    };
    let monitors: Vec<(i64, i64, String, i64)> = c
        .prepare_cached(
            "SELECT id,project_id,name,domain_expiry_s FROM monitors
             WHERE domain=?1 AND domain_expiry_s>0
             AND project_id NOT IN (SELECT id FROM removed_projects)
             ORDER BY domain_expiry_s DESC,id",
        )?
        .query_map([name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut sent = true;
    for (id, project, monitor, secs) in monitors {
        let threshold = Duration::from_secs(secs.cast_unsigned());
        let Some(last) = domain_stage(expires, threshold, at).row() else {
            continue;
        };
        if super::cert_store::warned(c, project, "domain", name, last, expires)? {
            continue;
        }
        let notice = Notice::MonitorExpiring(Expiring {
            monitor: id,
            name: monitor,
            what: What::Domain,
            subject: name.to_owned(),
            expires_at: expires,
        });
        if !crate::alert::store::room(c, project, &notice)? {
            sent = false;
            continue;
        }
        for stage in 1..=last {
            c.execute(
                "INSERT INTO expiry_warnings(project_id,what,subject,stage,not_after_low,not_after_high)
                 VALUES(?1,'domain',?2,?3,?4,?4)
                 ON CONFLICT(project_id,what,subject,stage) DO UPDATE
                 SET not_after_low=min(not_after_low,?4),not_after_high=max(not_after_high,?4)
                 WHERE ?4 NOT BETWEEN not_after_low AND not_after_high",
                params![project, name, stage, expires],
            )?;
        }
        crate::alert::store::notify(c, project, &notice, at)?;
    }
    Ok(sent)
}

/// Deletes up to 1,000 rows of domains no monitor names, through
/// `monitors_domain`.
pub(super) fn sweep(c: &Connection) -> Result<()> {
    c.execute(
        "DELETE FROM rdap_domains WHERE rowid IN (SELECT rowid FROM rdap_domains d
         WHERE NOT EXISTS(SELECT 1 FROM monitors m WHERE m.domain=d.name) LIMIT ?1)",
        [SWEEP_ROWS],
    )?;
    Ok(())
}

/// Whether a monitor of a project not being removed names a domain, so
/// the task has work and may fetch the bootstrap.
pub fn wanted(c: &Connection) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM monitors WHERE domain IS NOT NULL
         AND project_id NOT IN (SELECT id FROM removed_projects))",
        [],
        |r| r.get(0),
    )?)
}

/// When the stored bootstrap was fetched, `None` before the first.
pub fn bootstrap_at(c: &Connection) -> Result<Option<Timestamp>> {
    Ok(c.query_row(
        "SELECT fetched_at FROM rdap_bootstrap WHERE id=1",
        [],
        |r| r.get(0),
    )
    .optional()?)
}

/// The `n` domains asked for soonest that a monitor of a project not
/// being removed names, as stored, each with when it is due, soonest
/// first.
pub fn due(c: &Connection, n: usize) -> Result<Vec<(String, Timestamp)>> {
    Ok(c.prepare_cached(
        "SELECT name,next_at FROM rdap_domains d WHERE EXISTS(SELECT 1 FROM monitors m
         WHERE m.domain=d.name AND m.project_id NOT IN (SELECT id FROM removed_projects))
         ORDER BY next_at,name LIMIT ?1",
    )?
    .query_map([i64::try_from(n).unwrap_or(i64::MAX)], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?
    .collect::<rusqlite::Result<_>>()?)
}

/// The URL that asks for `name`, from the service of the longest entry in
/// `rdap_services` it ends in. `None` when no entry matches, or the
/// entry's URL no longer passes the rules of the bootstrap.
pub fn url(c: &Connection, name: &DomainName) -> Result<Option<url::Url>> {
    let mut q = c.prepare_cached("SELECT url FROM rdap_services WHERE entry=?1")?;
    for suffix in rdap::suffixes(name) {
        if let Some(service) = q
            .query_row([suffix], |r| r.get::<_, String>(0))
            .optional()?
        {
            return Ok(rdap::domain_url(&service, name));
        }
    }
    Ok(None)
}
