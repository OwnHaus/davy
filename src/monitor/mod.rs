//! Uptime monitors: what a monitor watches, the state it is in and how a
//! check result moves it.

pub mod cert;
pub mod cert_store;
#[cfg(test)]
mod cert_tests;
#[cfg(test)]
mod cert_warn_tests;
pub mod check;
#[cfg(test)]
mod check_tests;
pub mod checkin;
pub mod checkin_store;
#[cfg(test)]
mod checkin_store_tests;
#[cfg(test)]
mod checkin_tests;
pub mod cli;
mod cli_dns;
mod cli_domain;
mod cli_request;
#[cfg(test)]
mod cli_tests;
pub mod clients;
pub mod dns;
pub mod dns_check;
#[cfg(test)]
mod dns_check_tests;
pub mod dns_judge;
#[cfg(test)]
mod dns_judge_tests;
pub mod dns_message;
#[cfg(test)]
mod dns_message_tests;
pub mod dns_store;
#[cfg(test)]
mod dns_store_tests;
#[cfg(test)]
mod dns_testing;
#[cfg(test)]
mod dns_tests;
pub mod domain_store;
#[cfg(test)]
mod domain_store_tests;
pub mod edit;
pub mod expiry;
#[cfg(test)]
mod expiry_room_tests;
#[cfg(test)]
mod expiry_tests;
mod hold;
#[cfg(test)]
mod hold_change_tests;
#[cfg(test)]
mod hold_release_tests;
#[cfg(test)]
mod hold_tests;
pub mod http;
pub mod http_store;
#[cfg(test)]
mod http_store_tests;
#[cfg(test)]
mod http_tests;
pub mod maintenance;
pub mod maintenance_announce;
#[cfg(test)]
mod maintenance_announce_edge_tests;
#[cfg(test)]
mod maintenance_announce_follow_tests;
#[cfg(test)]
mod maintenance_announce_tests;
pub mod maintenance_cli;
#[cfg(test)]
mod maintenance_cli_edge_tests;
#[cfg(test)]
mod maintenance_cli_tests;
pub mod maintenance_list;
pub mod maintenance_store;
#[cfg(test)]
mod maintenance_store_bounds_tests;
#[cfg(test)]
mod maintenance_store_tests;
#[cfg(test)]
mod maintenance_tests;
pub mod name;
#[cfg(test)]
mod name_tests;
pub mod rdap;
#[cfg(test)]
mod rdap_lazy_tests;
pub mod rdap_store;
#[cfg(test)]
mod rdap_store_tests;
pub mod rdap_task;
#[cfg(test)]
mod rdap_task_limits_tests;
#[cfg(test)]
mod rdap_task_tests;
#[cfg(test)]
mod rdap_testing;
#[cfg(test)]
mod rdap_tests;
#[cfg(test)]
mod request_tests;
pub(crate) mod retention;
#[cfg(test)]
mod retention_tests;
pub mod schedule;
#[cfg(test)]
mod schedule_tests;
pub mod shown;
#[cfg(test)]
mod shown_edge_tests;
#[cfg(test)]
mod shown_tests;
pub mod store;
pub mod tcp;
pub mod tcp_store;
#[cfg(test)]
mod tcp_store_tests;
#[cfg(test)]
mod tcp_tests;
#[cfg(test)]
mod tcp_tls_tests;
#[cfg(test)]
mod tests;
mod tls;
#[cfg(test)]
pub(crate) mod tls_testing;
#[cfg(test)]
mod tls_tests;

pub use dns_judge::DnsFailure;
use std::{net::SocketAddr, time::Duration};
pub use tls::TlsFailure;
use url::Url;

const MAX_URL: usize = 2048;
const MAX_NAME_CHARS: usize = 100;
const MAX_KEYWORD: usize = 1000;
const HTTP_EVERY: (Duration, Duration) = (Duration::from_secs(30), Duration::from_hours(24));
const HEARTBEAT_EVERY: (Duration, Duration) = (Duration::from_mins(1), Duration::from_hours(744));
const MAX_TIMEOUT: Duration = Duration::from_mins(1);
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_GRACE: Duration = Duration::from_mins(5);
const MAX_GRACE: Duration = Duration::from_hours(24);

/// An `http` or `https` URL with a host and no user info, so a check never
/// sends a credential and the stored URL holds none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckUrl(Url);

impl CheckUrl {
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.len() > MAX_URL {
            return Err(format!("the URL is longer than {MAX_URL} bytes"));
        }
        let url = Url::parse(s).map_err(|e| format!("the URL is not valid: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("the URL must be http or https".into());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("the URL must not hold a user or password".into());
        }
        Ok(Self(url))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// True when both have the same scheme, host and port, the origin a
    /// header off the safe list is kept to.
    #[must_use]
    pub fn same_origin(&self, other: &Self) -> bool {
        self.0.origin() == other.0.origin()
    }
}

/// 32 lowercase hex characters, the credential of a heartbeat monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeartbeatToken(String);

impl HeartbeatToken {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        (s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then(|| Self(s.to_owned()))
    }

    fn random() -> Self {
        Self(uuid::Uuid::new_v4().simple().to_string())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expect {
    Status,
    Keyword(String),
    NoKeyword(String),
}

/// What a monitor watches. A heartbeat's token is made when it is stored.
/// A heartbeat with a slug also takes the SDK check-ins for that slug. A
/// TCP check connects to `host` at `port`, with a verified TLS handshake
/// when `tls`. A DNS check asks `resolver`, or the first nameserver of
/// `/etc/resolv.conf` without one, for the `record` of `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Http(http::HttpTarget),
    Heartbeat {
        grace: Duration,
        slug: Option<checkin::MonitorSlug>,
    },
    Tcp {
        host: name::Host,
        port: u16,
        tls: bool,
        timeout: Duration,
    },
    Dns {
        name: name::DnsName,
        record: dns::RecordType,
        expect: Vec<dns::DnsValue>,
        resolver: Option<SocketAddr>,
        timeout: Duration,
    },
}

/// `name` trimmed, when that is 1 to 100 characters.
fn monitor_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("the name must be 1 to {MAX_NAME_CHARS} characters"));
    }
    Ok(name.to_owned())
}

/// A monitor that passed its limits and can be stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMonitor {
    pub name: String,
    pub target: Target,
    pub every: Duration,
    /// The warnings of an HTTP monitor or a TCP monitor with TLS, and of
    /// any monitor that names a domain. `None` for a monitor that reads no
    /// certificate and names no domain.
    pub expiry: Option<expiry::Expiry>,
}

impl NewMonitor {
    /// Checks the limits in `docs/design.md`. Without `every`, an HTTP,
    /// TCP or DNS check runs every minute and a heartbeat expects a ping every
    /// hour.
    pub fn new(name: &str, target: Target, every: Option<Duration>) -> Result<Self, String> {
        let name = monitor_name(name)?;
        let within = |d: Duration, (low, high): (Duration, Duration)| (low..=high).contains(&d);
        let timed = |kind: &str, timeout: Duration| -> Result<Duration, String> {
            let every = every.unwrap_or(Duration::from_mins(1));
            if !within(every, HTTP_EVERY) {
                return Err(format!("{kind} check runs every 30s to 24h"));
            }
            if timeout < Duration::from_secs(1) || timeout > MAX_TIMEOUT || timeout >= every {
                return Err("the timeout must be 1s to 60s and shorter than the interval".into());
            }
            Ok(every)
        };
        let every = match &target {
            Target::Tcp { timeout, .. } => timed("a TCP", *timeout)?,
            Target::Dns { timeout, .. } => timed("a DNS", *timeout)?,
            Target::Http(http) => {
                let every = timed("an HTTP", http.timeout())?;
                if let Expect::Keyword(k) | Expect::NoKeyword(k) = http.expect()
                    && (k.is_empty() || k.len() > MAX_KEYWORD)
                {
                    return Err(format!("the keyword must be 1 to {MAX_KEYWORD} bytes"));
                }
                every
            }
            Target::Heartbeat { grace, .. } => {
                let every = every.unwrap_or(Duration::from_hours(1));
                if !within(every, HEARTBEAT_EVERY) {
                    return Err("a heartbeat expects a ping every 1m to 31d".into());
                }
                if *grace > MAX_GRACE {
                    return Err("the grace period must be 0s to 24h".into());
                }
                every
            }
        };
        let expiry = matches!(target, Target::Http(_) | Target::Tcp { tls: true, .. })
            .then(expiry::Expiry::default);
        Ok(Self {
            name,
            target,
            every,
            expiry,
        })
    }

    /// The monitor with a certificate warning `tls` ahead of `notAfter`,
    /// or none, in place of the 14 days it starts with. Only an HTTP
    /// monitor and a TCP monitor with TLS read a certificate.
    pub fn with_tls_expiry(mut self, tls: Option<Duration>) -> Result<Self, String> {
        match self.target {
            Target::Tcp { tls: false, .. } => {
                return Err(
                    "a TCP check without --tls reads no certificate, so it takes no --tls-expiry"
                        .into(),
                );
            }
            Target::Dns { .. } => {
                return Err("a DNS check reads no certificate, so it takes no --tls-expiry".into());
            }
            Target::Heartbeat { .. } => {
                return Err("a heartbeat reads no certificate, so it takes no --tls-expiry".into());
            }
            Target::Http(_) | Target::Tcp { tls: true, .. } => {}
        }
        let domain = self
            .expiry
            .as_ref()
            .and_then(expiry::Expiry::domain)
            .map(|(name, threshold)| (name.clone(), threshold));
        self.expiry = Some(expiry::Expiry::new(tls, domain, self.host().as_ref())?);
        Ok(self)
    }

    /// The monitor watching the registration of `domain`, with its warning
    /// threshold, or no domain. The domain is the monitor's host or a
    /// parent of it, and a heartbeat has none.
    pub fn with_domain(
        mut self,
        domain: Option<(name::DomainName, Option<Duration>)>,
    ) -> Result<Self, String> {
        let reads = match self.target {
            Target::Heartbeat { .. } if domain.is_some() => {
                return Err("a heartbeat has no host, so it takes no --domain".into());
            }
            Target::Http(_) | Target::Tcp { tls: true, .. } => true,
            Target::Heartbeat { .. } | Target::Tcp { .. } | Target::Dns { .. } => false,
        };
        let tls = self.expiry.as_ref().and_then(expiry::Expiry::tls);
        self.expiry = if reads || domain.is_some() {
            Some(expiry::Expiry::new(tls, domain, self.host().as_ref())?)
        } else {
            None
        };
        Ok(self)
    }

    /// The host a domain of the monitor must cover. `None` for a heartbeat,
    /// and for an HTTP monitor whose URL host is not a DNS name, as
    /// `Host::of_url` refuses `https://a*b.example/`, which the URL parser
    /// takes: such a monitor keeps its certificate warning and takes no
    /// domain.
    #[must_use]
    pub fn host(&self) -> Option<name::Host> {
        match &self.target {
            Target::Http(http) => name::Host::of_url(http.url()).ok(),
            Target::Tcp { host, .. } => Some(host.clone()),
            Target::Dns { name, .. } => Some(name::Host::Name(name.clone())),
            Target::Heartbeat { .. } => None,
        }
    }
}

/// Why a check failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    Timeout,
    Connect(String),
    Status(u16),
    KeywordMissing,
    KeywordFound,
    NotPublic,
    /// The TLS handshake of an HTTP or TCP check failed, such as on a
    /// certificate the verifier refused.
    Tls(TlsFailure),
    /// A heartbeat got no ping within its period and grace.
    Late,
    /// A heartbeat got a ping to `/fail`.
    Failed,
    /// A monitor that takes check-ins got none by its expected time.
    Missed,
    /// A run started by an `in_progress` check-in did not end within its
    /// maximum runtime, in minutes.
    TimedOut(u64),
    /// An HTTP check got a redirect it does not follow.
    Redirect(RedirectFailure),
    /// The row of an HTTP monitor holds a request Davy cannot read, so no
    /// request went out.
    Unreadable,
    /// A DNS reply answered the query, and its answer is down.
    Dns(DnsFailure),
}

/// Why an HTTP check did not follow a redirect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RedirectFailure {
    /// A monitor that sends credentials follows only within its origin.
    OtherOrigin,
    /// `POST`, `PUT`, `PATCH` and `DELETE` never follow, as each would
    /// repeat or change its effect at a URL the operator did not name.
    Method(http::Method),
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("timeout"),
            Self::Connect(e) => write!(f, "connection failed: {e}"),
            Self::Status(s) => write!(f, "HTTP {s}"),
            Self::KeywordMissing => f.write_str("keyword missing"),
            Self::KeywordFound => f.write_str("keyword found"),
            Self::NotPublic => f.write_str("address is not public"),
            Self::Tls(failure) => write!(f, "TLS failed: {failure}"),
            Self::Late => f.write_str("no ping in time"),
            Self::Failed => f.write_str("failure ping"),
            Self::Missed => f.write_str("missed check-in"),
            Self::TimedOut(minutes) => write!(f, "run timed out after {minutes} min"),
            Self::Redirect(RedirectFailure::OtherOrigin) => {
                f.write_str("redirect to another origin, not followed with credentials")
            }
            Self::Redirect(RedirectFailure::Method(m)) => {
                write!(f, "redirect not followed for {}", m.as_str())
            }
            Self::Unreadable => f.write_str("stored request cannot be read"),
            Self::Dns(failure) => failure.fmt(f),
        }
    }
}

impl Reason {
    /// A heartbeat's grace period is its confirmation, so its failures open an
    /// incident without a second check.
    fn confirmed(&self) -> bool {
        matches!(
            self,
            Self::Late | Self::Failed | Self::Missed | Self::TimedOut(_)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Up,
    Down(Reason),
}

/// `Down` means the monitor has an open incident. The incident itself is a
/// row, so its ID lives there and not here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum State {
    Pending,
    Up,
    Failing,
    Down,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Opened(Reason),
    Resolved,
}

impl State {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Up => "up",
            Self::Failing => "failing",
            Self::Down => "down",
        }
    }

    /// One failed HTTP check only moves a monitor to `Failing`. A second in a
    /// row opens an incident, and one success closes it.
    #[must_use]
    pub fn next(self, outcome: Outcome) -> (Self, Option<Change>) {
        match (self, outcome) {
            (Self::Down, Outcome::Up) => (Self::Up, Some(Change::Resolved)),
            (_, Outcome::Up) => (Self::Up, None),
            (Self::Down, Outcome::Down(_)) => (Self::Down, None),
            (Self::Failing, Outcome::Down(reason)) => (Self::Down, Some(Change::Opened(reason))),
            (_, Outcome::Down(reason)) if reason.confirmed() => {
                (Self::Down, Some(Change::Opened(reason)))
            }
            (Self::Pending | Self::Up, Outcome::Down(_)) => (Self::Failing, None),
        }
    }
}

#[cfg(test)]
#[path = "security_tests.rs"]
mod security_tests;
