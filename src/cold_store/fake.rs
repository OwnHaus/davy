//! A store in the same process, for tests and for the end-to-end run
//! (`examples/fake_s3.rs`): PUT, whole and ranged GET, HEAD, DELETE and one
//! page of ListObjectsV2, path style, each request's signature checked.
//! Faults are set by hand: latency, failures, a refused key, wrong bytes,
//! short reads, conditions ignored or refused, and uploads that hang. No
//! network beyond the loopback address.

use super::{
    Config, Style,
    sigv4::{self, Key, Request, Scope},
};
use axum::{
    body::{Body, Bytes},
    extract::Request as HttpRequest,
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse as _, Response},
};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    time::Duration,
};

pub const KEY_ID: &str = "DAVYFAKEKEY";
pub const SECRET: &str = "fake/secret+of+the+test+store";

/// What goes wrong, set by a test between requests.
#[derive(Debug, Default, Clone)]
pub struct Faults {
    /// How long each answer waits.
    pub latency: Duration,
    /// Every request fails with 503.
    pub down: bool,
    /// This many next requests fail with 503.
    pub fail_next: u32,
    /// Every request fails with 404 `NoSuchBucket`, as after the bucket
    /// was deleted.
    pub no_bucket: bool,
    /// Which requests fail with 403.
    pub denied: Denied,
    /// This many next ranged reads return their bytes changed.
    pub wrong_bytes: u32,
    /// This many next ranged reads return one byte too few.
    pub short_reads: u32,
    /// This many next ranged reads name another range.
    pub wrong_range: u32,
    /// How far the store's clock runs ahead of this one.
    pub clock_ahead: Duration,
    /// What the store does with `If-Match` and `If-None-Match` on a PUT.
    pub conditions: Conditions,
    /// This many next conditional PUTs fail with 409, as AWS answers one
    /// that raced another write of the same key.
    pub conflicts: u32,
    /// This many next PUTs that write, and whole GETs that find their
    /// object, answer with no `ETag`.
    pub etagless: u32,
    /// Each PUT of a `.dlc` key, its body read, sends on this channel and
    /// hangs until the fault is cleared, then fails with 503 and writes
    /// nothing: an upload the store never finishes.
    pub hang_uploads: Option<mpsc::SyncSender<()>>,
    /// This many next HEADs that find their object answer with another
    /// `ETag`, as after another write of the key.
    pub other_etags: u32,
    /// This many next HEADs fail with 503.
    pub fail_heads: u32,
    /// This many next PUTs that write lose their answer: the object is
    /// written, and the connection breaks before the answer is whole.
    pub lost_answers: u32,
}

/// Which requests the fake refuses with 403 `AccessDenied`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Denied {
    #[default]
    Nothing,
    /// Every request, as after the key was revoked.
    All,
    /// Every DELETE, as for a key that may not delete.
    Deletes,
    /// Every GET of an object, as for a key that may write but not read.
    Reads,
    /// Every HEAD, as for a key that may not read an object's metadata.
    Heads,
}

/// What the fake does with a conditional PUT.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Conditions {
    /// Writes only when the condition holds, as S3 does.
    #[default]
    Honoured,
    /// Writes whatever the condition says, as a store that ignores it does.
    Ignored,
    /// Fails with 501, as a store that does not take the header does.
    Refused,
    /// Answers 200 to a PUT whose condition fails and writes nothing, as
    /// a store that lost a write does.
    Silent,
}

/// How many requests of each kind the store answered.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub puts: u32,
    pub gets: u32,
    pub ranges: u32,
    pub heads: u32,
    pub deletes: u32,
    pub lists: u32,
    /// The PUTs whose `x-amz-checksum-sha256` the store checked.
    pub checksums: u32,
}

#[derive(Default)]
pub(super) struct Inner {
    /// By `BUCKET/KEY`.
    pub(super) objects: BTreeMap<String, (Vec<u8>, jiff::Timestamp)>,
    pub(super) faults: Faults,
    pub(super) counts: Counts,
    /// Wakes the hung uploads when the faults change.
    changed: Arc<tokio::sync::Notify>,
}

type Shared = Arc<Mutex<Inner>>;

/// A running fake store; dropping it stops it.
pub struct Fake {
    addr: SocketAddr,
    inner: Shared,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fake {
    /// A store on a free loopback port.
    pub fn start() -> Self {
        Self::start_on(SocketAddr::from(([127, 0, 0, 1], 0))).expect("a free loopback port")
    }

    /// A store on `addr`, which the end-to-end run picks.
    pub fn start_on(addr: SocketAddr) -> std::io::Result<Self> {
        let listener = std::net::TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let inner = Shared::default();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let state = inner.clone();
        let thread = std::thread::Builder::new()
            .name("fake-s3".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime");
                rt.block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).expect("a listener");
                    let app = axum::Router::new().fallback(move |req: HttpRequest| {
                        let state = state.clone();
                        async move { answer(&state, req).await }
                    });
                    let quit = async {
                        let _stopped = stopped.await;
                    };
                    let _served = axum::serve(listener, app)
                        .with_graceful_shutdown(quit)
                        .await;
                });
            })?;
        Ok(Self {
            addr,
            inner,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The config of `bucket` and `prefix` on this store.
    pub fn config(&self, bucket: &str, prefix: &str) -> Config {
        let store = if prefix.is_empty() {
            format!("s3://{bucket}")
        } else {
            format!("s3://{bucket}/{prefix}")
        };
        Config::new(&store, &self.endpoint(), "us-east-1", Style::Path).expect("a valid store")
    }

    pub fn key() -> Key {
        Key::new(KEY_ID.into(), SECRET.into())
    }

    /// The faults, to change.
    pub fn faults(&self) -> FaultsGuard<'_> {
        FaultsGuard(lock(&self.inner))
    }

    pub fn counts(&self) -> Counts {
        lock(&self.inner).counts
    }

    /// Every `BUCKET/KEY` and its size.
    pub fn objects(&self) -> Vec<(String, usize)> {
        let inner = lock(&self.inner);
        inner
            .objects
            .iter()
            .map(|(k, (b, _))| (k.clone(), b.len()))
            .collect()
    }

    /// The bytes of `BUCKET/KEY`.
    pub fn object(&self, key: &str) -> Option<Vec<u8>> {
        lock(&self.inner).objects.get(key).map(|(b, _)| b.clone())
    }

    /// Writes `BUCKET/KEY` behind Davy's back.
    pub fn put(&self, key: &str, bytes: Vec<u8>) {
        lock(&self.inner)
            .objects
            .insert(key.to_owned(), (bytes, jiff::Timestamp::now()));
    }

    /// Makes `BUCKET/KEY` look written `by` earlier, as if that long had
    /// passed since.
    pub fn backdate(&self, key: &str, by: Duration) {
        if let Some((_, at)) = lock(&self.inner).objects.get_mut(key) {
            *at = at.checked_sub(by).unwrap_or(*at);
        }
    }

    /// Removes `BUCKET/KEY` behind Davy's back.
    pub fn remove(&self, key: &str) -> bool {
        lock(&self.inner).objects.remove(key).is_some()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        // A hung upload would keep the graceful shutdown waiting.
        drop(self.faults().hang_uploads.take());
        if let Some(stop) = self.stop.take() {
            let _sent = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

pub struct FaultsGuard<'a>(MutexGuard<'a, Inner>);

impl Drop for FaultsGuard<'_> {
    fn drop(&mut self) {
        self.0.changed.notify_waiters();
    }
}

impl std::ops::Deref for FaultsGuard<'_> {
    type Target = Faults;
    fn deref(&self) -> &Faults {
        &self.0.faults
    }
}

impl std::ops::DerefMut for FaultsGuard<'_> {
    fn deref_mut(&mut self) -> &mut Faults {
        &mut self.0.faults
    }
}

fn lock(inner: &Shared) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn answer(state: &Shared, req: HttpRequest) -> Response {
    let latency = lock(state).faults.latency;
    if !latency.is_zero() {
        tokio::time::sleep(latency).await;
    }
    let (parts, body) = req.into_parts();
    let Ok(body) = axum::body::to_bytes(body, 64 << 20).await else {
        return error(StatusCode::BAD_REQUEST, "IncompleteBody");
    };
    let path = parts.uri.path().to_owned();
    let query = parts.uri.query().unwrap_or_default().to_owned();
    if let Err(code) = verify(&parts.method, &path, &query, &parts.headers, &body) {
        return error(StatusCode::FORBIDDEN, code);
    }
    let upload = std::path::Path::new(&path)
        .extension()
        .is_some_and(|e| e == "dlc" || e == "dsc");
    if parts.method == Method::PUT && upload && hang(state).await {
        return error(StatusCode::SERVICE_UNAVAILABLE, "SlowDown");
    }
    let mut inner = lock(state);
    if skewed(
        &parts.headers,
        jiff::Timestamp::now() + inner.faults.clock_ahead,
    ) {
        return error(StatusCode::FORBIDDEN, "RequestTimeTooSkewed");
    }
    if let Some(failed) = injected(&mut inner.faults) {
        return failed;
    }
    let host = parts
        .headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok());
    let Some((bucket, key)) = split(host, &path) else {
        return error(StatusCode::BAD_REQUEST, "InvalidURI");
    };
    let denied = match inner.faults.denied {
        Denied::Deletes => parts.method == Method::DELETE,
        Denied::Reads => parts.method == Method::GET && !key.is_empty(),
        Denied::Heads => parts.method == Method::HEAD,
        Denied::Nothing | Denied::All => false,
    };
    if denied {
        return error(StatusCode::FORBIDDEN, "AccessDenied");
    }
    let answered = super::fake_ops::run(
        &mut inner,
        &parts.method,
        &parts.headers,
        &query,
        &bucket,
        &key,
        &body,
    );
    let wrote = parts.method == Method::PUT && answered.status().is_success();
    if wrote && inner.faults.lost_answers > 0 {
        inner.faults.lost_answers -= 1;
        return cut_off(answered);
    }
    answered
}

/// `answered` with its body broken off: the client gets the status, then
/// an error where the rest should be, as of a connection that broke.
fn cut_off(answered: Response) -> Response {
    let (tx, cut) = http_body_util::channel::Channel::<Bytes, std::io::Error>::new(1);
    tx.abort(std::io::Error::other("the connection broke"));
    let (parts, _body) = answered.into_parts();
    Response::from_parts(parts, Body::new(cut))
}

/// Waits while `hang_uploads` is set, after it says an upload hangs.
/// Whether it was set.
async fn hang(state: &Shared) -> bool {
    let Some(hung) = lock(state).faults.hang_uploads.clone() else {
        return false;
    };
    let _gone = hung.send(());
    loop {
        let changed = Arc::clone(&lock(state).changed);
        let woken = changed.notified();
        tokio::pin!(woken);
        // Registered before the look, so a change between the two wakes it.
        woken.as_mut().enable();
        if lock(state).faults.hang_uploads.is_none() {
            return true;
        }
        woken.await;
    }
}

/// The failure a fault injects into this request, if any.
fn injected(faults: &mut Faults) -> Option<Response> {
    if faults.denied == Denied::All {
        return Some(error(StatusCode::FORBIDDEN, "AccessDenied"));
    }
    if faults.down {
        return Some(error(StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable"));
    }
    if faults.fail_next > 0 {
        faults.fail_next -= 1;
        return Some(error(StatusCode::SERVICE_UNAVAILABLE, "SlowDown"));
    }
    if faults.no_bucket {
        return Some(error(StatusCode::NOT_FOUND, "NoSuchBucket"));
    }
    None
}

/// Whether the request was signed more than 15 min off the store's clock
/// `now`, which a store refuses.
fn skewed(headers: &HeaderMap, now: jiff::Timestamp) -> bool {
    let signed = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| jiff::fmt::strtime::parse("%Y%m%dT%H%M%SZ", v).ok())
        .and_then(|t| t.to_datetime().ok())
        .and_then(|t| jiff::tz::TimeZone::UTC.to_timestamp(t).ok());
    signed.is_none_or(|t| t.duration_since(now).abs() > jiff::SignedDuration::from_mins(15))
}

/// The bucket and the decoded key of a path-style path.
/// The bucket and the key a request names: both in the path, or the
/// bucket in a host `BUCKET.localhost`, as a virtual-hosted request names
/// it.
fn split(host: Option<&str>, path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix('/')?;
    let named = host
        .map(|h| h.rsplit_once(':').map_or(h, |(name, _)| name))
        .and_then(|name| name.strip_suffix(".localhost"));
    let (bucket, key) = match named {
        Some(bucket) => (bucket, rest),
        None => rest.split_once('/').unwrap_or((rest, "")),
    };
    let key = url::form_urlencoded::parse(format!("k={}", key.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    (!bucket.is_empty()).then(|| (bucket.to_owned(), key))
}

/// Checks the request's signature and its payload hash as a store does.
fn verify(
    method: &Method,
    path: &str,
    query: &str,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<(), &'static str> {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let auth = get("authorization").ok_or("MissingSecurityHeader")?;
    let payload = get("x-amz-content-sha256").ok_or("MissingSecurityHeader")?;
    let amz_date = get("x-amz-date").ok_or("MissingSecurityHeader")?;
    if payload != sigv4::hex_sha256(body) && !(body.is_empty() && payload == sigv4::EMPTY_SHA256) {
        return Err("XAmzContentSHA256Mismatch");
    }
    let signed = auth
        .split("SignedHeaders=")
        .nth(1)
        .and_then(|s| s.split(',').next())
        .ok_or("AuthorizationHeaderMalformed")?;
    let mut lines: Vec<(&str, &str)> = Vec::new();
    for name in signed.split(';') {
        lines.push((name, get(name).ok_or("AuthorizationHeaderMalformed")?));
    }
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let pairs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let scope = Scope {
        region: "us-east-1",
        service: "s3",
        amz_date,
    };
    let req = Request {
        method: method.as_str(),
        path,
        query: &pairs,
        headers: &lines,
        payload,
    };
    let want = sigv4::authorization(&Fake::key(), &scope, &req);
    if want == auth {
        Ok(())
    } else {
        Err("SignatureDoesNotMatch")
    }
}

pub(super) fn error(status: StatusCode, code: &str) -> Response {
    let xml = format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code></Error>");
    (status, [(header::CONTENT_TYPE, "application/xml")], xml).into_response()
}

pub(super) fn body(
    status: StatusCode,
    headers: Vec<(header::HeaderName, String)>,
    bytes: Vec<u8>,
) -> Response {
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    for (name, value) in headers {
        if let Ok(value) = value.parse() {
            response.headers_mut().insert(name, value);
        }
    }
    response
}
