//! When a monitor warns that its certificate or its domain expires ("TLS
//! certificate expiry" and "Domain expiry" in `docs/design.md`).

use super::name::{DomainName, Host};
use std::time::Duration;

/// How long before `notAfter` a certificate warns by default.
pub const DEFAULT_TLS: Duration = Duration::from_hours(14 * 24);
/// How long before its registration ends a domain warns by default.
pub const DEFAULT_DOMAIN: Duration = Duration::from_hours(30 * 24);
/// The warning thresholds a monitor may set.
pub const THRESHOLDS: (Duration, Duration) =
    (Duration::from_hours(24), Duration::from_hours(90 * 24));

/// The thresholds of a monitor's warnings. `None` is off. Only
/// [`Expiry::new`] builds one, so the domain always covers the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expiry {
    tls: Option<Duration>,
    domain: Option<(DomainName, Duration)>,
}

impl Expiry {
    /// Each threshold is 1 to 90 days, and the domain is the monitor's
    /// host or a parent of it. A host that is an IP address takes no
    /// domain. `host` is `None` when the host of an HTTP monitor's URL is
    /// not a DNS name (see `Host::of_url`), and such a monitor takes no
    /// domain either.
    pub fn new(
        tls: Option<Duration>,
        domain: Option<(DomainName, Duration)>,
        host: Option<&Host>,
    ) -> Result<Self, String> {
        let (low, high) = THRESHOLDS;
        let within = |d: Duration| (low..=high).contains(&d);
        if tls.is_some_and(|d| !within(d)) {
            return Err("the TLS expiry warning is 1 to 90 days ahead".into());
        }
        if let Some((name, threshold)) = &domain {
            if !within(*threshold) {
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
                    return Err(format!(
                        "{name} is not {host} or a parent of it, name a parent or drop it with --no-domain"
                    ));
                }
                Some(Host::Name(_)) => {}
            }
        }
        Ok(Self { tls, domain })
    }

    pub fn tls(&self) -> Option<Duration> {
        self.tls
    }

    pub fn domain(&self) -> Option<(&DomainName, Duration)> {
        self.domain
            .as_ref()
            .map(|(name, threshold)| (name, *threshold))
    }
}
