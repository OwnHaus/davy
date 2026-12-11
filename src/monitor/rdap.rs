//! RDAP ("Domain expiry" in `docs/design.md`): the IANA bootstrap file
//! (RFC 9224), which names the registry service of each top-level domain,
//! and a registry's answer for one domain (RFC 9083). Pure functions of
//! bytes. The structs hold only the fields read, and nothing a registry
//! wrote leaves this module but a date: every failure is Davy's own text.

use super::expiry::Registration;
use super::name::{DnsName, DomainName};
use crate::event::Timestamp;
use serde::Deserialize;
use std::{collections::HashMap, fmt, ops::Range};
use url::Url;

/// Where the bootstrap file of DNS registrations lives.
pub const BOOTSTRAP_URL: &str = "https://data.iana.org/rdap/dns.json";
/// Bytes of a bootstrap file read at most.
pub const MAX_BOOTSTRAP: usize = 1024 * 1024;
/// Services, entries and URLs of a bootstrap file read at most, each.
/// IANA's file lists about 600 services and 1,500 entries.
pub const MAX_BOOTSTRAP_ENTRIES: usize = 10_000;
/// Bytes of a service URL at most. Each entry stores its service's URL,
/// so without it a file of one long URL and many entries would store
/// gigabytes.
pub const MAX_SERVICE_URL: usize = 2048;
/// Bytes of a registry's answer for a domain read at most.
pub const MAX_ANSWER: usize = 256 * 1024;
/// The expiration dates read, 1985-01-01 up to 2200-01-01 UTC, in
/// milliseconds. A registry writes `0001-01-01T00:00:00Z` for a date it
/// does not keep and `9999-12-31T23:59:59Z` for one that never comes, and
/// neither is a date to warn of.
pub const DATES: Range<Timestamp> = 473_385_600_000..7_258_118_400_000;
/// The media type a request for a domain asks for.
pub const ACCEPT: &str = "application/rdap+json";

/// Why a bootstrap file or a registry's answer gave no date, in Davy's own
/// words, which never hold a byte the other side sent. Only this module
/// writes one, apart from [`Failure::stored`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure(String);

impl Failure {
    fn new(text: &str) -> Self {
        Self(text.to_owned())
    }

    /// A status other than `200` or `404`.
    #[must_use]
    pub fn status(code: u16) -> Self {
        Self(format!("registry answered {code}"))
    }

    /// A `404`, which is no data: the registry knows no domain `name`,
    /// most often because it is a name below the registered domain.
    #[must_use]
    pub fn unknown(name: &DomainName) -> Self {
        Self(format!("the registry does not know {name}"))
    }

    /// A request that got no answer to read, in Davy's words: a fixed
    /// phrase of the RDAP task, or the error text of `net`, which never
    /// holds the URL.
    #[must_use]
    pub fn request(text: String) -> Self {
        Self(text)
    }

    /// Text Davy stored from an earlier failure, read back from
    /// `rdap_domains.error`.
    #[must_use]
    pub fn stored(text: String) -> Self {
        Self(text)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The bootstrap file: `services` is a list of pairs, the entries of a
/// service and its URLs.
#[derive(Deserialize)]
struct BootstrapFile {
    services: Vec<(Vec<String>, Vec<String>)>,
}

/// The registry service of each entry of the bootstrap file, such as `com`
/// or `co.uk`, as a URL that ends in `/`. Only the pairs are kept, never
/// the file's own text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bootstrap {
    services: Vec<Url>,
    /// Each entry, a DNS name, and the index of its service in `services`.
    entries: HashMap<String, usize>,
}

impl Bootstrap {
    /// Reads a bootstrap file of at most [`MAX_BOOTSTRAP`] bytes and
    /// [`MAX_BOOTSTRAP_ENTRIES`] services, entries and URLs. A service
    /// keeps its first URL that `https` below takes, with a `/` added when it
    /// has none at the end, so `domain/NAME` joins below its path. A
    /// service with no such URL is left out, as is an entry that is no DNS
    /// name and an entry listed again, which keeps its first service.
    pub fn parse(body: &[u8]) -> Result<Self, Failure> {
        if body.len() > MAX_BOOTSTRAP {
            return Err(Failure::new("bootstrap over 1 MiB"));
        }
        let file: BootstrapFile = serde_json::from_slice(body)
            .map_err(|_registry_text| Failure::new("bootstrap is not an RDAP bootstrap file"))?;
        let count = |of: fn(&(Vec<String>, Vec<String>)) -> usize| {
            file.services.iter().map(of).sum::<usize>()
        };
        if file.services.len() > MAX_BOOTSTRAP_ENTRIES
            || count(|(entries, _)| entries.len()) > MAX_BOOTSTRAP_ENTRIES
            || count(|(_, urls)| urls.len()) > MAX_BOOTSTRAP_ENTRIES
        {
            return Err(Failure::new("bootstrap holds too many entries"));
        }
        let mut services = Vec::new();
        let mut kept = HashMap::new();
        for (entries, urls) in file.services {
            let Some(url) = urls.iter().find_map(|u| https(u)) else {
                continue;
            };
            let at = services.len();
            services.push(url);
            for entry in entries.iter().filter_map(|e| DnsName::parse(e).ok()) {
                kept.entry(entry.as_str().to_owned()).or_insert(at);
            }
        }
        Ok(Self {
            services,
            entries: kept,
        })
    }

    /// How many entries were kept.
    #[cfg(test)]
    pub fn entries(&self) -> usize {
        self.entries.len()
    }

    /// Each entry with the URL of its service, the rows of
    /// `rdap_services`, sorted by entry.
    #[must_use]
    pub fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(entry, at)| {
                let url = self.services.get(*at)?;
                Some((entry.clone(), url.as_str().to_owned()))
            })
            .collect();
        pairs.sort_unstable();
        pairs
    }

    /// The URL that asks for `name`: `domain/NAME` below the service of
    /// the longest entry `name` ends in on a label boundary. `None` when no
    /// entry matches, which is no data from the registry.
    #[must_use]
    pub fn url(&self, name: &DomainName) -> Option<Url> {
        suffixes(name).find_map(|suffix| {
            let service = self.services.get(*self.entries.get(suffix)?)?;
            service.join(&format!("domain/{name}")).ok()
        })
    }
}

/// `name` and each name it ends in on a label boundary, longest first:
/// the entries of the bootstrap that may hold its service.
pub fn suffixes(name: &DomainName) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(name.as_str()), |s| Some(s.split_once('.')?.1))
}

/// The URL that asks a service for `name`, from a service URL stored in
/// `rdap_services`. It passes the rules of the bootstrap again, so a row
/// written by hand cannot point the task at an address, and is `None`
/// when it does not.
#[must_use]
pub fn domain_url(service: &str, name: &DomainName) -> Option<Url> {
    https(service)?.join(&format!("domain/{name}")).ok()
}

/// `url` when it has at most [`MAX_SERVICE_URL`] bytes and parses with the
/// scheme `https`, no user name or password, and a host that is a DNS name
/// outside the special-use names, so never an address, in any of the forms
/// a URL parser reads as one. A port may be given. The path ends in `/`.
fn https(url: &str) -> Option<Url> {
    if url.len() > MAX_SERVICE_URL {
        return None;
    }
    let mut url = Url::parse(url).ok()?;
    if url.scheme() != "https"
        || url.cannot_be_a_base()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let Some(url::Host::Domain(host)) = url.host() else {
        return None;
    };
    if DnsName::parse(host).ok()?.is_special_use() {
        return None;
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Some(url)
}

/// A registry's domain object. Only `objectClassName` must be there: a
/// side field in a form Davy does not read is passed over, so it cannot
/// cost the date.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Domain {
    object_class_name: String,
    ldh_name: Option<String>,
    events: Option<Vec<Event>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    event_action: Option<String>,
    event_date: Option<String>,
}

/// What a registry's answer with `status` and `body` says of `name`: the
/// date of its `expiration` event, or the earliest of several. `404` is
/// no data worded as a name the registry does not know. An answer without
/// the event, an event without a date and a date outside [`DATES`] are no
/// data. Every other status, a body over [`MAX_ANSWER`]
/// bytes, a body that is not a domain object, one for another name and a
/// date that does not parse fail. One leading UTF-8 byte order mark is
/// passed over.
#[must_use]
pub fn registration(name: &DomainName, status: u16, body: &[u8]) -> Registration {
    match status {
        200 => {}
        404 => return Registration::Unknown(Failure::unknown(name)),
        _ => return Registration::Failed(Failure::status(status)),
    }
    if body.len() > MAX_ANSWER {
        return Registration::Failed(Failure::new("answer over 256 KiB"));
    }
    let body = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
    let domain = match serde_json::from_slice::<Domain>(body) {
        Ok(d) if d.object_class_name == "domain" => d,
        _ => return Registration::Failed(Failure::new("answer is not an RDAP domain")),
    };
    if domain.ldh_name.is_some_and(|ldh| {
        !ldh.strip_suffix('.')
            .unwrap_or(&ldh)
            .eq_ignore_ascii_case(name.as_str())
    }) {
        return Registration::Failed(Failure::new("answer is for another domain"));
    }
    let mut earliest = None;
    for event in domain.events.unwrap_or_default() {
        let Some(date) = event
            .event_date
            .filter(|_| event.event_action.as_deref() == Some("expiration"))
        else {
            continue;
        };
        match expiration(&date) {
            Ok(Some(at)) => earliest = Some(earliest.map_or(at, |e: Timestamp| e.min(at))),
            Ok(None) => {}
            Err(why) => return Registration::Failed(why),
        }
    }
    earliest.map_or(Registration::NoData, Registration::Expires)
}

/// The time of an expiration date, `None` outside [`DATES`]. The date is
/// read as jiff reads a timestamp: RFC 3339, and the wider ISO 8601 forms
/// with a time and an offset, such as a space for the `T`. jiff holds no
/// time past 9999-12-30, so a date it cannot place is still a date outside
/// the window when its parts read.
fn expiration(date: &str) -> Result<Option<Timestamp>, Failure> {
    let Ok(at) = date.parse::<jiff::Timestamp>() else {
        let years = 1985..2200;
        let far = jiff::fmt::temporal::Pieces::parse(date).is_ok_and(|p| {
            p.time().is_some() && p.offset().is_some() && !years.contains(&p.date().year())
        });
        return if far {
            Ok(None)
        } else {
            Err(Failure::new("expiration date is not a timestamp"))
        };
    };
    let at = at.as_millisecond();
    Ok(DATES.contains(&at).then_some(at))
}
