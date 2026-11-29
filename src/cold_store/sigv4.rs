//! AWS Signature Version 4, as S3-compatible stores take it: the request
//! is signed in its `Authorization` header, never in a URL, so the key
//! never reaches a log line that holds one.

use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::{Digest as _, Sha256};

/// The SHA-256 of an empty body, which a GET, HEAD or DELETE signs.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// A key id and its secret. The secret is never printed: `Debug` shows
/// the id only.
#[derive(Clone)]
pub struct Key {
    pub id: String,
    secret: String,
}

impl Key {
    pub fn new(id: String, secret: String) -> Self {
        Self { id, secret }
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(<redacted>)")
    }
}

/// What a signature covers.
pub struct Request<'a> {
    pub method: &'a str,
    /// The path as sent, each segment already percent-encoded.
    pub path: &'a str,
    /// The query, not encoded.
    pub query: &'a [(&'a str, &'a str)],
    /// The headers to sign, `host` and `x-amz-date` among them, with
    /// lowercase names.
    pub headers: &'a [(&'a str, &'a str)],
    /// The hex SHA-256 of the body, or `UNSIGNED-PAYLOAD`.
    pub payload: &'a str,
}

/// Where and when a request is signed.
pub struct Scope<'a> {
    pub region: &'a str,
    pub service: &'a str,
    /// `YYYYMMDDTHHMMSSZ`, as sent in `x-amz-date`.
    pub amz_date: &'a str,
}

/// The value of the `Authorization` header for `req`.
pub fn authorization(key: &Key, scope: &Scope<'_>, req: &Request<'_>) -> String {
    let (signed, canonical) = canonical_request(req);
    let date = scope.amz_date.get(..8).unwrap_or_default();
    let credential = format!("{date}/{}/{}/aws4_request", scope.region, scope.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{credential}\n{}",
        scope.amz_date,
        hex_sha256(canonical.as_bytes())
    );
    let mut k = hmac(format!("AWS4{}", key.secret).as_bytes(), date.as_bytes());
    for part in [scope.region, scope.service, "aws4_request"] {
        k = hmac(&k, part.as_bytes());
    }
    let signature = crate::text::hex(&hmac(&k, to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential}, SignedHeaders={signed}, Signature={signature}",
        key.id
    )
}

/// The signed header names and the canonical request.
fn canonical_request(req: &Request<'_>) -> (String, String) {
    let mut headers: Vec<(String, String)> = req
        .headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), collapse(v)))
        .collect();
    headers.sort();
    let signed = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let mut lines = String::new();
    for (k, v) in &headers {
        lines.extend([k.as_str(), ":", v.as_str(), "\n"]);
    }
    let canonical = format!(
        "{}\n{}\n{}\n{lines}\n{signed}\n{}",
        req.method,
        req.path,
        query(req.query),
        req.payload
    );
    (signed, canonical)
}

/// The query, each name and value encoded, sorted by name then value.
pub fn query(pairs: &[(&str, &str)]) -> String {
    let mut encoded: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (encode(k, true), encode(v, true)))
        .collect();
    encoded.sort();
    encoded
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// `s` percent-encoded as SigV4 wants: every byte but the unreserved
/// ones, and `/` too unless `slash` is false.
pub fn encode(s: &str, slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || (b == b'/' && !slash) {
            out.push(char::from(b));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 15)]));
        }
    }
    out
}

/// A header value trimmed, with each run of spaces as one.
fn collapse(v: &str) -> String {
    v.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn hex_sha256(bytes: &[u8]) -> String {
    crate::text::hex(&sha256(bytes))
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    // HMAC takes a key of any length, so this never fails.
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else {
        return Vec::new();
    };
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

#[cfg(test)]
#[path = "sigv4_tests.rs"]
mod tests;
