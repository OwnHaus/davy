//! The public status pages, answered from the [`StatusCache`] in a layer
//! around the whole router, outside `protect`, with headers of their own
//! ("Serving" under "A public status page" in docs/design.md). The layer
//! reads the path, the host and the request headers that pick an encoding
//! and a version, and nothing else: no cookie, no `Authorization` and no
//! body, so every reader gets the same bytes.

use crate::status::cache::{self, Miss, Served, StatusCache};
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use std::{path::Path, sync::Arc};

/// The longest path the layer reads, in bytes, checked before anything else.
const MAX_PATH: usize = 256;
/// The page, the notice pages and the JSON.
const PAGE_CACHE: &str = "public, max-age=30, stale-while-revalidate=60, stale-if-error=3600";
const FEED_CACHE: &str = "public, max-age=60, stale-while-revalidate=60, stale-if-error=3600";
/// The policy of what is not the page: the JSON, the feed and refusals.
const NO_CSP: &str = "default-src 'none'; frame-ancestors 'none'";
/// How long a reader waits after a 503, in seconds.
const RETRY_AFTER: &str = "5";

/// The cache of `data`'s status pages, linking pages without a host under
/// `public`, or `None` without `--unstable-status`.
pub fn cache(data: &Path, public: &url::Url, on: bool) -> anyhow::Result<Option<Arc<StatusCache>>> {
    if !on {
        return Ok(None);
    }
    let (db, notices) = (crate::store::open(data)?, crate::store::open(data)?);
    let clock = Box::new(crate::time::now_ms);
    Ok(Some(StatusCache::new(db, notices, public.clone(), clock)))
}

/// The first pass, before the server tells systemd it is ready, so the
/// first reader finds the pages. A failure is logged and the task tries
/// again each second. A page whose build failed is still known by its
/// host, which answers 503 on its routes and 404 elsewhere. Only when the
/// store cannot be read at all is no host known, and a status host then
/// reaches the router as the main host does, with the web UI and MCP
/// refusing it: failing the start instead would let a status page stop
/// ingest and alerting.
pub async fn warm(cache: Option<&Arc<StatusCache>>) {
    if let Some(cache) = cache
        && let Err(e) = cache.minute().await
    {
        cache.warn(format_args!("not built: {e:#}"));
    }
}

/// The task that keeps `cache`, which waits for ever without one.
pub async fn keep(cache: Option<Arc<StatusCache>>) {
    match cache {
        Some(cache) => cache::run(cache).await,
        None => std::future::pending().await,
    }
}

/// `router` with the status routes of `cache` in front, or `router` alone
/// without the flag, where those paths answer the router's 404.
pub fn layer(router: Router, cache: Option<Arc<StatusCache>>) -> Router {
    match cache {
        Some(cache) => router.layer(middleware::from_fn_with_state(cache, dispatch)),
        None => router,
    }
}

/// What a status path names on its page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Page,
    Json,
    Feed,
    Notice(i64),
}

/// The route of `rest`, the path past the page's root, which is `root`
/// itself for the page: `""` under `/status/{slug}`, `/` on a host.
fn route(rest: &str, root: &str) -> Option<Route> {
    match rest {
        _ if rest == root => Some(Route::Page),
        "/status.json" => Some(Route::Json),
        "/feed.atom" => Some(Route::Feed),
        _ => {
            let id = rest.strip_prefix("/incidents/")?;
            let decimal = !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && (id == "0" || !id.starts_with('0'));
            decimal.then(|| id.parse().ok().map(Route::Notice))?
        }
    }
}

async fn dispatch(State(cache): State<Arc<StatusCache>>, req: Request, next: Next) -> Response {
    let host = super::request_host(&req);
    let path = req.uri().path();
    let on_host = host.as_deref().and_then(|h| cache.on_host(h));
    let status_path = path == "/status" || path.starts_with("/status/");
    if on_host.is_none() && !status_path {
        return next.run(req).await;
    }
    if path.len() > MAX_PATH {
        return refuse(StatusCode::NOT_FOUND, "no such page");
    }
    let (page, route) = match on_host {
        Some(page) => (Some(page), route(path, "/")),
        None if host.is_none() => {
            return refuse(StatusCode::BAD_REQUEST, "the request names no one host");
        }
        None => {
            let rest = path.strip_prefix("/status/").unwrap_or_default();
            let (slug, rest) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            (cache.on_slug(slug), route(rest, ""))
        }
    };
    let Some(route) = route else {
        return refuse(StatusCode::NOT_FOUND, "no such page");
    };
    let head = match *req.method() {
        Method::GET => false,
        Method::HEAD => true,
        _ => return refuse(StatusCode::METHOD_NOT_ALLOWED, "only GET and HEAD"),
    };
    let Some(page) = page else {
        return refuse(StatusCode::NOT_FOUND, "no such page");
    };
    let Some(page) = page else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "the page is not built, try again",
        );
    };
    answer(&cache, &page, route, req.headers(), head).await
}

/// The answer to `route` of `page` for a request with `headers`.
async fn answer(
    cache: &Arc<StatusCache>,
    page: &Arc<Served>,
    route: Route,
    headers: &HeaderMap,
    head: bool,
) -> Response {
    let r = &page.rendered;
    match route {
        Route::Page => respond(headers, head, &r.html, Kind::Html),
        Route::Json => respond(headers, head, &r.json, Kind::Json),
        Route::Feed => respond(headers, head, &r.feed, Kind::Feed),
        Route::Notice(id) => match cache.notice(page, id).await {
            Ok(Some(body)) => respond(headers, head, &body, Kind::Html),
            Ok(None) => refuse(StatusCode::NOT_FOUND, "no such page"),
            Err(Miss::Busy) => refuse(StatusCode::SERVICE_UNAVAILABLE, "busy, try again"),
            Err(Miss::Failed(e)) => {
                cache.warn(format_args!("notice {id}: {e}"));
                refuse(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the page could not be read",
                )
            }
        },
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Html,
    Json,
    Feed,
}

impl Kind {
    fn content_type(self) -> &'static str {
        match self {
            Self::Html => "text/html; charset=utf-8",
            Self::Json => "application/json",
            Self::Feed => "application/atom+xml; charset=utf-8",
        }
    }
}

/// `body` as the request with `headers` takes it: gzip when it accepts
/// gzip, `304` when it holds that encoding's `ETag`, no bytes for `HEAD`.
fn respond(headers: &HeaderMap, head: bool, body: &cache::Body, kind: Kind) -> Response {
    let gzip = accepts_gzip(headers);
    let (bytes, etag) = if gzip {
        (&body.gzip, &body.etag_gz)
    } else {
        (&body.plain, &body.etag)
    };
    let fresh = holds(headers, etag);
    let mut response = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else if head {
        ().into_response()
    } else {
        bytes.clone().into_response()
    };
    let h = response.headers_mut();
    common(h);
    let cache_control = match kind {
        Kind::Feed => FEED_CACHE,
        Kind::Html | Kind::Json => PAGE_CACHE,
    };
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    if let Ok(etag) = HeaderValue::from_str(etag) {
        h.insert(header::ETAG, etag);
    }
    if fresh {
        return response;
    }
    let csp = match kind {
        Kind::Html => crate::status::html::csp(),
        Kind::Json | Kind::Feed => NO_CSP,
    };
    let fixed = [
        (header::CONTENT_TYPE, kind.content_type()),
        (header::CONTENT_SECURITY_POLICY, csp),
    ];
    for (name, value) in fixed {
        h.insert(name, HeaderValue::from_static(value));
    }
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
    if gzip {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    if matches!(kind, Kind::Json | Kind::Feed) {
        h.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
    }
    response
}

/// The headers of every status response.
fn common(h: &mut HeaderMap) {
    let fixed = [
        (header::VARY, "Accept-Encoding"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    for (name, value) in fixed {
        h.insert(name, HeaderValue::from_static(value));
    }
}

/// A refusal, which no cache keeps.
fn refuse(status: StatusCode, why: &'static str) -> Response {
    let mut response = (status, why).into_response();
    let h = response.headers_mut();
    common(h);
    let fixed = [
        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::CONTENT_SECURITY_POLICY, NO_CSP),
    ];
    for (name, value) in fixed {
        h.insert(name, HeaderValue::from_static(value));
    }
    if status == StatusCode::METHOD_NOT_ALLOWED {
        h.insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
    }
    if status == StatusCode::SERVICE_UNAVAILABLE {
        h.insert(header::RETRY_AFTER, HeaderValue::from_static(RETRY_AFTER));
    }
    response
}

/// Whether `Accept-Encoding` takes gzip with a weight above 0.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    list(headers, header::ACCEPT_ENCODING).any(|item| {
        let mut parts = item.split(';').map(str::trim);
        let name = parts.next().unwrap_or_default();
        let gzip = name.eq_ignore_ascii_case("gzip") || name.eq_ignore_ascii_case("x-gzip");
        let weight = parts
            .find_map(|p| p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")))
            .map_or(Some(1.0), |q| q.parse::<f32>().ok());
        gzip && weight.is_some_and(|q| q > 0.0)
    })
}

/// Whether `If-None-Match` names `etag`, compared weakly as RFC 9110
/// asks, or is `*`.
fn holds(headers: &HeaderMap, etag: &str) -> bool {
    list(headers, header::IF_NONE_MATCH)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

/// The items of every `name` header, split at commas.
fn list(headers: &HeaderMap, name: header::HeaderName) -> impl Iterator<Item = &str> {
    headers
        .get_all(name)
        .into_iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "status_reads_tests.rs"]
mod reads_tests;
