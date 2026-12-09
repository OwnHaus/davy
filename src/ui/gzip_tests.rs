//! Gzip of the web UI's JSON answers, tried on the status poll.

use super::{super::request, site};
use axum::body::{Body, to_bytes};
use flate2::read::GzDecoder;
use serde_json::Value;
use std::io::Read;
use tower::ServiceExt;

/// The status poll with `Accept-Encoding` set to `encoding`: its
/// `Content-Encoding`, its `Vary` and its body's bytes.
async fn poll(s: &super::Site, encoding: &str) -> (Option<String>, String, Vec<u8>) {
    let headers = [("cookie", s.cookie.as_str()), ("accept-encoding", encoding)];
    let req = request("GET", "/ui/api/status", &headers).body(Body::empty());
    let r = s.ui.app.clone().oneshot(req.unwrap()).await.unwrap();
    assert_eq!(r.status(), 200);
    let header = |name| {
        r.headers()
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
    };
    let (coding, vary) = (header("content-encoding"), header("vary").unwrap());
    let body = to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec();
    (coding, vary, body)
}

#[tokio::test]
async fn the_status_poll_comes_gzipped_when_the_browser_accepts_it() {
    let s = site().await;
    for _ in 0..6 {
        s.incident(&super::token("ci"));
    }
    let (coding, vary, plain) = poll(&s, "identity").await;
    assert_eq!((coding, vary.as_str()), (None, "Accept-Encoding"));
    assert!(
        plain.len() >= 1024,
        "{} bytes is below gzip's floor",
        plain.len()
    );
    let (coding, vary, packed) = poll(&s, "gzip, deflate, br").await;
    assert_eq!(
        (coding.as_deref(), vary.as_str()),
        (Some("gzip"), "Accept-Encoding")
    );
    assert!(
        packed.len() < plain.len(),
        "{} of {}",
        packed.len(),
        plain.len()
    );
    let mut unpacked = Vec::new();
    GzDecoder::new(packed.as_slice())
        .read_to_end(&mut unpacked)
        .unwrap();
    let parse = |b: &[u8]| serde_json::from_slice::<Value>(b).unwrap();
    assert_eq!(parse(&unpacked), parse(&plain));
    let (coding, _, _) = poll(&s, "gzip;q=0").await;
    assert_eq!(coding, None);
}
