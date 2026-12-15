//! The RDAP task of `davy serve` ("Domain expiry" in `docs/design.md`):
//! one request at a time, at least 2 s apart, to the IANA bootstrap and to
//! the registry of each domain a monitor names, always under
//! `Reach::Public`. It reads its work from the store and hands each result
//! to the writer, which keeps the cadence in `rdap_domains`.

use super::expiry::Registration;
use super::name::DomainName;
use super::rdap::{self, Bootstrap, Failure};
use super::rdap_store::{self, BOOTSTRAP_EVERY_MS, Write};
use super::{Reason, TlsFailure};
use crate::{
    event::Timestamp,
    net::{self, Reach},
    store::{Job, Refused, Sender, queue},
    time,
};
use anyhow::Result;
use reqwest::{Method, header};
use rusqlite::Connection;
use std::{collections::HashMap, time::Duration};
use url::Url;

/// The least time between two requests.
pub const GAP: Duration = Duration::from_secs(2);
/// How long the task waits when nothing is due, before it reads again.
pub const IDLE: Duration = Duration::from_secs(10);
/// The time a request has, its body included.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The redirects a request follows at most, each to `https`.
pub const REDIRECTS: usize = 2;
/// How long a full queue of the writer waits before the task offers a
/// result again.
const QUEUE_FULL_WAIT: Duration = Duration::from_millis(50);

/// What one step did, which sets the wait before the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing was due, or a result was not stored: wait [`IDLE`].
    Idle,
    /// A result was stored without a request, such as a domain no service
    /// holds: wait [`GAP`] too, so a run of them cannot spin.
    Wrote,
    /// A request went out and its result was stored: wait [`GAP`].
    Asked,
}

/// The wait after a step that did `step`.
#[must_use]
pub const fn wait_for(step: Step) -> Duration {
    match step {
        Step::Asked | Step::Wrote => GAP,
        Step::Idle => IDLE,
    }
}

/// A result the writer did not store, held off in memory by the backoff of
/// a failed lookup, so a store that fails cannot make the task ask again
/// on every step.
#[derive(Clone, Copy, Debug, Default)]
struct Held {
    failures: i64,
    until: Timestamp,
}

impl Held {
    fn fail(&mut self, now: Timestamp, wait: Option<Duration>) {
        self.failures = self.failures.saturating_add(1);
        let wait = wait.map_or_else(
            || rdap_store::backoff(self.failures),
            rdap_store::retry_after,
        );
        self.until = now.saturating_add(wait);
    }
}

/// The task's client, the bootstrap URL it fetches, the time a request
/// has, and what waits out a failure: the bootstrap, and each domain whose
/// result the writer did not store. Both live only here: a restart asks at
/// once, which is one request each.
pub struct Task {
    client: net::Client,
    bootstrap: Url,
    timeout: Duration,
    bootstrap_held: Held,
    held: HashMap<String, Held>,
}

impl Task {
    /// The task of a server, with a client of its own under
    /// `Reach::Public` whatever the server's reach, which follows only
    /// redirects to `https`. Fails when the addresses of this host cannot
    /// be read.
    pub fn new() -> Result<Self> {
        let bootstrap = Url::parse(rdap::BOOTSTRAP_URL)?;
        let client = net::Client::https_only(Reach::Public, REDIRECTS)?;
        Ok(Self::with_client(client, bootstrap, TIMEOUT))
    }

    /// A task with `client`, `bootstrap` and `timeout`, so a test can stand
    /// a local server in for IANA and the registries.
    #[must_use]
    pub fn with_client(client: net::Client, bootstrap: Url, timeout: Duration) -> Self {
        Self {
            client,
            bootstrap,
            timeout,
            bootstrap_held: Held::default(),
            held: HashMap::new(),
        }
    }

    /// Whether the task's client would send a request to `url`, so a test
    /// can see the reach of [`Task::new`].
    #[cfg(test)]
    pub(crate) fn allows(&self, url: &str) -> bool {
        self.client.request(Method::GET, url).is_ok()
    }

    /// One step at `now`. Nothing while no monitor names a domain. Else
    /// the bootstrap when it is missing or 7 days old and not waiting out a
    /// failure, or else the domain due soonest that is not held. A domain
    /// whose service no entry of the bootstrap holds is no data, without a
    /// request, and one waits while no bootstrap was ever stored. `c` is
    /// `&mut` only so the future is `Send`: a shared `Connection` is not
    /// `Sync`.
    pub async fn step(
        &mut self,
        c: &mut Connection,
        writer: &Sender,
        now: Timestamp,
    ) -> Result<Step> {
        if !rdap_store::wanted(c)? {
            return Ok(Step::Idle);
        }
        let fetched = rdap_store::bootstrap_at(c)?;
        let stale = fetched.is_none_or(|at| now.saturating_sub(at) >= BOOTSTRAP_EVERY_MS);
        if stale && now >= self.bootstrap_held.until {
            return Ok(self.fetch_bootstrap(writer, now).await);
        }
        // A held domain stays due, so a hold that ended a day ago is of a
        // domain no monitor names any more.
        self.held
            .retain(|_, held| now.saturating_sub(held.until) < rdap_store::DAY_MS);
        let due = rdap_store::due(c, self.held.len().saturating_add(1))?;
        let Some((name, _)) = due.into_iter().find(|(name, next_at)| {
            *next_at <= now && self.held.get(name).is_none_or(|held| held.until <= now)
        }) else {
            return Ok(Step::Idle);
        };
        let (step, registration, retry_after) = match DomainName::parse(&name) {
            Ok(domain) => match rdap_store::url(c, &domain)? {
                Some(url) => {
                    let (registration, wait) = self.ask(&domain, &url, now).await;
                    (Step::Asked, registration, wait)
                }
                None if fetched.is_none() => return Ok(Step::Idle),
                None => (Step::Wrote, Registration::NoData, None),
            },
            Err(_) => (Step::Wrote, failed("the stored name is not a domain"), None),
        };
        let write = Write::Domain {
            name: name.clone(),
            at: now,
            registration,
            retry_after,
        };
        if let Err(e) = store(writer, write).await {
            self.held.entry(name.clone()).or_default().fail(now, None);
            crate::self_report::warn(
                "monitor",
                format!("the RDAP result for {name} was not stored: {e}"),
            );
            return Ok(Step::Idle);
        }
        self.held.remove(&name);
        Ok(step)
    }

    /// Fetches the bootstrap and stores its pairs. A failure to fetch or to
    /// store keeps the stored pairs, is reported in Davy's own project, and
    /// waits as a domain's does. A request that went out is
    /// [`Step::Asked`], unless the writer did not store its result.
    async fn fetch_bootstrap(&mut self, writer: &Sender, now: Timestamp) -> Step {
        let (text, wait, step) = match self.read_bootstrap(now).await {
            Ok(pairs) => match store(writer, Write::Bootstrap { at: now, pairs }).await {
                Ok(()) => {
                    self.bootstrap_held = Held::default();
                    return Step::Asked;
                }
                Err(e) => (format!("was not stored: {e}"), None, Step::Idle),
            },
            Err((why, wait)) => (format!("could not be fetched: {why}"), wait, Step::Asked),
        };
        self.bootstrap_held.fail(now, wait);
        crate::self_report::warn("monitor", format!("the RDAP bootstrap {text}"));
        step
    }

    /// The pairs of the bootstrap at `now`, or why there are none, with the
    /// wait of a `Retry-After` on a `429`. A file with no pair Davy keeps is
    /// a failure, so it cannot empty the stored pairs.
    pub(crate) async fn read_bootstrap(
        &self,
        now: Timestamp,
    ) -> Result<Vec<(String, String)>, (Failure, Option<Duration>)> {
        let got = fetch(
            &self.client,
            &self.bootstrap,
            rdap::MAX_BOOTSTRAP,
            now,
            self.timeout,
        )
        .await
        .map_err(|why| (why, None))?;
        if got.status != 200 {
            let wait = got.retry_after.filter(|_| got.status == 429);
            return Err((Failure::status(got.status), wait));
        }
        let pairs = Bootstrap::parse(&got.body)
            .map_err(|why| (why, None))?
            .pairs();
        if pairs.is_empty() {
            return Err((
                Failure::request("bootstrap names no service Davy can ask".to_owned()),
                None,
            ));
        }
        Ok(pairs)
    }

    /// What the registry at `url` says of `domain`, with the wait of a
    /// `Retry-After` on a `429`.
    async fn ask(
        &self,
        domain: &DomainName,
        url: &Url,
        now: Timestamp,
    ) -> (Registration, Option<Duration>) {
        match fetch(&self.client, url, rdap::MAX_ANSWER, now, self.timeout).await {
            Ok(got) => {
                let wait = got.retry_after.filter(|_| got.status == 429);
                (rdap::registration(domain, got.status, &got.body), wait)
            }
            Err(why) => (Registration::Failed(why), None),
        }
    }
}

/// Hands `write` to the writer and waits until it is applied. A full queue
/// is tried again. An error is the writer's: it stopped, or the
/// transaction that held the write rolled back.
async fn store(writer: &Sender, write: Write) -> Result<(), Refused> {
    loop {
        match queue(writer, Job::Rdap(write.clone())) {
            Ok(queued) => return queued.applied().await,
            Err(Refused::Full) => tokio::time::sleep(QUEUE_FULL_WAIT).await,
            Err(e) => return Err(e),
        }
    }
}

/// The task built at its first use, when a monitor first names a domain,
/// so a server whose monitors name none never builds its client and never
/// reads the addresses of its host for it.
pub struct Lazy<F> {
    new: Option<F>,
    task: Option<Task>,
}

impl<F: FnOnce() -> Result<Task>> Lazy<F> {
    /// A task that `new` builds when it is first needed.
    pub const fn new(new: F) -> Self {
        Self {
            new: Some(new),
            task: None,
        }
    }

    /// One step of the task at `now`, see [`Task::step`]. The first step
    /// that finds a monitor naming a domain builds the task. One that
    /// cannot be built, as where the addresses of this host cannot be
    /// read, is reported once and leaves domain expiry off until the next
    /// start, so the server runs on.
    pub async fn step(
        &mut self,
        c: &mut Connection,
        writer: &Sender,
        now: Timestamp,
    ) -> Result<Step> {
        let task = if let Some(task) = &mut self.task {
            task
        } else {
            if !rdap_store::wanted(c)? {
                return Ok(Step::Idle);
            }
            let Some(new) = self.new.take() else {
                return Ok(Step::Idle);
            };
            match new() {
                Ok(task) => self.task.insert(task),
                Err(e) => {
                    crate::self_report::warn(
                        "monitor",
                        format!("domain expiry is off, as the RDAP task cannot start: {e:#}"),
                    );
                    return Ok(Step::Idle);
                }
            }
        };
        task.step(c, writer, now).await
    }
}

/// Runs the task `new` builds until it is aborted, with `c` to read and
/// `writer` to store, building it as [`Lazy`] says.
pub async fn run(mut c: Connection, writer: Sender, new: impl FnOnce() -> Result<Task>) {
    let mut task = Lazy::new(new);
    loop {
        let wait = match task.step(&mut c, &writer, time::now_ms()).await {
            Ok(step) => wait_for(step),
            Err(e) => {
                crate::self_report::warn("monitor", format!("the RDAP task failed: {e:#}"));
                IDLE
            }
        };
        tokio::time::sleep(wait).await;
    }
}

fn failed(text: &str) -> Registration {
    Registration::Failed(Failure::request(text.to_owned()))
}

/// An answer: its status, its body when the status is `200`, at most one
/// chunk past `max` bytes, and its `Retry-After`.
struct Fetched {
    status: u16,
    body: Vec<u8>,
    retry_after: Option<Duration>,
}

/// `GET url` within `timeout`. Every failure is Davy's text: a refused
/// address, a TLS failure, a timeout, a redirect that left `https`, or the
/// error text of `net`, which never holds the URL. The client refuses a hop
/// to a URL that is not `https`, and the URL the answer came from is
/// checked again, as a client a test builds may follow any redirect.
async fn fetch(
    client: &net::Client,
    url: &Url,
    max: usize,
    now: Timestamp,
    timeout: Duration,
) -> Result<Fetched, Failure> {
    let request = client
        .request(Method::GET, url.as_str())
        .map_err(|_not_public| Failure::request(Reason::NotPublic.to_string()))?;
    let mut response = request
        .header(header::ACCEPT, rdap::ACCEPT)
        .timeout(timeout)
        .send()
        .await
        .map_err(failure)?;
    if response.url().scheme() != "https" {
        return Err(Failure::request(net::NotHttps.to_string()));
    }
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| wait_of(v, now));
    let mut body = Vec::new();
    while status == 200 && body.len() <= max {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(e) => return Err(failure(e)),
        }
    }
    Ok(Fetched {
        status,
        body,
        retry_after,
    })
}

/// A failed request in the words of a failed check.
fn failure(e: reqwest::Error) -> Failure {
    let reason = if net::not_public(&e) {
        Reason::NotPublic
    } else if net::not_https(&e) {
        return Failure::request(net::NotHttps.to_string());
    } else if let Some(tls) = net::tls_error(&e) {
        Reason::Tls(TlsFailure::of(tls))
    } else if e.is_timeout() {
        Reason::Timeout
    } else {
        Reason::Connect(net::error_text(e))
    };
    Failure::request(reason.to_string())
}

/// The wait a `Retry-After` header asks for at `now`: whole seconds, as
/// digits alone, or an HTTP date, which is no wait once it passed. `None`
/// when it reads as neither.
#[must_use]
pub fn wait_of(value: &str, now: Timestamp) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse::<u64>().ok().map(Duration::from_secs);
    }
    let at = jiff::fmt::rfc2822::parse(value)
        .ok()?
        .timestamp()
        .as_millisecond();
    Some(Duration::from_millis(
        u64::try_from(at.saturating_sub(now)).unwrap_or(0),
    ))
}
