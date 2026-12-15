//! When a monitor warns that its certificate or its domain expires ("TLS
//! certificate expiry" and "Domain expiry" in `docs/design.md`).

use super::name::{DomainName, Host};
use super::rdap::Failure;
use crate::event::Timestamp;
use std::{fmt, time::Duration};

/// How long before `notAfter` a certificate warns by default.
pub const DEFAULT_TLS: Duration = Duration::from_hours(14 * 24);
/// How long before its registration ends a domain warns by default.
pub const DEFAULT_DOMAIN: Duration = Duration::from_hours(30 * 24);
/// The warning thresholds a monitor may set.
pub const THRESHOLDS: (Duration, Duration) =
    (Duration::from_hours(24), Duration::from_hours(90 * 24));

/// Less time than this left is the last stage, which warns once more.
const LAST_MS: Timestamp = 24 * 3600 * 1000;

/// How near a certificate or a domain is to its end. `Near` and `Last`
/// are the stages 1 and 2 of `expiry_warnings`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Fine,
    /// Past the warning point.
    Near,
    /// Past the warning point, with less than a day left.
    Last,
}

impl Stage {
    /// The `stage` column of a warning, `None` for `Fine`.
    #[must_use]
    pub fn row(self) -> Option<i64> {
        match self {
            Self::Fine => None,
            Self::Near => Some(1),
            Self::Last => Some(2),
        }
    }
}

/// The warning point of a certificate valid from `valid.0` to `valid.1`:
/// `threshold` or a quarter of its lifetime before `valid.1`, whichever
/// leaves less time. A renewal at a third of the lifetime left comes
/// before it.
#[must_use]
pub fn warns_at(valid: (Timestamp, Timestamp), threshold: Duration) -> Timestamp {
    let (from, to) = valid;
    let threshold = Timestamp::try_from(threshold.as_millis()).unwrap_or(Timestamp::MAX);
    let quarter = to.saturating_sub(from).max(0) / 4;
    to.saturating_sub(threshold.min(quarter))
}

/// The stage of a certificate valid from `valid.0` to `valid.1` at `now`.
/// Less than a day left is `Last` only past the warning point, so a
/// certificate valid for under 4 days warns once, at its point.
#[must_use]
pub fn stage(valid: (Timestamp, Timestamp), threshold: Duration, now: Timestamp) -> Stage {
    if now < warns_at(valid, threshold) {
        Stage::Fine
    } else if valid.1.saturating_sub(now) < LAST_MS {
        Stage::Last
    } else {
        Stage::Near
    }
}

/// The stage of a domain whose registration ends at `expires`, at `now`:
/// past the warning point from `threshold` before it, and `Last` with less
/// than a day left or after it. A registry gives no start, so the quarter
/// of a certificate's lifetime has no part here.
#[must_use]
pub fn domain_stage(expires: Timestamp, threshold: Duration, now: Timestamp) -> Stage {
    if now < domain_warns_at(expires, threshold) {
        Stage::Fine
    } else if expires.saturating_sub(now) < LAST_MS {
        Stage::Last
    } else {
        Stage::Near
    }
}

/// The warning point of a domain whose registration ends at `expires`:
/// `threshold` before it.
#[must_use]
pub fn domain_warns_at(expires: Timestamp, threshold: Duration) -> Timestamp {
    let threshold = Timestamp::try_from(threshold.as_millis()).unwrap_or(Timestamp::MAX);
    expires.saturating_sub(threshold)
}

/// The thresholds of a monitor's warnings. `None` is off: a domain whose
/// threshold is off is still asked for and shown, and warns of nothing.
/// Only [`Expiry::new`] builds one, so the domain always covers the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expiry {
    tls: Option<Duration>,
    domain: Option<(DomainName, Option<Duration>)>,
}

impl Default for Expiry {
    /// What a new HTTP monitor starts with: a certificate warning 14 days
    /// ahead and no domain.
    fn default() -> Self {
        Self {
            tls: Some(DEFAULT_TLS),
            domain: None,
        }
    }
}

impl Expiry {
    /// Each threshold is 1 to 90 days, and the domain is the monitor's
    /// host or a parent of it. A host that is an IP address takes no
    /// domain. `host` is `None` when the host of an HTTP monitor's URL is
    /// not a DNS name (see `Host::of_url`), and such a monitor takes no
    /// domain either.
    pub fn new(
        tls: Option<Duration>,
        domain: Option<(DomainName, Option<Duration>)>,
        host: Option<&Host>,
    ) -> Result<Self, String> {
        let (low, high) = THRESHOLDS;
        let within = |d: Duration| (low..=high).contains(&d);
        if tls.is_some_and(|d| !within(d)) {
            return Err("the TLS expiry warning is 1 to 90 days ahead".into());
        }
        if let Some((name, threshold)) = &domain {
            if threshold.is_some_and(|d| !within(d)) {
                return Err("the domain expiry warning is 1 to 90 days ahead".into());
            }
            match host {
                None => return Err("the URL's host is not a DNS name, so it has no domain".into()),
                Some(Host::Ip(ip)) => {
                    return Err(format!(
                        "the host {ip} is an IP address, which has no domain"
                    ));
                }
                Some(host) if !name.covers(host) => {
                    return Err(format!("{name} is not {host} or a parent of it"));
                }
                Some(Host::Name(_)) => {}
            }
        }
        Ok(Self { tls, domain })
    }

    pub fn tls(&self) -> Option<Duration> {
        self.tls
    }

    pub fn domain(&self) -> Option<(&DomainName, Option<Duration>)> {
        self.domain
            .as_ref()
            .map(|(name, threshold)| (name, *threshold))
    }
}

/// What Davy knows of a domain's registration, a row of `rdap_domains`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Registration {
    /// Not asked for yet.
    Pending,
    /// The registration ends at this time.
    Expires(Timestamp),
    /// No RDAP service for the domain, or an answer without an expiration
    /// event. Shown, and never warned of.
    NoData,
    /// A `404`, no data that reads as `the registry does not know NAME`,
    /// the text the failure holds. Stored as `no_data` with that text in
    /// `error`.
    Unknown(Failure),
    Failed(Failure),
}

impl fmt::Display for Registration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => f.write_str("pending"),
            Self::Expires(at) => write!(f, "expires {}", crate::time::rfc3339_ms(*at)),
            Self::NoData => f.write_str("no data from the registry"),
            Self::Unknown(why) => write!(f, "{why}"),
            Self::Failed(why) => write!(f, "failed: {why}"),
        }
    }
}
