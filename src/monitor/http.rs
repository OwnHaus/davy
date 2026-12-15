//! What an HTTP check sends, as "HTTP requests" in `docs/design.md` has it.
//! Its method, headers, body and expected statuses, and `Hidden`, which
//! keeps a credential out of every log line, error and JSON answer.

use super::{CheckUrl, Expect};
use std::{fmt, ops::RangeInclusive, time::Duration};

/// Headers per monitor.
pub const MAX_HEADERS: usize = 20;
/// Bytes of a header name.
pub const MAX_HEADER_NAME: usize = 64;
/// Bytes of a header value.
pub const MAX_HEADER_VALUE: usize = 4 * 1024;
/// Bytes of every name and value of a monitor together.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;
/// Bytes of a request body.
pub const MAX_REQUEST_BODY: usize = 16 * 1024;
/// Codes and ranges in an expected status list.
pub const MAX_STATUSES: usize = 10;
/// The status codes an expected status list may name.
pub const STATUS_CODES: RangeInclusive<u16> = 100..=599;

/// reqwest sets these from the URL and the body, and a second one would make
/// a request that two servers read differently.
const FRAMING: [&str; 9] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "expect",
];
/// Headers that carry no credential, so a monitor that sends only these
/// follows a redirect to another origin as one without headers does.
const SAFE: [&str; 5] = [
    "accept",
    "accept-language",
    "cache-control",
    "pragma",
    "user-agent",
];
/// Proxies read these as where a request came from and what it asked for.
const FORWARDING: [&str; 9] = [
    "forwarded",
    "via",
    "x-real-ip",
    "x-client-ip",
    "true-client-ip",
    "cf-connecting-ip",
    "x-original-url",
    "x-original-host",
    "x-rewrite-url",
];

/// A credential. `Debug` and `Display` print `***` and there is no
/// `Serialize`, so a log line, an error or a JSON answer cannot carry one.
#[derive(Clone, PartialEq, Eq)]
pub struct Hidden<T>(T);

impl<T> Hidden<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// The value inside. Only the checker and the store read it.
    pub(crate) fn reveal(&self) -> &T {
        &self.0
    }
}

impl<T> fmt::Debug for Hidden<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl<T> fmt::Display for Hidden<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
}

impl Method {
    /// One of the seven methods a check sends, in any case. `CONNECT`,
    /// `TRACE` and made-up methods are refused, as a check has no use for
    /// them.
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s.to_ascii_uppercase().as_str() {
            "GET" => Self::Get,
            "HEAD" => Self::Head,
            "POST" => Self::Post,
            "PUT" => Self::Put,
            "PATCH" => Self::Patch,
            "DELETE" => Self::Delete,
            "OPTIONS" => Self::Options,
            _ => {
                return Err(
                    "the method is one of GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS".into(),
                );
            }
        })
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Options => "OPTIONS",
        }
    }

    /// `GET`, `HEAD` and `OPTIONS` follow redirects. The others never do,
    /// as each would repeat or change its effect at a URL the operator did
    /// not name.
    #[must_use]
    pub fn follows_redirects(self) -> bool {
        matches!(self, Self::Get | Self::Head | Self::Options)
    }

    /// `GET` and `HEAD` give a body no meaning, and an `OPTIONS` check has
    /// no use for one.
    #[must_use]
    pub fn takes_body(self) -> bool {
        matches!(self, Self::Post | Self::Put | Self::Patch | Self::Delete)
    }
}

/// `name` as the lists of names hold it. Some servers read `_` in a name as
/// `-`, so `X_Real_IP` reaches an app as `X-Real-IP` and is compared as that.
fn folded(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// A header name as it was given, compared without regard to case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderName(String);

impl HeaderName {
    /// 1 to [`MAX_HEADER_NAME`] token characters of RFC 9110, and none of
    /// the names a check may not send.
    pub fn parse(s: &str) -> Result<Self, String> {
        let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
        if s.is_empty() || s.len() > MAX_HEADER_NAME || !s.bytes().all(token) {
            return Err(format!(
                "a header name holds 1 to {MAX_HEADER_NAME} letters, digits and !#$%&'*+-.^_`|~"
            ));
        }
        let lower = folded(s);
        if FRAMING.contains(&lower.as_str()) || lower.starts_with("proxy-") {
            return Err(format!(
                "the header {s} is set from the URL and the body, so a check does not send it"
            ));
        }
        if lower == "accept-encoding" {
            return Err(format!(
                "the header {s} is refused, as a check reads the answer without decompressing it"
            ));
        }
        if FORWARDING.contains(&lower.as_str()) || lower.starts_with("x-forwarded-") {
            return Err(format!(
                "the header {s} tells a proxy where a request came from, so a check does not send it"
            ));
        }
        Ok(Self(s.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A header value of visible ASCII, spaces and tabs. It has no `Debug`, so
/// only a [`Hidden`] around it can be printed, as `***`.
#[derive(Clone, PartialEq, Eq)]
pub struct HeaderValue(String);

impl HeaderValue {
    /// Spaces and tabs around the value are dropped, as in a request.
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim_matches([' ', '\t']);
        if s.len() > MAX_HEADER_VALUE {
            return Err(format!(
                "a header value holds at most {MAX_HEADER_VALUE} bytes"
            ));
        }
        if !s.bytes().all(|b| b == b'\t' || (b' '..=b'~').contains(&b)) {
            return Err(
                "a header value holds only visible ASCII, spaces and tabs, no line break".into(),
            );
        }
        Ok(Self(s.to_owned()))
    }

    /// Only the checker and the store read the value.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The headers a check sends. Each name once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers(Vec<(HeaderName, Hidden<HeaderValue>)>);

impl Headers {
    /// Lines of `Name: value`, as curl takes them. At most [`MAX_HEADERS`]
    /// and [`MAX_HEADER_BYTES`] of names and values together. An error
    /// names the header and never holds its value.
    pub fn parse(lines: &[&str]) -> Result<Self, String> {
        if lines.len() > MAX_HEADERS {
            return Err(format!(
                "{} headers, a check sends at most {MAX_HEADERS}",
                lines.len()
            ));
        }
        let mut headers: Vec<(HeaderName, Hidden<HeaderValue>)> = Vec::new();
        let mut bytes = 0;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                return Err("a header is written as Name: value".into());
            };
            let name = HeaderName::parse(name)?;
            let value = HeaderValue::parse(value).map_err(|e| format!("{}: {e}", name.0))?;
            if headers
                .iter()
                .any(|(n, _)| n.0.eq_ignore_ascii_case(&name.0))
            {
                return Err(format!("the header {} is given twice", name.0));
            }
            bytes += name.0.len() + value.0.len();
            headers.push((name, Hidden::new(value)));
        }
        if bytes > MAX_HEADER_BYTES {
            return Err(format!(
                "the headers hold {bytes} bytes, at most {MAX_HEADER_BYTES}"
            ));
        }
        Ok(Self(headers))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(name, _)| name.as_str())
    }

    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        self.names().any(|n| n.eq_ignore_ascii_case(name))
    }

    /// True when every header is on the safe list, `Accept`,
    /// `Accept-Language`, `Cache-Control`, `Pragma` and `User-Agent`, so
    /// none is a credential and a redirect may take them to another origin.
    #[must_use]
    pub fn only_safe(&self) -> bool {
        self.credentials().next().is_none()
    }

    /// The names off the safe list, each of which may carry a credential.
    pub fn credentials(&self) -> impl Iterator<Item = &str> {
        self.names()
            .filter(|name| !SAFE.contains(&folded(name).as_str()))
    }

    /// Each name with its value. Only the checker and the store read them.
    pub(crate) fn reveal(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.reveal().as_str()))
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(n, _)| n.0.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.reveal().as_str())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The bytes a check sends, 1 to [`MAX_REQUEST_BODY`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body(Hidden<Vec<u8>>);

impl Body {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, String> {
        if bytes.is_empty() || bytes.len() > MAX_REQUEST_BODY {
            return Err(format!(
                "the body holds {} bytes, not 1 to {MAX_REQUEST_BODY}",
                bytes.len()
            ));
        }
        Ok(Self(Hidden::new(bytes)))
    }

    /// Bytes in the body, which a listing shows in place of the body.
    #[must_use]
    pub fn size(&self) -> usize {
        self.0.0.len()
    }

    /// The bytes. Only the checker and the store read them.
    pub(crate) fn reveal(&self) -> &[u8] {
        self.0.reveal()
    }
}

/// The statuses a check counts as up, 1 to [`MAX_STATUSES`] codes or
/// ranges within [`STATUS_CODES`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statuses(Vec<RangeInclusive<u16>>);

impl Statuses {
    /// A list such as `200-299,301`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let items: Vec<&str> = s.split(',').map(str::trim).collect();
        if items.len() > MAX_STATUSES {
            return Err(format!(
                "{} expected statuses, at most {MAX_STATUSES}",
                items.len()
            ));
        }
        items
            .into_iter()
            .map(status_range)
            .collect::<Result<_, _>>()
            .map(Self)
    }

    #[must_use]
    pub fn contains(&self, status: u16) -> bool {
        self.0.iter().any(|range| range.contains(&status))
    }
}

/// One code, as `301`, or a range, as `200-299`.
fn status_range(item: &str) -> Result<RangeInclusive<u16>, String> {
    let code = |s: &str| {
        let n = (!s.is_empty() && s.len() <= 3 && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u16>().ok())
            .flatten()
            .ok_or_else(|| format!("{item:?} is not a status code or a range such as 200-299"))?;
        if STATUS_CODES.contains(&n) {
            Ok(n)
        } else {
            Err(format!("{n} is not a status code from 100 to 599"))
        }
    };
    let (low, high) = if let Some((low, high)) = item.split_once('-') {
        (code(low)?, code(high)?)
    } else {
        let n = code(item)?;
        (n, n)
    };
    if low > high {
        return Err(format!("{item} is turned around, write {high}-{low}"));
    }
    Ok(low..=high)
}

impl fmt::Display for Statuses {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, range) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            if range.start() == range.end() {
                write!(f, "{}", range.start())?;
            } else {
                write!(f, "{}-{}", range.start(), range.end())?;
            }
        }
        Ok(())
    }
}

/// Which redirects a check follows, as [`HttpTarget::follows`] decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Redirects {
    /// Up to 5, to any origin.
    All,
    /// Up to 5, within the origin of the URL.
    SameOrigin,
    /// None, so the first answer is judged.
    None,
}

impl Redirects {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::SameOrigin => "same_origin",
            Self::None => "none",
        }
    }
}

/// What an HTTP monitor sends and how it judges the answer. Only
/// [`HttpTarget::new`] and [`HttpTarget::get`] build one, so the rules
/// between the fields hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpTarget {
    url: CheckUrl,
    method: Method,
    headers: Headers,
    body: Option<Body>,
    expect: Expect,
    statuses: Option<Statuses>,
    redirects: bool,
    timeout: Duration,
}

impl HttpTarget {
    /// A body goes only with a method that takes one and a `Content-Type`
    /// header with a value, and a `HEAD` check takes no keyword. `statuses`
    /// `None` counts every status below 400 as up. `redirects` false judges
    /// the first answer for any method. The bounds of the timeout and the
    /// keyword stay with the interval in `NewMonitor::new`.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per field of HttpTarget in docs/design.md, checked against each other"
    )]
    pub fn new(
        url: CheckUrl,
        method: Method,
        headers: Headers,
        body: Option<Body>,
        expect: Expect,
        statuses: Option<Statuses>,
        redirects: bool,
        timeout: Duration,
    ) -> Result<Self, String> {
        let name = method.as_str();
        if body.is_some() && !method.takes_body() {
            return Err(format!(
                "the method {name} sends no body, only POST, PUT, PATCH and DELETE do"
            ));
        }
        if body.is_some() && headers.value("content-type").is_none_or(str::is_empty) {
            return Err("a body needs a Content-Type header with a value".into());
        }
        if method == Method::Head && !matches!(expect, Expect::Status) {
            return Err("a HEAD check gets no body to search for a keyword".into());
        }
        Ok(Self {
            url,
            method,
            headers,
            body,
            expect,
            statuses,
            redirects,
            timeout,
        })
    }

    /// A `GET` without headers or body that follows redirects and counts
    /// every status below 400 as up, as every HTTP monitor before
    /// migration 35 checks.
    #[must_use]
    pub fn get(url: CheckUrl, expect: Expect, timeout: Duration) -> Self {
        Self {
            url,
            method: Method::Get,
            headers: Headers::default(),
            body: None,
            expect,
            statuses: None,
            redirects: true,
            timeout,
        }
    }

    pub fn url(&self) -> &CheckUrl {
        &self.url
    }

    pub fn method(&self) -> Method {
        self.method
    }

    pub fn headers(&self) -> &Headers {
        &self.headers
    }

    pub fn body(&self) -> Option<&Body> {
        self.body.as_ref()
    }

    pub fn expect(&self) -> &Expect {
        &self.expect
    }

    pub fn statuses(&self) -> Option<&Statuses> {
        self.statuses.as_ref()
    }

    pub fn redirects(&self) -> bool {
        self.redirects
    }

    /// Which redirects the check follows. A method with effects and
    /// `--no-redirects` follow none. A header off the safe list keeps the
    /// check within its origin, and any other check follows as one without
    /// headers does. The checker picks its client by this.
    pub fn follows(&self) -> Redirects {
        if !self.redirects || !self.method.follows_redirects() {
            Redirects::None
        } else if self.headers.only_safe() {
            Redirects::All
        } else {
            Redirects::SameOrigin
        }
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}
