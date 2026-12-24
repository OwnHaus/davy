//! The HTTP side of a tracker's send: one request to its fixed host, its
//! answer read up to a bound, and the wait a rate limit names. See
//! "GitHub and Linear" in docs/design.md.

use super::{Channel, Failed, SEND_TIMEOUT, Sent, store::Due};
use crate::{event::Timestamp, net};
use reqwest::{
    Method,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue},
};
use std::time::Duration;

/// The most bytes of an answer read: 1 MiB, and 8 MiB for a page of 15
/// GitHub issues, whose bodies are up to 64 KiB of characters each.
pub(super) const MOST: usize = 1024 * 1024;
pub(super) const MOST_LIST: usize = 8 * 1024 * 1024;
/// The answers above [`MOST`] read at once, so up to 100 channels looking
/// for their issues hold at most 32 MiB of pages, not 800.
static LISTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
/// The longest wait a rate limit sets.
const MAX_WAIT: Duration = Duration::from_secs(3600);

/// Where a tracker's rows go: its client, and in tests the port of a fake
/// that stands for the fixed host.
pub(super) struct Reach<'a> {
    pub client: &'a net::Client,
    pub port: Option<u16>,
}

impl Reach<'_> {
    /// `url`, a fixed host's, aimed at the fake's port in a test.
    fn aimed(&self, url: &str) -> String {
        match (self.port, url::Url::parse(url)) {
            (Some(port), Ok(mut u)) => {
                u.set_port(Some(port)).unwrap_or_default();
                u.to_string()
            }
            _ => url.to_owned(),
        }
    }
}

/// An answer: its status, its headers and its body, `None` when it was
/// longer than the bound or broke off.
pub(super) struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Option<Vec<u8>>,
}

impl Reply {
    /// The body as JSON of `T`, `None` when it is none.
    pub(super) fn json<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_slice(self.body.as_deref()?).ok()
    }
}

/// One request of `method` to `url` with the credential `auth` as the
/// `Authorization` header, marked sensitive, and `headers`; one that may
/// read over [`MOST`] waits its turn among [`LISTS`]. A request that
/// gets no answer fails to be tried again, in words without the URL.
pub(super) async fn call(
    reach: &Reach<'_>,
    (method, url): (Method, &str),
    auth: &str,
    headers: &[(&'static str, &'static str)],
    body: Option<String>,
    most: usize,
) -> Result<Reply, Failed> {
    let mut value = HeaderValue::from_str(auth)
        .map_err(|_not_a_value| Failed::for_good("the stored credential is not a header value"))?;
    value.set_sensitive(true);
    let mut request = reach
        .client
        .request(method, &reach.aimed(url))
        .map_err(|e| e.to_string())?
        .timeout(SEND_TIMEOUT)
        .header(AUTHORIZATION, value);
    for &(name, value) in headers {
        request = request.header(name, value);
    }
    if let Some(body) = body {
        request = request.header(CONTENT_TYPE, "application/json").body(body);
    }
    let _list = if most > MOST {
        Some(LISTS.acquire().await.map_err(|e| e.to_string())?)
    } else {
        None
    };
    let mut response = request.send().await.map_err(|e| {
        if net::not_public(&e) {
            net::NotPublic.to_string()
        } else {
            net::error_text(e)
        }
    })?;
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    let mut bytes = Vec::new();
    let body = loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= most => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break Some(bytes),
            Ok(Some(_)) | Err(_) => break None,
        }
    };
    Ok(Reply {
        status,
        headers,
        body,
    })
}

/// The wait the rate limit headers of an answer name at `now`: `retry-after`
/// in seconds, or `x-ratelimit-reset` when `x-ratelimit-remaining` is 0,
/// at least a second and an hour at most.
pub(super) fn wait(headers: &HeaderMap, now: Timestamp) -> Option<Duration> {
    let number =
        |name: &str| -> Option<i64> { headers.get(name)?.to_str().ok()?.trim().parse().ok() };
    let seconds = number("retry-after").or_else(|| {
        (number("x-ratelimit-remaining")? == 0)
            .then(|| number("x-ratelimit-reset"))
            .flatten()
            .map(|reset| reset.saturating_sub(now.div_euclid(1000)))
    })?;
    let seconds = u64::try_from(seconds.max(1)).unwrap_or(1);
    Some(Duration::from_secs(seconds).min(MAX_WAIT))
}

/// Sends tracker row `due` at `now` through `reach`.
pub(super) async fn send(reach: &Reach<'_>, to: &Channel, due: &Due, now: Timestamp) -> Sent {
    match to {
        Channel::GitHub { url, token, labels } => {
            super::github::send(reach, (url, token, labels), due, now).await
        }
        Channel::Linear { url, key, team } => {
            super::linear::send(reach, (url, key, team), due, now).await
        }
        _ => Err(Failed::for_good("not a tracker channel")),
    }
}
