//! What a DNS check asks and expects, as "DNS checks" in `docs/design.md`
//! has it. The record type, the expected values, the resolver, and
//! `Printable` and `PrintableName`, the forms every value from a reply is
//! kept, compared and shown in.

use super::name::DnsName;
use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

/// Expected values per monitor.
pub const MAX_DNS_VALUES: usize = 10;
/// Bytes of one expected value as written.
pub const MAX_DNS_VALUE: usize = 255;
/// Bytes of one expected TXT value as written. A DKIM record of a 4096-bit
/// key runs to about 750 bytes (an estimate from the key's size in base64).
pub const MAX_TXT_VALUE: usize = 1024;
/// The port of a resolver given without one.
pub const DNS_PORT: u16 = 53;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordType {
    A,
    Aaaa,
    Cname,
    Mx,
    Ns,
    Txt,
}

impl RecordType {
    /// One of the six types a check asks for, in any case.
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s.to_ascii_uppercase().as_str() {
            "A" => Self::A,
            "AAAA" => Self::Aaaa,
            "CNAME" => Self::Cname,
            "MX" => Self::Mx,
            "NS" => Self::Ns,
            "TXT" => Self::Txt,
            _ => return Err("the record type is one of A, AAAA, CNAME, MX, NS and TXT".into()),
        })
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::Aaaa => "AAAA",
            Self::Cname => "CNAME",
            Self::Mx => "MX",
            Self::Ns => "NS",
            Self::Txt => "TXT",
        }
    }
}

/// Bytes as printable ASCII, as in a zone file. A backslash becomes `\\`
/// and every byte outside printable ASCII becomes `\DDD`, so no control
/// byte, line break or byte outside ASCII from a reply reaches a reason, a
/// notice or an agent. The form of a TXT value; a name from a reply is a
/// [`PrintableName`], which escapes more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Printable(String);

impl Printable {
    #[must_use]
    pub fn escape(bytes: &[u8]) -> Self {
        let mut out = String::with_capacity(bytes.len());
        for &b in bytes {
            push_escaped(&mut out, b);
        }
        Self(out)
    }

    /// A value a person wrote in the same form. `\DDD` and `\X` are read
    /// back into bytes and escaped again, so `\065` and `A` are the same
    /// value, as are a byte outside ASCII and its `\DDD`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let mut bytes = Vec::with_capacity(s.len());
        let mut rest = s.as_bytes();
        while let Some((&b, tail)) = rest.split_first() {
            rest = tail;
            if b != b'\\' {
                bytes.push(b);
                continue;
            }
            match rest {
                [d0, d1, d2, tail @ ..] if [d0, d1, d2].iter().all(|d| d.is_ascii_digit()) => {
                    let n = u16::from(d0 - b'0') * 100
                        + u16::from(d1 - b'0') * 10
                        + u16::from(d2 - b'0');
                    let byte = u8::try_from(n)
                        .ok()
                        .ok_or_else(|| format!("\\{n} is not a byte from \\000 to \\255"))?;
                    bytes.push(byte);
                    rest = tail;
                }
                [d, ..] if d.is_ascii_digit() => {
                    return Err("a \\ before a digit starts three digits, as \\010".into());
                }
                [x, tail @ ..] => {
                    bytes.push(*x);
                    rest = tail;
                }
                [] => return Err("a value ends in a lone \\".into()),
            }
        }
        Ok(Self::escape(&bytes))
    }

    /// Text built from printed values, such as a reason's list, kept as it
    /// is when it is all printable ASCII and escaped when it is not, so no
    /// caller can put a control byte in one.
    #[must_use]
    pub(super) fn printed(text: String) -> Self {
        if text.bytes().all(|b| matches!(b, b' '..=b'~')) {
            Self(text)
        } else {
            Self::escape(text.as_bytes())
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A name from a reply, in a form of its own so it is never compared with a
/// [`Printable`] by mistake. Its labels are joined by `.` with ASCII
/// letters lowercased, and every byte [`Printable`] escapes is escaped
/// here too, as are `.`, space, `,`, `"`, `;`, `(` and `)`. So the one
/// label `a.b` never reads as the two labels `a` and `b`, and a name never
/// reads as two values in a list such as `among a, b`. The root, a name of
/// no labels, prints as `.`.
///
/// A name made only of lowercase letters, digits, `-` and `_` prints as
/// it is written, so a name compares with an expected one through
/// [`DnsName::as_str`]; one that needs an escape never equals a
/// [`DnsName`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrintableName(String);

impl PrintableName {
    #[must_use]
    pub fn new(labels: &[&[u8]]) -> Self {
        if labels.is_empty() {
            return Self(".".into());
        }
        let mut out = String::new();
        for (i, label) in labels.iter().enumerate() {
            if i > 0 {
                out.push('.');
            }
            for &b in *label {
                match b.to_ascii_lowercase() {
                    b @ (b'.' | b' ' | b',' | b'"' | b';' | b'(' | b')') => push_ddd(&mut out, b),
                    b => push_escaped(&mut out, b),
                }
            }
        }
        Self(out)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PrintableName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn push_escaped(out: &mut String, b: u8) {
    match b {
        b'\\' => out.push_str("\\\\"),
        b' '..=b'~' => out.push(char::from(b)),
        _ => push_ddd(out, b),
    }
}

fn push_ddd(out: &mut String, b: u8) {
    out.push('\\');
    out.extend([b / 100, b / 10 % 10, b % 10].map(|d| char::from(b'0' + d)));
}

impl fmt::Display for Printable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One record value, normalized so that two ways to write it compare equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DnsValue {
    Ip(IpAddr),
    Name(DnsName),
    Mx { preference: u16, exchange: DnsName },
    Txt(Printable),
}

impl DnsValue {
    /// A value of `record`'s type. An address for `A` and `AAAA`, a name
    /// for `CNAME` and `NS`, `10 mx.example.com` for `MX`, and a `TXT`
    /// record in the form of [`Printable`], up to [`MAX_TXT_VALUE`] bytes.
    /// A record's TXT strings are compared joined with nothing between
    /// them, as SPF and DKIM read them, so a value longer than the 255
    /// bytes of one string is written as one.
    ///
    /// A null MX, `0 .`, is refused, as [`DnsName`] holds no root name. A
    /// check without an expected value is up on it.
    pub fn parse(record: RecordType, s: &str) -> Result<Self, String> {
        let max = if record == RecordType::Txt {
            MAX_TXT_VALUE
        } else {
            MAX_DNS_VALUE
        };
        if s.is_empty() || s.len() > max {
            return Err(format!("an expected value holds 1 to {max} bytes"));
        }
        let wrong = |what: &str| format!("an {} record holds {what}", record.as_str());
        Ok(match record {
            RecordType::A => Self::Ip(
                s.parse::<Ipv4Addr>()
                    .map_err(|e| format!("{}: {e}", wrong("an IPv4 address")))?
                    .into(),
            ),
            RecordType::Aaaa => Self::Ip(
                s.parse::<Ipv6Addr>()
                    .map_err(|e| format!("{}: {e}", wrong("an IPv6 address")))?
                    .into(),
            ),
            RecordType::Cname | RecordType::Ns => Self::Name(DnsName::parse(s)?),
            RecordType::Mx => {
                let mut parts = s.split_whitespace();
                let (Some(preference), Some(exchange), None) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return Err(wrong("a preference and a name, as 10 mx.example.com"));
                };
                let preference = preference
                    .parse::<u16>()
                    .ok()
                    .filter(|_| preference.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or_else(|| wrong("a preference from 0 to 65535 before its name"))?;
                if exchange == "." {
                    return Err("a null MX, as 0 ., is not an expected value".into());
                }
                Self::Mx {
                    preference,
                    exchange: DnsName::parse(exchange)?,
                }
            }
            RecordType::Txt => Self::Txt(Printable::parse(s)?),
        })
    }

    /// Up to [`MAX_DNS_VALUES`] values, each of `record`'s type, none
    /// twice after normalizing, and at most one for a CNAME, as a name has
    /// one CNAME record (RFC 2181 section 10.1), so two could never be up.
    pub fn parse_all(record: RecordType, values: &[&str]) -> Result<Vec<Self>, String> {
        if values.len() > MAX_DNS_VALUES {
            return Err(format!(
                "{} expected values, at most {MAX_DNS_VALUES}",
                values.len()
            ));
        }
        if record == RecordType::Cname && values.len() > 1 {
            return Err("a name has one CNAME record, so a CNAME check expects one value".into());
        }
        let parsed = values
            .iter()
            .map(|v| Self::parse(record, v))
            .collect::<Result<Vec<_>, _>>()?;
        for (i, value) in parsed.iter().enumerate() {
            if parsed.iter().take(i).any(|earlier| earlier == value) {
                return Err(format!("the expected value {value} is given twice"));
            }
        }
        Ok(parsed)
    }
}

impl fmt::Display for DnsValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(ip) => ip.fmt(f),
            Self::Name(name) => name.fmt(f),
            Self::Mx {
                preference,
                exchange,
            } => write!(f, "{preference} {exchange}"),
            Self::Txt(text) => text.fmt(f),
        }
    }
}

/// A resolver as `IP[:PORT]`, port 53 without one, an IPv6 address with a
/// port in brackets. A name is refused, as another resolver would have to
/// find it. A zone such as `%3` and an unspecified address such as
/// `0.0.0.0` are refused, as neither names one resolver.
pub fn parse_resolver(s: &str) -> Result<SocketAddr, String> {
    let written = "the resolver is an IP address and a port, as 9.9.9.9:53 or [2620:fe::fe]:53";
    if s.contains('%') {
        return Err("the resolver's address takes no zone, as %3 or %eth0".into());
    }
    let (ip, port) = if let Some(rest) = s.strip_prefix('[') {
        let (ip, port) = rest.split_once("]:").ok_or(written)?;
        let ip = ip.parse::<Ipv6Addr>().ok().ok_or(written)?;
        (IpAddr::from(ip), Some(port))
    } else if let Ok(ip) = s.parse::<IpAddr>() {
        (ip, None)
    } else {
        let (ip, port) = s.rsplit_once(':').ok_or(written)?;
        let ip = ip.parse::<Ipv4Addr>().ok().ok_or(written)?;
        (IpAddr::from(ip), Some(port))
    };
    if ip.is_unspecified() {
        return Err(format!("{ip} is not the address of a resolver"));
    }
    let port = match port {
        None => DNS_PORT,
        Some(port) => port
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0 && port.bytes().all(|b| b.is_ascii_digit()))
            .ok_or("the resolver's port is a number from 1 to 65535")?,
    };
    Ok(SocketAddr::new(ip, port))
}
