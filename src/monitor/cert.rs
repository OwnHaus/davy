//! The certificate an HTTP check's answer came over, and when it is valid,
//! read from its DER: `notBefore` and `notAfter`, and nothing else ("TLS
//! certificate expiry" in `docs/design.md`). The bytes come from a server
//! anyone may run, so the parser is a pure function of a capped input,
//! fuzzed by `cert_validity`.

use crate::event::Timestamp;
use jiff::{civil, tz::TimeZone};

/// The largest certificate read. A leaf certificate is a few KiB.
pub const MAX_DER: usize = 64 * 1024;

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
const VERSION: u8 = 0xa0;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;

/// The `notAfter` of a certificate that never expires, RFC 5280's
/// `99991231235959Z` in unix milliseconds, so far off that no warning
/// point reaches it. jiff's range ends a day short of it.
pub const NO_EXPIRY: Timestamp = 253_402_300_799_000;
const NEVER: &[u8] = b"99991231235959Z";

/// When a certificate is valid, in unix milliseconds, both ends included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Validity {
    pub not_before: Timestamp,
    pub not_after: Timestamp,
}

/// The certificate of the connection that gave a check's final answer:
/// the host and port that served it, such as `api.example.com:443`, and
/// when it is valid. The answering server picks the host, as a redirect
/// leads anywhere, so it is kept to look at and never names a warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Served {
    pub host: String,
    pub validity: Validity,
}

/// What the answer of a check says of the certificate it came over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Certificate {
    /// The answer came over plain `http`, or no answer came.
    None,
    /// The answer came over `https`, with this certificate.
    Read(Served),
    /// The answer came over `https`, with a certificate the verifier
    /// accepted and [`validity`] cannot read, such as one over 64 KiB.
    Unreadable,
}

/// The certificate `response` came over, read only from a handshake that
/// verified.
pub(crate) fn served(response: &reqwest::Response) -> Certificate {
    let der = response
        .extensions()
        .get::<reqwest::tls::TlsInfo>()
        .and_then(reqwest::tls::TlsInfo::peer_certificate);
    of_answer(response.url(), der)
}

/// The certificate of an answer from `url` that came over a connection
/// whose peer showed `der`. Only an `https` URL has a certificate of its
/// own, as an `http` one through an `https` proxy has the proxy's. The
/// host is the URL's, as written in it, and the port its own or 443.
pub(crate) fn of_answer(url: &reqwest::Url, der: Option<&[u8]>) -> Certificate {
    if url.scheme() != "https" {
        return Certificate::None;
    }
    let read = || {
        Some(Served {
            host: format!("{}:{}", url.host_str()?, url.port_or_known_default()?),
            validity: validity(der?)?,
        })
    };
    read().map_or(Certificate::Unreadable, Certificate::Read)
}

/// The validity of the certificate `der`, or `None` when it is larger
/// than [`MAX_DER`], is not one certificate, holds a time that is not
/// UTCTime or GeneralizedTime to the second in UTC, or ends before it
/// starts. It reads only as far as the dates and is more lenient than DER
/// and RFC 5280: it takes a length in more bytes than it needs, a
/// GeneralizedTime before 2050, the year 0000 and a version 1 certificate.
/// That is safe, as only a certificate the verifier accepted reaches it.
/// `99991231235959Z`, RFC 5280's date of a certificate that never expires,
/// reads as [`NO_EXPIRY`].
#[must_use]
pub fn validity(der: &[u8]) -> Option<Validity> {
    if der.len() > MAX_DER {
        return None;
    }
    let (certificate, rest) = element(der, SEQUENCE)?;
    let (tbs, _) = element(certificate, SEQUENCE)?;
    let tbs = element(tbs, VERSION).map_or(tbs, |(_, rest)| rest);
    let (_serial, tbs) = element(tbs, INTEGER)?;
    let (_signature, tbs) = element(tbs, SEQUENCE)?;
    let (_issuer, tbs) = element(tbs, SEQUENCE)?;
    let (dates, _) = element(tbs, SEQUENCE)?;
    let (not_before, dates) = time(dates)?;
    let (not_after, dates) = time(dates)?;
    (rest.is_empty() && dates.is_empty() && not_before <= not_after).then_some(Validity {
        not_before,
        not_after,
    })
}

/// The content of the element of tag `tag` at the start of `input`, and
/// what follows it. A length takes at most three bytes, as [`MAX_DER`]
/// does, and the indefinite length of BER is refused.
fn element(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&first, input) = input.split_first()?;
    let (&byte, input) = input.split_first()?;
    if first != tag {
        return None;
    }
    let (len, input) = match byte {
        0..=0x7f => (usize::from(byte), input),
        0x81..=0x83 => {
            let (bytes, input) = input.split_at_checked(usize::from(byte - 0x80))?;
            let len = bytes.iter().fold(0, |n, &b| n << 8 | usize::from(b));
            (len, input)
        }
        _ => return None,
    };
    input.split_at_checked(len)
}

/// The time at the start of `input`, a UTCTime `YYMMDDHHMMSSZ` with years
/// from 1950 to 2049, or a GeneralizedTime `YYYYMMDDHHMMSSZ`, and what
/// follows it.
fn time(input: &[u8]) -> Option<(Timestamp, &[u8])> {
    let (text, rest, year) = if let Some((text, rest)) = element(input, UTC_TIME) {
        let yy = number(text.get(..2)?)?;
        (
            text.get(2..)?,
            rest,
            if yy < 50 { 2000 + yy } else { 1900 + yy },
        )
    } else {
        let (text, rest) = element(input, GENERALIZED_TIME)?;
        if text == NEVER {
            return Some((NO_EXPIRY, rest));
        }
        (text.get(4..)?, rest, number(text.get(..4)?)?)
    };
    let [month, day, hour, minute, second] = std::array::from_fn(|i| {
        text.get(2 * i..2 * i + 2)
            .and_then(number)
            .and_then(|n| i8::try_from(n).ok())
    });
    if text.len() != 11 || text.last() != Some(&b'Z') {
        return None;
    }
    let date = civil::Date::new(year, month?, day?).ok()?;
    let at = date.to_datetime(civil::Time::new(hour?, minute?, second?, 0).ok()?);
    let ms = TimeZone::UTC.to_timestamp(at).ok()?.as_millisecond();
    Some((ms, rest))
}

/// The decimal number of `digits`, ASCII digits only.
fn number(digits: &[u8]) -> Option<i16> {
    digits.iter().try_fold(0i16, |n, &d| {
        d.is_ascii_digit().then(|| n * 10 + i16::from(d - b'0'))
    })
}
