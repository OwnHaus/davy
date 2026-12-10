//! Runs HTTP checks for monitors that are due and stores each result
//! through the writer.

use super::{
    Expect, Outcome, Reason, RedirectFailure, TlsFailure,
    cert::{self, Certificate},
    http::{HttpTarget, Method, Redirects},
    http_store::{ReadError, Readers},
    store,
};
use crate::{
    event::Timestamp,
    net,
    store::{Job, queue_and_wait},
    tasks, time,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use rusqlite::Connection;
use std::{path::Path, sync::Arc, time::Duration, time::Instant};

const MAX_CHECKS: usize = 16;
const MAX_REDIRECTS: usize = 5;
const MAX_BODY: usize = 1024 * 1024;
/// How long a monitor whose row SQLite failed to read waits for its next
/// read, so it neither fills the checks in flight nor stderr.
const RETRY_AFTER_MS: Timestamp = 60_000;
/// The statuses reqwest follows as a redirect.
const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];

/// An HTTP monitor that is due for a check. It holds no credential, as a
/// check reads its row when it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Due {
    pub id: i64,
}

/// The result of one check. `ms` is the time until the response headers
/// arrived, or until the check failed. `certificate` is what the answer
/// says of the certificate it came over, and `url` the URL the check
/// asked, `None` for a row Davy could not read. The certificate is stored
/// only while the monitor still has that URL, as an edit may change it
/// during the check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub outcome: Outcome,
    pub status: Option<u16>,
    pub ms: i64,
    pub certificate: Certificate,
    pub url: Option<String>,
}

/// The clients of checks, one per redirect policy, as a client fixes its
/// policy when it is built.
#[derive(Clone, Debug)]
pub struct Clients {
    follow: net::Client,
    origin: net::Client,
    none: net::Client,
}

impl Clients {
    /// One that follows up to 5 redirects, one that follows up to 5 within
    /// the origin, and one that follows none, each under `reach`.
    pub fn new(reach: net::Reach) -> anyhow::Result<Self> {
        Ok(Self {
            follow: net::Client::new(reach, MAX_REDIRECTS)?,
            origin: net::Client::within_origin(reach, MAX_REDIRECTS)?,
            none: net::Client::new(reach, 0)?,
        })
    }

    /// Like `new`, with `name` resolving to `addr` past the reach, so a
    /// test can stand in a public host for a local server.
    #[cfg(test)]
    pub(crate) fn resolving(
        reach: net::Reach,
        name: &str,
        addr: std::net::SocketAddr,
    ) -> anyhow::Result<Self> {
        use net::Follow;
        Ok(Self {
            follow: net::Client::resolving(reach, Follow::Any(MAX_REDIRECTS), name, addr)?,
            origin: net::Client::resolving(reach, Follow::Origin(MAX_REDIRECTS), name, addr)?,
            none: net::Client::resolving(reach, Follow::Any(0), name, addr)?,
        })
    }

    /// Like `resolving`, with each of `names` on loopback, and `verifier`
    /// and `time` in the TLS setup, so a test can trust its own root at a
    /// time it sets.
    #[cfg(test)]
    pub(crate) fn with_tls(
        names: &[&str],
        verifier: &Arc<dyn rustls::client::danger::ServerCertVerifier>,
        time: &Arc<dyn rustls::time_provider::TimeProvider>,
    ) -> anyhow::Result<Self> {
        use net::{Follow, Reach};
        let client = |follow| {
            net::Client::with_tls(Reach::Any, follow, names, verifier.clone(), time.clone())
        };
        Ok(Self {
            follow: client(Follow::Any(MAX_REDIRECTS))?,
            origin: client(Follow::Origin(MAX_REDIRECTS))?,
            none: client(Follow::Any(0))?,
        })
    }

    /// The client of the redirects `t` follows.
    fn of(&self, t: &HttpTarget) -> &net::Client {
        match t.follows() {
            Redirects::All => &self.follow,
            Redirects::SameOrigin => &self.origin,
            Redirects::None => &self.none,
        }
    }
}

/// The read-only connections a checker reads rows through, one per check
/// in flight.
pub fn readers(data: &Path) -> anyhow::Result<Readers> {
    Readers::open(data, MAX_CHECKS)
}

/// Sends the monitor's request and judges the answer.
pub async fn check(clients: &Clients, t: &HttpTarget) -> Checked {
    let start = Instant::now();
    let elapsed = || i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
    let url = || Some(t.url().as_str().to_owned());
    let failed = |e: reqwest::Error, status, certificate| Checked {
        outcome: Outcome::Down(if net::not_public(&e) {
            Reason::NotPublic
        } else if net::other_origin(&e) {
            Reason::Redirect(RedirectFailure::OtherOrigin)
        } else if let Some(tls) = net::tls_error(&e) {
            Reason::Tls(TlsFailure::of(tls))
        } else if e.is_timeout() {
            Reason::Timeout
        } else {
            Reason::Connect(net::error_text(e))
        }),
        status,
        ms: elapsed(),
        certificate,
        url: url(),
    };
    let request = match request(clients.of(t), t) {
        Ok(request) => request,
        Err(reason) => {
            return Checked {
                outcome: Outcome::Down(reason),
                status: None,
                ms: elapsed(),
                certificate: Certificate::None,
                url: url(),
            };
        }
    };
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(e) => return failed(e, None, Certificate::None),
    };
    let ms = elapsed();
    let status = response.status().as_u16();
    let certificate = cert::served(&response);
    let judged = |outcome| Checked {
        outcome,
        status: Some(status),
        ms,
        certificate: certificate.clone(),
        url: url(),
    };
    if let Some(reason) = status_failure(t, status) {
        return judged(Outcome::Down(reason));
    }
    let (keyword, wanted) = match t.expect() {
        Expect::Status => return judged(Outcome::Up),
        Expect::Keyword(k) => (k, true),
        Expect::NoKeyword(k) => (k, false),
    };
    let mut body = Vec::new();
    while body.len() < MAX_BODY {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(e) => return failed(e, Some(status), certificate),
        }
    }
    body.truncate(MAX_BODY);
    let found = String::from_utf8_lossy(&body).contains(keyword.as_str());
    judged(match (found, wanted) {
        (true, true) | (false, false) => Outcome::Up,
        (false, true) => Outcome::Down(Reason::KeywordMissing),
        (true, false) => Outcome::Down(Reason::KeywordFound),
    })
}

/// The request `t` sends through `client`, its header values marked
/// sensitive, or why it cannot go out.
fn request(client: &net::Client, t: &HttpTarget) -> Result<reqwest::RequestBuilder, Reason> {
    let method = match t.method() {
        Method::Get => reqwest::Method::GET,
        Method::Head => reqwest::Method::HEAD,
        Method::Post => reqwest::Method::POST,
        Method::Put => reqwest::Method::PUT,
        Method::Patch => reqwest::Method::PATCH,
        Method::Delete => reqwest::Method::DELETE,
        Method::Options => reqwest::Method::OPTIONS,
    };
    let mut headers = HeaderMap::new();
    for (name, value) in t.headers().reveal() {
        let (Ok(key), Ok(mut value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) else {
            return Err(Reason::Connect(format!("the header {name} cannot be sent")));
        };
        value.set_sensitive(true);
        headers.insert(key, value);
    }
    let mut request = client
        .request(method, t.url().as_str())
        .map_err(|net::NotPublic| Reason::NotPublic)?
        .headers(headers)
        .timeout(t.timeout());
    if let Some(body) = t.body() {
        request = request.body(body.reveal().to_vec());
    }
    Ok(request)
}

/// Why `status` is down for `t`, or `None` when it is up. A method that
/// does not follow takes a redirect as its answer, which is down unless
/// the expected statuses name it.
fn status_failure(t: &HttpTarget, status: u16) -> Option<Reason> {
    let expected = t.statuses().map(|s| s.contains(status));
    if t.redirects()
        && !t.method().follows_redirects()
        && REDIRECTS.contains(&status)
        && expected != Some(true)
    {
        return Some(Reason::Redirect(RedirectFailure::Method(t.method())));
    }
    (!expected.unwrap_or(status < 400)).then_some(Reason::Status(status))
}

/// Every `period`, checks the due monitors from `c`, at most 16 at a time,
/// and stores each result through `writer`, which sends `monitor.expiring`
/// when `warns`. Each check reads its row through one of `readers` when
/// it starts. Runs until aborted.
pub async fn run(
    c: Connection,
    readers: Readers,
    clients: Clients,
    (writer, warns): (crate::store::Sender, bool),
    period: Duration,
) {
    let readers = Arc::new(readers);
    let waiting = Arc::clone(&readers);
    tasks::poll(
        "checker",
        period,
        MAX_CHECKS,
        move || due(&c, &waiting, time::now_ms()),
        |due| due.id,
        |due| {
            let writer = (writer.clone(), warns);
            check_and_store(clients.clone(), Arc::clone(&readers), due, writer)
        },
    )
    .await;
}

/// The monitors due at `now`, without those that wait after a failed read.
pub(super) fn due(c: &Connection, readers: &Readers, now: Timestamp) -> anyhow::Result<Vec<Due>> {
    let waiting = readers.waiting(now);
    let mut due = store::due(c, now)?;
    due.retain(|d| !waiting.contains(&d.id));
    Ok(due)
}

/// Reads the row of `due`, checks it and stores the result. A monitor
/// removed since it was due is skipped, and one edited is checked as its
/// row is now. A row Davy cannot read is down without a request. One that
/// SQLite failed to read is reported and waits a minute. The writer
/// sends `monitor.expiring` when `warns`.
pub(super) async fn check_and_store(
    clients: Clients,
    readers: Arc<Readers>,
    due: Due,
    (writer, warns): (crate::store::Sender, bool),
) {
    let at = time::now_ms();
    let checked = match readers.read(due.id, at + RETRY_AFTER_MS).await {
        Ok(Some(target)) => check(&clients, &target).await,
        Ok(None) => return,
        // The reason is Davy's own text, as it reaches every notice of the
        // incident, so nothing from the row goes out with it.
        Err(ReadError::Unreadable(_)) => Checked {
            outcome: Outcome::Down(Reason::Unreadable),
            status: None,
            ms: 0,
            certificate: Certificate::None,
            url: None,
        },
        Err(e @ ReadError::Database(_)) => {
            crate::self_report::error("checker", format_args!("{e}"));
            return;
        }
    };
    let job = Job::Check {
        monitor: due.id,
        at,
        checked,
        warns,
    };
    queue_and_wait(&writer, job).await;
}
