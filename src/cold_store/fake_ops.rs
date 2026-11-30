//! What the fake store does with a request whose signature passed.

use super::fake::{Conditions, Inner, body, error};
use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
};

/// Answers one request to `bucket`, about `key` or, when it is empty, the
/// bucket itself.
pub(super) fn run(
    inner: &mut Inner,
    method: &Method,
    headers: &HeaderMap,
    query: &str,
    bucket: &str,
    key: &str,
    payload: &Bytes,
) -> Response {
    let now = jiff::Timestamp::now() + inner.faults.clock_ahead;
    let date = vec![(header::DATE, http_date(now))];
    let name = format!("{bucket}/{key}");
    match (method.as_str(), key.is_empty()) {
        ("GET", true) if query.contains("list-type=2") => {
            inner.counts.lists += 1;
            list(inner, bucket, query)
        }
        ("PUT", false) => {
            inner.counts.puts += 1;
            if let Some(sum) = headers.get("x-amz-checksum-sha256") {
                use base64::Engine as _;
                let digest = super::sigv4::sha256(payload);
                let want = base64::engine::general_purpose::STANDARD.encode(digest);
                if sum.as_bytes() != want.as_bytes() {
                    return error(StatusCode::BAD_REQUEST, "BadDigest");
                }
                inner.counts.checksums += 1;
            }
            let conditional = headers.contains_key(header::IF_NONE_MATCH)
                || headers.contains_key(header::IF_MATCH);
            if conditional && inner.faults.conflicts > 0 {
                inner.faults.conflicts -= 1;
                return error(StatusCode::CONFLICT, "ConditionalRequestConflict");
            }
            if let Some(refused) = conditions(inner, headers, &name, payload) {
                return refused;
            }
            let mut out = date;
            if inner.faults.etagless > 0 {
                inner.faults.etagless -= 1;
            } else {
                out.push((header::ETAG, etag(payload)));
            }
            inner.objects.insert(name, (payload.to_vec(), now));
            body(StatusCode::OK, out, Vec::new())
        }
        ("GET", false) => get(inner, headers, &name, date),
        ("HEAD", false) => {
            inner.counts.heads += 1;
            if inner.faults.fail_heads > 0 {
                inner.faults.fail_heads -= 1;
                return error(StatusCode::SERVICE_UNAVAILABLE, "SlowDown");
            }
            match inner.objects.get(&name) {
                Some((bytes, _)) => {
                    let mut out = date;
                    let tag = if inner.faults.other_etags > 0 {
                        inner.faults.other_etags -= 1;
                        etag(b"another write")
                    } else {
                        etag(bytes)
                    };
                    out.push((header::ETAG, tag));
                    body(StatusCode::OK, out, bytes.clone())
                }
                None => body(StatusCode::NOT_FOUND, date, Vec::new()),
            }
        }
        ("DELETE", false) => {
            inner.counts.deletes += 1;
            inner.objects.remove(&name);
            body(StatusCode::NO_CONTENT, date, Vec::new())
        }
        _ => error(StatusCode::NOT_IMPLEMENTED, "NotImplemented"),
    }
}

/// The answer to a PUT whose `If-None-Match` or `If-Match` fails, or that
/// the faults refuse, or `None` when it writes.
fn conditions(inner: &Inner, headers: &HeaderMap, name: &str, payload: &Bytes) -> Option<Response> {
    let conditional =
        headers.contains_key(header::IF_NONE_MATCH) || headers.contains_key(header::IF_MATCH);
    match inner.faults.conditions {
        _ if !conditional => None,
        Conditions::Ignored => None,
        Conditions::Refused => Some(error(StatusCode::NOT_IMPLEMENTED, "NotImplemented")),
        Conditions::Honoured => failed(inner, headers, name),
        Conditions::Silent => failed(inner, headers, name).map(|_| {
            let tag = vec![(header::ETAG, etag(payload))];
            body(StatusCode::OK, tag, Vec::new())
        }),
    }
}

/// The answer to a PUT whose condition fails, as S3 gives it.
fn failed(inner: &Inner, headers: &HeaderMap, name: &str) -> Option<Response> {
    let only_new = headers.get(header::IF_NONE_MATCH).is_some_and(|v| v == "*");
    if only_new && inner.objects.contains_key(name) {
        return Some(error(StatusCode::PRECONDITION_FAILED, "PreconditionFailed"));
    }
    let want = headers.get(header::IF_MATCH)?;
    // No object has an empty `ETag`: S3 refuses the header as malformed.
    if want.is_empty() {
        return Some(error(StatusCode::BAD_REQUEST, "InvalidArgument"));
    }
    let Some((bytes, _)) = inner.objects.get(name) else {
        return Some(error(StatusCode::NOT_FOUND, "NoSuchKey"));
    };
    (want.as_bytes() != etag(bytes).as_bytes())
        .then(|| error(StatusCode::PRECONDITION_FAILED, "PreconditionFailed"))
}

fn get(
    inner: &mut Inner,
    headers: &HeaderMap,
    name: &str,
    mut out: Vec<(header::HeaderName, String)>,
) -> Response {
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    if range.is_some() {
        inner.counts.ranges += 1;
    } else {
        inner.counts.gets += 1;
    }
    let etagless = range.is_none() && inner.faults.etagless > 0 && inner.objects.contains_key(name);
    if etagless {
        inner.faults.etagless -= 1;
    }
    let Some((bytes, modified)) = inner.objects.get(name) else {
        return error(StatusCode::NOT_FOUND, "NoSuchKey");
    };
    out.push((header::LAST_MODIFIED, http_date(*modified)));
    if !etagless {
        out.push((header::ETAG, etag(bytes)));
    }
    let Some(range) = range else {
        return body(StatusCode::OK, out, bytes.clone());
    };
    let size = bytes.len();
    let Some((a, b)) = parse_range(range).filter(|(a, b)| a <= b && *a < size) else {
        return error(StatusCode::RANGE_NOT_SATISFIABLE, "InvalidRange");
    };
    let b = b.min(size - 1);
    let mut part = bytes[a..=b].to_vec();
    let mut shown = (a, b);
    let f = &mut inner.faults;
    if f.wrong_bytes > 0 {
        f.wrong_bytes -= 1;
        for x in &mut part {
            *x ^= 0x5a;
        }
    }
    if f.short_reads > 0 {
        f.short_reads -= 1;
        part.pop();
    }
    if f.wrong_range > 0 {
        f.wrong_range -= 1;
        shown = (a + 1, b + 1);
    }
    let (a, b) = shown;
    out.push((header::CONTENT_RANGE, format!("bytes {a}-{b}/{size}")));
    body(StatusCode::PARTIAL_CONTENT, out, part)
}

/// `bytes=A-B`, the only form Davy sends.
fn parse_range(text: &str) -> Option<(usize, usize)> {
    let (a, b) = text.strip_prefix("bytes=")?.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// One page of ListObjectsV2: `max-keys` entries, at most 1,000, after
/// the key a `continuation-token` names.
fn list(inner: &Inner, bucket: &str, query: &str) -> Response {
    let arg = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let prefix = arg("prefix").unwrap_or_default();
    let max = arg("max-keys")
        .and_then(|m| m.parse().ok())
        .unwrap_or(1000_usize)
        .min(1000);
    let start = format!("{bucket}/{prefix}");
    let after = arg("continuation-token").map(|t| format!("{bucket}/{t}"));
    let found: Vec<_> = inner
        .objects
        .range(start.clone()..)
        .take_while(|(k, _)| k.starts_with(&start))
        .filter(|(k, _)| after.as_ref().is_none_or(|a| *k > a))
        .take(max + 1)
        .collect();
    let truncated = found.len() > max;
    let mut xml = String::from("<?xml version=\"1.0\"?><ListBucketResult>");
    xml.push_str(if truncated {
        "<IsTruncated>true</IsTruncated>"
    } else {
        "<IsTruncated>false</IsTruncated>"
    });
    let page = &found[..found.len().min(max)];
    if truncated && let Some((last, _)) = page.last() {
        let token = escape(&last[bucket.len() + 1..]);
        xml.extend([
            "<NextContinuationToken>",
            &token,
            "</NextContinuationToken>",
        ]);
    }
    for (name, (bytes, _)) in page {
        let key = escape(&name[bucket.len() + 1..]);
        let size = bytes.len().to_string();
        xml.extend([
            "<Contents><Key>",
            &key,
            "</Key><Size>",
            &size,
            "</Size></Contents>",
        ]);
    }
    xml.push_str("</ListBucketResult>");
    body(
        StatusCode::OK,
        vec![(header::CONTENT_TYPE, "application/xml".into())],
        xml.into_bytes(),
    )
}

/// The `ETag` the fake gives `bytes`: quoted, from their hash, so the same
/// bytes have the same tag as on S3.
pub(super) fn etag(bytes: &[u8]) -> String {
    format!("\"{}\"", &super::sigv4::hex_sha256(bytes)[..32])
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn http_date(t: jiff::Timestamp) -> String {
    jiff::fmt::rfc2822::DateTimePrinter::new()
        .timestamp_to_rfc9110_string(&t)
        .unwrap_or_default()
}
