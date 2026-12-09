//! Gzip for the JSON answers of `/ui/api/` to a signed-in person. A
//! poll of `/ui/api/status` at the limits is 515 KB of JSON and packs to
//! about 78 KB, as "What step 11 decided" in docs/design.md measured.

use crate::http::status::accepts_gzip;
use axum::{
    body::{Body, Bytes, HttpBody, to_bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

use flate2::{Compression, write::GzEncoder};
use std::io::Write;

/// Below this many bytes gzip saves too little to be worth it.
const MIN: u64 = 1024;

/// Above this many bytes packing takes long enough to hold a runtime
/// worker, so it runs on the blocking pool.
const INLINE: usize = 64 * 1024;

/// Compresses a JSON answer of at least [`MIN`] bytes with the fast
/// level when the request accepts gzip. The layer sits behind the
/// session check, so only answers to a signed-in person pass through it,
/// and each JSON one says `Vary: Accept-Encoding`.
pub async fn json(req: Request, next: Next) -> Response {
    let gzip = accepts_gzip(req.headers());
    let mut response = next.run(req).await;
    let h = response.headers();
    if !is_json(h) || h.contains_key(header::CONTENT_ENCODING) {
        return response;
    }
    let vary = HeaderValue::from_static("Accept-Encoding");
    response.headers_mut().append(header::VARY, vary);
    let size = response.body().size_hint().exact();
    if !gzip || size.is_none_or(|n| n < MIN) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // The body is in memory, as its exact size says, so reading it fails
    // only on a bug; the answer is then an error, never half a body.
    let Ok(plain) = to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(packed) = pack(plain.clone()).await else {
        return Response::from_parts(parts, Body::from(plain));
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    let gz = HeaderValue::from_static("gzip");
    parts.headers.insert(header::CONTENT_ENCODING, gz);
    Response::from_parts(parts, Body::from(packed))
}

/// `application/json`, with or without parameters.
fn is_json(h: &HeaderMap) -> bool {
    h.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// `plain` gzipped, or `None` when packing failed and the answer goes out
/// plain.
async fn pack(plain: Bytes) -> Option<Vec<u8>> {
    if plain.len() <= INLINE {
        return gzip(&plain).ok();
    }
    tokio::task::spawn_blocking(move || gzip(&plain))
        .await
        .ok()
        .and_then(Result::ok)
}

fn gzip(plain: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut gz = GzEncoder::new(Vec::with_capacity(plain.len() / 4), Compression::fast());
    gz.write_all(plain)?;
    gz.finish()
}

#[cfg(test)]
#[path = "gzip_tests.rs"]
mod tests;
