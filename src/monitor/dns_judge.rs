//! How a DNS check judges the reply that answers its query: the records
//! along the CNAME chain of the name, those of the type asked, and the
//! expected values among them. A pure function of the reply, so every case
//! is a test without a socket.

use super::dns::{DnsValue, Printable, RecordType};
use super::dns_message::{Data, MAX_RECORDS, Record, Reply};
use super::name::DnsName;
use super::{Outcome, Reason};
use std::{fmt, net::IpAddr};

/// CNAME steps followed within one answer.
pub const MAX_CHAIN: usize = 8;
/// Characters of a reason, after escaping.
pub const MAX_REASON: usize = 200;
/// Characters of the expected value in a reason, so a long one leaves
/// room for what came.
const MAX_WANT: usize = MAX_REASON / 2;

/// Why a reply that answers the query is down.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DnsFailure {
    /// A response code other than `NOERROR`.
    Rcode(u8),
    /// No record of the type for the name or along its CNAME chain.
    NoRecord(RecordType),
    /// An expected value that is not among the records, and the records
    /// that came, each as a reason prints it.
    Missing { want: Printable, got: Printable },
}

impl fmt::Display for DnsFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Rcode(code) => match rcode_name(*code) {
                Some(name) => format!("DNS {name}"),
                None => format!("DNS rcode {code}"),
            },
            Self::NoRecord(record) => format!("no {} record in the answer", record.as_str()),
            Self::Missing { want, got } => {
                format!("no {} among {got}", cut_to(want.as_str(), MAX_WANT))
            }
        };
        f.write_str(cut(&text))
    }
}

/// The names of RFC 1035 and RFC 2136 for the codes a header holds.
fn rcode_name(code: u8) -> Option<&'static str> {
    Some(match code {
        1 => "FORMERR",
        2 => "SERVFAIL",
        3 => "NXDOMAIN",
        4 => "NOTIMP",
        5 => "REFUSED",
        6 => "YXDOMAIN",
        7 => "YXRRSET",
        8 => "NXRRSET",
        9 => "NOTAUTH",
        10 => "NOTZONE",
        _ => return None,
    })
}

/// `text` up to [`MAX_REASON`] characters, cut before an escape that
/// would cross the end, so no part of a `\DDD`, `\\` or `\"` is left.
/// Every escape starts with `\`: a digit after it makes four characters,
/// anything else two.
#[must_use]
pub fn cut(text: &str) -> &str {
    cut_to(text, MAX_REASON)
}

/// `text` up to `max` characters, cut as [`cut`] cuts.
fn cut_to(text: &str, max: usize) -> &str {
    let bytes = text.as_bytes();
    let mut end = 0;
    while end < bytes.len() {
        let width = match (bytes[end], bytes.get(end + 1)) {
            (b'\\', Some(d)) if d.is_ascii_digit() => 4,
            (b'\\', _) => 2,
            (b, _) if b.is_ascii() => 1,
            _ => text[end..].chars().next().map_or(1, char::len_utf8),
        };
        if end + width > max {
            break;
        }
        end += width;
    }
    text.get(..end.min(text.len())).unwrap_or(text)
}

/// Up on `NOERROR` with at least one record of `record` for `name` or
/// along its CNAME chain, holding every value of `expect`.
#[must_use]
pub fn judge(reply: &Reply, name: &DnsName, record: RecordType, expect: &[DnsValue]) -> Outcome {
    if reply.rcode != 0 {
        return down(DnsFailure::Rcode(reply.rcode));
    }
    let found = records(&reply.records, name, record);
    if found.is_empty() {
        return down(DnsFailure::NoRecord(record));
    }
    let Some(want) = expect.iter().find(|v| !found.iter().any(|d| matches(v, d))) else {
        return Outcome::Up;
    };
    let got = if reply.capped {
        format!("the first {MAX_RECORDS} records")
    } else {
        found
            .iter()
            .map(|d| shown(d))
            .collect::<Vec<_>>()
            .join(", ")
    };
    down(DnsFailure::Missing {
        want: Printable::printed(wanted(want)),
        got: Printable::printed(got),
    })
}

fn down(failure: DnsFailure) -> Outcome {
    Outcome::Down(Reason::Dns(failure))
}

/// The data of the records of `record` whose owner is `name` or a name its
/// CNAME chain reaches within the answer. A CNAME check reads the name's
/// own record, as a resolver asked for a CNAME does not follow it.
fn records<'a>(answer: &'a [Record], name: &DnsName, record: RecordType) -> Vec<&'a Data> {
    let mut chain = vec![name.as_str()];
    while record != RecordType::Cname && chain.len() <= MAX_CHAIN {
        let at = chain.last().copied().unwrap_or_default();
        let next = answer.iter().find_map(|r| match &r.data {
            Data::Cname(target) if r.owner.as_str() == at => Some(target.as_str()),
            _ => None,
        });
        match next {
            Some(target) if !chain.contains(&target) => chain.push(target),
            _ => break,
        }
    }
    answer
        .iter()
        .filter(|r| of_type(&r.data) == record && chain.contains(&r.owner.as_str()))
        .map(|r| &r.data)
        .collect()
}

fn of_type(data: &Data) -> RecordType {
    match data {
        Data::A(_) => RecordType::A,
        Data::Aaaa(_) => RecordType::Aaaa,
        Data::Cname(_) => RecordType::Cname,
        Data::Ns(_) => RecordType::Ns,
        Data::Mx { .. } => RecordType::Mx,
        Data::Txt(_) => RecordType::Txt,
    }
}

fn matches(want: &DnsValue, data: &Data) -> bool {
    match (want, data) {
        (DnsValue::Ip(ip), Data::A(a)) => *ip == IpAddr::from(*a),
        (DnsValue::Ip(ip), Data::Aaaa(a)) => *ip == IpAddr::from(*a),
        (DnsValue::Name(n), Data::Cname(p) | Data::Ns(p)) => n.as_str() == p.as_str(),
        (
            DnsValue::Mx {
                preference,
                exchange,
            },
            Data::Mx {
                preference: p,
                exchange: e,
            },
        ) => preference == p && exchange.as_str() == e.as_str(),
        (DnsValue::Txt(t), Data::Txt(p)) => t == p,
        _ => false,
    }
}

/// A TXT value keeps space, `,` and `"` as they are, so a reason quotes it
/// and writes `"` inside as `\"`, and a list of values reads as one.
fn quoted(text: &Printable) -> String {
    format!("\"{}\"", text.as_str().replace('"', "\\\""))
}

fn wanted(value: &DnsValue) -> String {
    match value {
        DnsValue::Txt(text) => quoted(text),
        other => other.to_string(),
    }
}

fn shown(data: &Data) -> String {
    match data {
        Data::Txt(text) => quoted(text),
        other => other.to_string(),
    }
}
