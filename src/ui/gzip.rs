//! Gzip for the JSON answers of `/ui/api/`. A poll of `/ui/api/status`
//! at the limits is about 500 KB of JSON, so a phone on a slow link
//! during an outage waits for a tenth of that instead.

use crate::http::status::accepts_gzip;
use axum::{
    body::{Body, HttpBody, to_bytes},
    extract::Request,
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use flate2::{Compression, write::GzEncoder};
use std::io::Write;

/// Below this many bytes gzip saves too little to be worth it.
const MIN: u64 = 1024;

/// Compresses a JSON answer of at least [`MIN`] bytes with the fast
/// level when the request accepts gzip. Every JSON answer says
/// `Vary: Accept-Encoding`.
pub async fn json(req: Request, next: Next) -> Response {
    let gzip = accepts_gzip(req.headers());
    let mut response = next.run(req).await;
    let h = response.headers();
    let is_json = h
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
    if !is_json || h.contains_key(header::CONTENT_ENCODING) {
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
    let Ok(packed) = pack(&plain) else {
        return Response::from_parts(parts, Body::from(plain));
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    let gz = HeaderValue::from_static("gzip");
    parts.headers.insert(header::CONTENT_ENCODING, gz);
    Response::from_parts(parts, Body::from(packed))
}

fn pack(plain: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut gz = GzEncoder::new(Vec::with_capacity(plain.len() / 4), Compression::fast());
    gz.write_all(plain)?;
    gz.finish()
}
