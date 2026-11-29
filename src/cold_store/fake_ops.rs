//! What the fake store does with a request whose signature passed.

use super::fake::{Inner, body, error};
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
            let only_new = headers.get(header::IF_NONE_MATCH).is_some_and(|v| v == "*");
            if only_new && inner.objects.contains_key(&name) {
                return error(StatusCode::PRECONDITION_FAILED, "PreconditionFailed");
            }
            inner.objects.insert(name, (payload.to_vec(), now));
            body(StatusCode::OK, date, Vec::new())
        }
        ("GET", false) => get(inner, headers, &name, date),
        ("HEAD", false) => {
            inner.counts.heads += 1;
            match inner.objects.get(&name) {
                Some((bytes, _)) => body(StatusCode::OK, date, bytes.clone()),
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
    let Some((bytes, modified)) = inner.objects.get(name) else {
        return error(StatusCode::NOT_FOUND, "NoSuchKey");
    };
    out.push((header::LAST_MODIFIED, http_date(*modified)));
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

fn list(inner: &Inner, bucket: &str, query: &str) -> Response {
    let prefix = url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "prefix")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    let start = format!("{bucket}/{prefix}");
    let mut xml = String::from("<?xml version=\"1.0\"?><ListBucketResult>");
    let found = inner
        .objects
        .range(start.clone()..)
        .take_while(|(k, _)| k.starts_with(&start));
    for (name, (bytes, _)) in found.take(1000) {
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
