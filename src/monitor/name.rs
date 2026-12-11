//! The names a monitor checks. A DNS name, a host and a registered domain.

use super::CheckUrl;
use std::{fmt, net::IpAddr};

/// Characters of a DNS name, the DNS limit.
pub const MAX_DNS_NAME: usize = 253;
/// Characters of one label of a DNS name.
pub const MAX_LABEL: usize = 63;
/// Bytes of a name before IDNA, so a long input costs nothing to refuse.
const MAX_INPUT: usize = 1024;

/// A DNS name of 1 to [`MAX_DNS_NAME`] characters in labels of 1 to
/// [`MAX_LABEL`], lowercased, without a trailing dot.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DnsName(String);

impl DnsName {
    /// An ASCII label holds letters, digits, `-` and `_` and never goes
    /// through IDNA, as strict IDNA refuses `_` and `_dmarc.example.com` is
    /// a name a DNS check asks for. A label with other characters goes
    /// through IDNA into its `xn--` form. A label neither starts nor ends
    /// with `-`. One trailing dot is dropped.
    ///
    /// A name that ends in a number is refused, as a URL parser and the
    /// system resolver read `127.1` and `0x7f.1` as addresses.
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.strip_suffix('.').unwrap_or(s);
        if s.is_empty() || s.len() > MAX_INPUT {
            return Err(format!("a DNS name holds 1 to {MAX_DNS_NAME} characters"));
        }
        let labels = s.split('.').map(label).collect::<Result<Vec<_>, _>>()?;
        let name = labels.join(".");
        if name.len() > MAX_DNS_NAME {
            return Err(format!("a DNS name holds 1 to {MAX_DNS_NAME} characters"));
        }
        if labels.last().is_some_and(|l| is_number(l)) {
            return Err(format!(
                "{name} ends in a number, which reads as an IP address"
            ));
        }
        Ok(Self(name))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the name is one of the special-use names no registry
    /// holds, such as `localhost`, `db.internal` or `printer.home.arpa`
    /// (RFC 6761, RFC 6762, RFC 8375, RFC 9476 and ICANN's `internal`),
    /// or a name under one. `lan` is in no RFC and is common on home
    /// routers.
    #[must_use]
    pub fn is_special_use(&self) -> bool {
        const TOP: [&str; 9] = [
            "localhost",
            "internal",
            "local",
            "lan",
            "test",
            "example",
            "invalid",
            "onion",
            "alt",
        ];
        let top = self.0.rsplit('.').next().unwrap_or_default();
        TOP.contains(&top) || self.0 == "home.arpa" || self.0.ends_with(".home.arpa")
    }

    /// Whether `self` is `other` or a name under it, on a label boundary.
    #[must_use]
    pub fn is_within(&self, other: &DnsName) -> bool {
        self.0
            .strip_suffix(&other.0)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    }
}

impl fmt::Display for DnsName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One label, lowercased, or through IDNA when it holds a character outside
/// ASCII letters, digits, `-` and `_`. A `%` is refused before IDNA, as the
/// URL parser decodes `%63` into `c` in a label outside ASCII.
fn label(l: &str) -> Result<String, String> {
    let refused = || {
        format!(
            "each part of a DNS name holds 1 to {MAX_LABEL} letters, digits, - and _, \
             or a name IDNA turns into one"
        )
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let ascii = if l.bytes().all(plain) {
        l.to_ascii_lowercase()
    } else if l.is_ascii() || l.contains('%') {
        return Err(refused());
    } else {
        match url::Host::parse(l) {
            Ok(url::Host::Domain(d))
                if d.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
            {
                d
            }
            _ => return Err(refused()),
        }
    };
    if ascii.is_empty() || ascii.len() > MAX_LABEL {
        return Err(refused());
    }
    if ascii.starts_with('-') || ascii.ends_with('-') {
        return Err(format!("the label {ascii} starts or ends with -"));
    }
    Ok(ascii)
}

/// Whether a URL parser reads the label as a number, decimal or hex after
/// `0x`.
fn is_number(label: &str) -> bool {
    label.bytes().all(|b| b.is_ascii_digit())
        || label
            .strip_prefix("0x")
            .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// What a TCP check connects to, or the host of a URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Host {
    Name(DnsName),
    Ip(IpAddr),
}

impl Host {
    /// An IP address, an IPv6 one with or without brackets, or a DNS name.
    pub fn parse(s: &str) -> Result<Self, String> {
        if let Some(v6) = s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            return v6
                .parse::<std::net::Ipv6Addr>()
                .map(|ip| Self::Ip(ip.into()))
                .map_err(|e| format!("{v6} in brackets is not an IPv6 address: {e}"));
        }
        match s.parse::<IpAddr>() {
            Ok(ip) => Ok(Self::Ip(ip)),
            Err(_) => DnsName::parse(s).map(Self::Name),
        }
    }

    /// `HOST:PORT`, an IPv6 address in brackets, a port from 1 to 65535.
    pub fn parse_with_port(s: &str) -> Result<(Self, u16), String> {
        let written = "a TCP target is written as host:port, an IPv6 address as [::1]:port";
        let (host, port) = s.rsplit_once(':').ok_or(written)?;
        if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
            return Err(written.into());
        }
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0 && port.bytes().all(|b| b.is_ascii_digit()))
            .ok_or("the port is a number from 1 to 65535")?;
        Ok((Self::parse(host)?, port))
    }

    /// The host of a check's URL, already lowercased and through IDNA by
    /// the URL parser.
    ///
    /// The URL parser accepts hosts that are not DNS names, such as
    /// `a*b.example`, `ex!ample.com`, a label of 64 characters or
    /// `example.com..`, so a URL that [`CheckUrl::parse`] took can fail
    /// here with the error of [`DnsName::parse`]. The caller handles it, as
    /// "Implementation plan" in `docs/design.md` says for each step.
    pub fn of_url(url: &CheckUrl) -> Result<Self, String> {
        match url.0.host() {
            Some(url::Host::Domain(d)) => DnsName::parse(d).map(Self::Name),
            Some(url::Host::Ipv4(ip)) => Ok(Self::Ip(ip.into())),
            Some(url::Host::Ipv6(ip)) => Ok(Self::Ip(ip.into())),
            None => Err("the URL has no host".into()),
        }
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => name.fmt(f),
            Self::Ip(ip) => ip.fmt(f),
        }
    }
}

/// A registered domain whose expiry Davy asks the registry for. A DNS name
/// of at least two labels of letters, digits and `-`, as no registered
/// domain holds `_`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainName(DnsName);

impl DomainName {
    pub fn parse(s: &str) -> Result<Self, String> {
        let name = DnsName::parse(s)?;
        if name.0.contains('_') {
            return Err(format!("{name} holds _, which no registered domain does"));
        }
        if !name.0.contains('.') {
            return Err(format!(
                "{name} is one label, a registered domain has two or more"
            ));
        }
        Ok(Self(name))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Whether `host` is this domain or a name under it. An IP address has
    /// no domain.
    #[must_use]
    pub fn covers(&self, host: &Host) -> bool {
        matches!(host, Host::Name(name) if name.is_within(&self.0))
    }
}

impl fmt::Display for DomainName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
