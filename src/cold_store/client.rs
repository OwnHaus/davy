//! The requests Davy sends a store: PUT, ranged GET, HEAD, DELETE and one
//! page of ListObjectsV2, each signed, each with a deadline. They run on a
//! runtime the client owns, so a caller on any thread waits on a channel
//! and never blocks a runtime it runs in.

use super::{
    Config, Style,
    error::{Kind, StoreError},
    list,
    sigv4::{self, EMPTY_SHA256, Key, Request, Scope},
};
use reqwest::{Method, StatusCode, header::HeaderMap};
use std::{
    future::Future,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

/// How long one request may take at most, whatever the caller's deadline.
pub const REQUEST_CAP: Duration = Duration::from_secs(10);
/// The largest body a GET of a whole object, an error or a listing reads.
const SMALL_BODY: usize = 1 << 20;
/// The most pages of a listing read, so a store that always says there
/// is more cannot keep a caller.
pub const MAX_PAGES: usize = 10;
/// How often a conditional PUT is tried again after a 409.
const CONFLICT_RETRIES: u32 = 3;
/// How long the first retry after a 409 waits, doubled for each next one;
/// none in tests, which check the waits apart.
const CONFLICT_WAIT: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_millis(100)
};

/// A store, ready to send requests.
pub struct Client {
    config: Config,
    key: Key,
    http: reqwest::Client,
    rt: Arc<Rt>,
    /// The clock requests are signed with.
    clock: fn() -> jiff::Timestamp,
}

/// The runtime requests run on. Dropping it inside another runtime is
/// allowed: it stops in the background.
struct Rt(Option<tokio::runtime::Runtime>);

impl Drop for Rt {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

/// When a PUT writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Only {
    Always,
    /// Only when no object has the key, `If-None-Match: *`.
    New,
    /// Only when the object's `ETag` is this one, `If-Match`.
    Matching(String),
}

/// Stops a request in flight from another thread: [`Client::put_file`]
/// waits no longer once it is cancelled. The request may have reached the
/// store, so the caller treats the object as unknown.
#[derive(Clone)]
pub struct Cancel(Arc<tokio::sync::watch::Sender<bool>>);

impl Cancel {
    pub fn new() -> Self {
        Self(Arc::new(tokio::sync::watch::Sender::new(false)))
    }

    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub fn cancelled(&self) -> bool {
        *self.0.borrow()
    }
}

impl Default for Cancel {
    fn default() -> Self {
        Self::new()
    }
}

/// An object as a HEAD described it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub size: u64,
    /// Its `ETag`, empty when the store sent none.
    pub etag: String,
}

/// A whole object as a GET returned it.
pub struct Object {
    pub bytes: Vec<u8>,
    /// Its `ETag`, empty when the store sent none.
    pub etag: String,
    /// The store's clock when it answered, from `Date`.
    pub date: Option<jiff::Timestamp>,
    /// When the object was last written, from `Last-Modified`.
    pub modified: Option<jiff::Timestamp>,
}

/// The HTTP client every store client starts from.
fn http() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(crate::net::USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(50))
}

impl Client {
    pub fn new(config: Config, key: Key) -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("davy-cold-store")
            .enable_all()
            .build()?;
        Ok(Self {
            config,
            key,
            http: http().build()?,
            rt: Arc::new(Rt(Some(rt))),
            clock: jiff::Timestamp::now,
        })
    }

    /// The same client, connecting to `addr` for `host`: a virtual-hosted
    /// name of the fake store, which no resolver knows.
    #[cfg(test)]
    #[must_use]
    pub fn resolving(mut self, host: &str, addr: std::net::SocketAddr) -> Self {
        self.http = http().resolve(host, addr).build().expect("an HTTP client");
        self
    }

    /// The same client, its requests signed with the time `clock` says.
    #[must_use]
    pub fn with_clock(mut self, clock: fn() -> jiff::Timestamp) -> Self {
        self.clock = clock;
        self
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The full key of `name` under the prefix.
    pub fn key(&self, name: &str) -> String {
        if self.config.prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", self.config.prefix)
        }
    }

    /// Sends the file at `path`, `size` bytes whose SHA-256 is `sha256`, as
    /// `key`, until `deadline` or `cancel`, and returns the object's `ETag`,
    /// empty when the store sent none. The store checks the body against
    /// the hash.
    pub fn put_file(
        &self,
        key: &str,
        path: PathBuf,
        size: u64,
        sha256: &[u8; 32],
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<String, StoreError> {
        let mut call = Call::new(Method::PUT, Some(key));
        call.headers.push(("content-length", size.to_string()));
        call.checked(sha256);
        call.body = Some(Payload::File(path, size));
        call.limit = upload_time(size);
        call.cancel = Some(cancel.0.subscribe());
        let sent = self.call(call, deadline)?;
        expect(&sent, &[StatusCode::OK])?;
        Ok(etag(&sent.headers))
    }

    /// Writes `bytes` as `key` when `only` allows, and returns the new
    /// object's `ETag`, empty when the store sent none; `None` when the
    /// precondition failed and nothing was written.
    pub fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        only: Only,
        deadline: Instant,
    ) -> Result<Option<String>, StoreError> {
        let conditional = only != Only::Always;
        let matching = matches!(only, Only::Matching(_));
        let call = put_call(key, bytes, only);
        let mut conflicts = 0;
        let sent = loop {
            let sent = self.call(call.clone(), deadline)?;
            // AWS answers 409 ConditionalRequestConflict to a conditional
            // PUT that raced another write of the key, and asks for a retry.
            // It says nothing of the condition, so it is never taken as one
            // refused: after the retries, or when the wait before the next
            // leaves no time for it, it fails as the store's error.
            let retry = (conditional && sent.status == StatusCode::CONFLICT)
                .then(|| conflict_wait(CONFLICT_WAIT, conflicts, Instant::now(), deadline))
                .flatten();
            let Some(wait) = retry else {
                break sent;
            };
            conflicts += 1;
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        };
        // A store answers an `If-Match` of an object that is gone with 404;
        // a 404 to `If-None-Match: *` is another failure, and so is a 404
        // `NoSuchBucket` to either, of a bucket that is gone.
        let refused: &[StatusCode] = if matching {
            &[StatusCode::PRECONDITION_FAILED, StatusCode::NOT_FOUND]
        } else {
            &[StatusCode::PRECONDITION_FAILED]
        };
        let no_bucket = sent.status == StatusCode::NOT_FOUND
            && list::tag(&String::from_utf8_lossy(&sent.body), "Code").as_deref()
                == Some("NoSuchBucket");
        if conditional && refused.contains(&sent.status) && !no_bucket {
            return Ok(None);
        }
        if sent.status == StatusCode::CONFLICT {
            return Err(status_error(&sent).transient());
        }
        expect(&sent, &[StatusCode::OK])?;
        Ok(Some(etag(&sent.headers)))
    }

    /// The whole object `key`, small as a marker is, or `None`.
    pub fn get(&self, key: &str, deadline: Instant) -> Result<Option<Object>, StoreError> {
        let sent = self.call(Call::new(Method::GET, Some(key)), deadline)?;
        if sent.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        expect(&sent, &[StatusCode::OK])?;
        let time = |name| {
            let value = sent.headers.get(name)?.to_str().ok()?;
            jiff::fmt::rfc2822::parse(value).ok().map(|z| z.timestamp())
        };
        Ok(Some(Object {
            etag: etag(&sent.headers),
            date: time(reqwest::header::DATE),
            modified: time(reqwest::header::LAST_MODIFIED),
            bytes: sent.body,
        }))
    }

    /// `len` bytes of `key` from `at`, of an object of `size` bytes. Any
    /// answer but exactly those bytes is an error: a `Bad` one when the
    /// store answered wrong, so the caller counts it.
    pub fn range(
        &self,
        key: &str,
        at: u64,
        len: u64,
        size: u64,
        deadline: Instant,
    ) -> Result<Vec<u8>, StoreError> {
        let bad = |what: String| StoreError::new(Kind::Bad, what);
        let end = at.checked_add(len).filter(|e| len > 0 && *e <= size);
        let Some(end) = end else {
            return Err(bad("a range outside the object".into()));
        };
        let want = usize::try_from(len).map_err(|_too_big| bad("a range over memory".into()))?;
        let mut call = Call::new(Method::GET, Some(key));
        call.headers
            .push(("range", format!("bytes={at}-{}", end - 1)));
        call.cap = want;
        let sent = self.call(call, deadline)?;
        if sent.status == StatusCode::NOT_FOUND {
            return Err(StoreError::new(Kind::NotFound, "the object is gone"));
        }
        if sent.status != StatusCode::PARTIAL_CONTENT {
            return Err(status_error(&sent));
        }
        let expected = format!("bytes {at}-{}/{size}", end - 1);
        let got = sent.headers.get(reqwest::header::CONTENT_RANGE);
        if got.and_then(|v| v.to_str().ok()) != Some(expected.as_str()) {
            return Err(bad("a range answer of other bytes than asked".into()));
        }
        if sent.body.len() != want {
            let got = sent.body.len();
            return Err(bad(format!("a range answer of {got} bytes, {want} asked")));
        }
        Ok(sent.body)
    }

    /// The size and `ETag` of `key`, or `None` when there is no such object.
    pub fn head(&self, key: &str, deadline: Instant) -> Result<Option<Head>, StoreError> {
        let sent = self.call(Call::new(Method::HEAD, Some(key)), deadline)?;
        if sent.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        expect(&sent, &[StatusCode::OK])?;
        let len = sent.headers.get(reqwest::header::CONTENT_LENGTH);
        let size = len
            .and_then(|v| v.to_str().ok()?.parse().ok())
            .ok_or_else(|| StoreError::new(Kind::Bad, "a HEAD answer without a length"))?;
        Ok(Some(Head {
            size,
            etag: etag(&sent.headers),
        }))
    }

    /// Deletes `key`. An object that is gone is deleted.
    pub fn delete(&self, key: &str, deadline: Instant) -> Result<(), StoreError> {
        let sent = self.call(Call::new(Method::DELETE, Some(key)), deadline)?;
        let ok = [
            StatusCode::NO_CONTENT,
            StatusCode::OK,
            StatusCode::NOT_FOUND,
        ];
        expect(&sent, &ok)
    }

    /// The keys and sizes of the first objects under `prefix`: at most
    /// [`MAX_PAGES`] pages of at most 1,000 each, whatever the store says.
    pub fn list(&self, prefix: &str, deadline: Instant) -> Result<Vec<(String, u64)>, StoreError> {
        let mut found = Vec::new();
        let mut token = None;
        for _ in 0..MAX_PAGES {
            let mut call = Call::new(Method::GET, None);
            call.query = vec![
                ("list-type", "2".to_owned()),
                ("max-keys", list::PAGE.to_string()),
                ("prefix", prefix.to_owned()),
            ];
            if let Some(token) = token.take() {
                call.query.push(("continuation-token", token));
            }
            let sent = self.call(call, deadline)?;
            expect(&sent, &[StatusCode::OK])?;
            let page = list::parse(&String::from_utf8_lossy(&sent.body));
            found.extend(page.entries);
            match page.next {
                Some(next) => token = Some(next),
                None => break,
            }
        }
        Ok(found)
    }
}

/// One request: what is signed and sent, and how much of the answer and
/// of the clock it may take.
#[derive(Clone)]
struct Call<'a> {
    method: Method,
    /// The object, or the bucket when `None`.
    key: Option<&'a str>,
    query: Vec<(&'static str, String)>,
    headers: Vec<(&'static str, String)>,
    payload: String,
    body: Option<Payload>,
    /// The longest body read.
    cap: usize,
    /// The longest the request may take, whatever the deadline.
    limit: Duration,
    /// Turns `true` when the caller waits no longer.
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
}

impl<'a> Call<'a> {
    /// Signs the body as of `sha256`, and asks the store to check it
    /// against the same hash with `x-amz-checksum-sha256`, which a store
    /// that takes an unsigned body checks too.
    fn checked(&mut self, sha256: &[u8; 32]) {
        use base64::Engine as _;
        self.payload = crate::text::hex(sha256);
        let checksum = base64::engine::general_purpose::STANDARD.encode(sha256);
        self.headers.push(("x-amz-checksum-sha256", checksum));
    }

    fn new(method: Method, key: Option<&'a str>) -> Self {
        Self {
            method,
            key,
            query: Vec::new(),
            headers: Vec::new(),
            payload: EMPTY_SHA256.to_owned(),
            body: None,
            cap: SMALL_BODY,
            limit: REQUEST_CAP,
            cancel: None,
        }
    }
}

/// What a request sends. A file is opened on the runtime, where its
/// pieces are read.
#[derive(Clone)]
enum Payload {
    Bytes(Vec<u8>),
    File(PathBuf, u64),
}

/// What a request got back, its body read up to a cap.
pub(super) struct Sent {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: Vec<u8>,
}

impl Client {
    /// Signs and sends `call`, and waits until `deadline` or its limit.
    fn call(&self, mut call: Call<'_>, deadline: Instant) -> Result<Sent, StoreError> {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .min(call.limit);
        if left.is_zero() {
            return Err(StoreError::new(Kind::Unavailable, "no time left"));
        }
        let cap = call.cap.max(SMALL_BODY);
        let payload = call.body.take();
        let cancel = call.cancel.take();
        let mut request = self.request(&call)?;
        self.wait(left, async move {
            request = match payload {
                Some(Payload::Bytes(bytes)) => request.body(bytes),
                Some(Payload::File(path, size)) => request.body(super::body::file(path, size)),
                None => request,
            };
            let sent = async {
                let response = request.send().await.map_err(|e| transport(&e))?;
                read(response, cap).await
            };
            let Some(mut cancel) = cancel else {
                return sent.await;
            };
            // Dropping the request closes its connection, so the store
            // sees the body cut short.
            tokio::select! {
                sent = sent => sent,
                _cancelled = cancel.wait_for(|c| *c) => {
                    Err(StoreError::new(Kind::Unavailable, "the request was cancelled"))
                }
            }
        })
    }

    /// `call` as a signed request.
    fn request(&self, call: &Call<'_>) -> Result<reqwest::RequestBuilder, StoreError> {
        let (url, host, path) = self.url(call.key, &call.query)?;
        let amz_date = (self.clock)().strftime("%Y%m%dT%H%M%SZ").to_string();
        let mut signed: Vec<(&str, &str)> = vec![
            ("host", host.as_str()),
            ("x-amz-content-sha256", call.payload.as_str()),
            ("x-amz-date", amz_date.as_str()),
        ];
        let extra = call.headers.iter().filter(|(k, _)| *k != "content-length");
        signed.extend(extra.map(|(k, v)| (*k, v.as_str())));
        let pairs: Vec<(&str, &str)> = call.query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let scope = Scope {
            region: &self.config.region,
            service: "s3",
            amz_date: &amz_date,
        };
        let req = Request {
            method: call.method.as_str(),
            path: &path,
            query: &pairs,
            headers: &signed,
            payload: &call.payload,
        };
        let auth = sigv4::authorization(&self.key, &scope, &req);
        let mut builder = self.http.request(call.method.clone(), url);
        builder = builder.header("authorization", auth);
        for (k, v) in signed.iter().filter(|(k, _)| *k != "host") {
            builder = builder.header(*k, *v);
        }
        for (k, v) in call.headers.iter().filter(|(k, _)| *k == "content-length") {
            builder = builder.header(*k, v.as_str());
        }
        Ok(builder)
    }

    /// The URL of `key`, or of the bucket when `None`, its `Host` and its
    /// encoded path.
    fn url(
        &self,
        key: Option<&str>,
        query: &[(&'static str, String)],
    ) -> Result<(reqwest::Url, String, String), StoreError> {
        let c = &self.config;
        let object = key.map(|k| sigv4::encode(k, false));
        let (host, path) = match (c.style, object) {
            (Style::Path, Some(o)) => (c.host(), format!("/{}/{o}", c.bucket)),
            (Style::Path, None) => (c.host(), format!("/{}", c.bucket)),
            (Style::Virtual, o) => (
                format!("{}.{}", c.bucket, c.host()),
                format!("/{}", o.unwrap_or_default()),
            ),
        };
        let pairs: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let q = sigv4::query(&pairs);
        let mark = if q.is_empty() { "" } else { "?" };
        let text = format!("{}://{host}{path}{mark}{q}", c.endpoint.scheme());
        let url = reqwest::Url::parse(&text).map_err(|_unparsed| {
            StoreError::new(Kind::Bad, "the store's address does not parse")
        })?;
        Ok((url, host, path))
    }

    fn wait<T: Send + 'static>(
        &self,
        left: Duration,
        work: impl Future<Output = Result<T, StoreError>> + Send + 'static,
    ) -> Result<T, StoreError> {
        let Some(rt) = self.rt.0.as_ref() else {
            return Err(StoreError::new(Kind::Unavailable, "the client stopped"));
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let task = rt.spawn(async move {
            let done = tokio::time::timeout(left, work).await;
            // The caller may have stopped waiting.
            let _sent = tx.send(done);
        });
        if let Ok(Ok(result)) = rx.recv_timeout(left + Duration::from_millis(200)) {
            result
        } else {
            task.abort();
            Err(StoreError::new(
                Kind::Unavailable,
                "the store did not answer in time",
            ))
        }
    }
}

/// A PUT of `bytes` as `key` when `only` allows.
fn put_call(key: &str, bytes: Vec<u8>, only: Only) -> Call<'_> {
    let mut call = Call::new(Method::PUT, Some(key));
    call.checked(&sigv4::sha256(&bytes));
    call.headers
        .push(("content-length", bytes.len().to_string()));
    match only {
        Only::Always => {}
        Only::New => call.headers.push(("if-none-match", "*".to_owned())),
        Only::Matching(etag) => call.headers.push(("if-match", etag)),
    }
    call.body = Some(Payload::Bytes(bytes));
    call
}

/// How long to wait after the 409 of try `tried`, counted from 0, before
/// the next: `first`, doubled for each try after. `None` after the last
/// retry, and when the wait would leave no time before `deadline`.
fn conflict_wait(first: Duration, tried: u32, now: Instant, deadline: Instant) -> Option<Duration> {
    let wait = first * 2u32.pow(tried);
    (tried < CONFLICT_RETRIES && now + wait < deadline).then_some(wait)
}

/// How long an upload of `size` bytes may take: half a minute plus a
/// second per 512 KiB.
fn upload_time(size: u64) -> Duration {
    Duration::from_secs(30 + size / (512 << 10))
}

/// Reads `response`'s body, failing past `cap` bytes.
async fn read(mut response: reqwest::Response, cap: usize) -> Result<Sent, StoreError> {
    let status = response.status();
    let headers = response.headers().clone();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| transport(&e))? {
        if body.len() + chunk.len() > cap {
            return Err(StoreError::new(Kind::Bad, "an answer longer than asked"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Sent {
        status,
        headers,
        body,
    })
}

fn transport(e: &reqwest::Error) -> StoreError {
    if e.is_timeout() {
        StoreError::new(Kind::Unavailable, "the store did not answer in time")
    } else if e.is_connect() {
        StoreError::new(Kind::Unavailable, "the store refused the connection").transient()
    } else {
        StoreError::new(Kind::Unavailable, "the request to the store failed").transient()
    }
}

fn expect(sent: &Sent, ok: &[StatusCode]) -> Result<(), StoreError> {
    if ok.contains(&sent.status) {
        Ok(())
    } else {
        Err(status_error(sent))
    }
}

/// The `ETag` of an answer, empty when there is none.
fn etag(headers: &HeaderMap) -> String {
    headers
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// The error of an answer with an unexpected status: its code and the
/// store's error code, never the URL or a header.
pub(super) fn status_error(sent: &Sent) -> StoreError {
    let text = String::from_utf8_lossy(&sent.body);
    let code = list::tag(&text, "Code")
        .filter(|c| c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(|c| format!(" {c}"))
        .unwrap_or_default();
    let kind = if sent.status.is_success() {
        Kind::Bad
    } else {
        Kind::Unavailable
    };
    let e = StoreError::new(
        kind,
        format!("the store answered {}{code}", sent.status.as_u16()),
    )
    .with_status(sent.status.as_u16());
    if sent.status.is_server_error() {
        e.transient()
    } else {
        e
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
