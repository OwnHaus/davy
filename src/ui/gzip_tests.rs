//! The gzip layer on a router of its own: which answers it packs, and the
//! headers each one leaves with.

use super::json;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Path,
    http::{Request, header},
    middleware,
    response::Response,
    routing::get,
};
use flate2::read::GzDecoder;
use std::io::Read;
use tower::ServiceExt;

/// A JSON array of `n` bytes.
fn array(n: usize) -> String {
    format!("[{}]", "1,".repeat((n - 3) / 2) + "1")
}

/// A router that answers `GET /{n}` with `n` bytes of JSON of type
/// `kind`, behind the gzip layer.
fn app(kind: &'static str) -> Router {
    let route =
        get(move |Path(n): Path<usize>| async move { ([(header::CONTENT_TYPE, kind)], array(n)) });
    Router::new()
        .route("/{n}", route)
        .layer(middleware::from_fn(json))
}

async fn call(app: Router, method: &str, n: usize, encoding: &str) -> Response {
    let req = Request::builder()
        .method(method)
        .uri(format!("/{n}"))
        .header(header::ACCEPT_ENCODING, encoding)
        .body(Body::empty())
        .unwrap();
    app.oneshot(req).await.unwrap()
}

/// `name` of `r` as text, if it has it.
fn header(r: &Response, name: header::HeaderName) -> Option<&str> {
    r.headers().get(name).map(|v| v.to_str().unwrap())
}

async fn body(r: Response) -> Vec<u8> {
    to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()
}

fn gunzip(packed: &[u8]) -> Vec<u8> {
    let mut plain = Vec::new();
    GzDecoder::new(packed).read_to_end(&mut plain).unwrap();
    plain
}

#[tokio::test]
async fn a_large_answer_is_packed_with_its_packed_length() {
    // 4 KiB packs on the worker, 200 KiB on the blocking pool.
    for n in [4096, 200_000] {
        let r = call(app("application/json"), "GET", n, "gzip, deflate, br").await;
        assert_eq!(header(&r, header::CONTENT_ENCODING), Some("gzip"));
        assert_eq!(header(&r, header::VARY), Some("Accept-Encoding"));
        let length: usize = header(&r, header::CONTENT_LENGTH).unwrap().parse().unwrap();
        let packed = body(r).await;
        assert_eq!(length, packed.len());
        assert!(packed.len() < n, "{} of {n}", packed.len());
        assert_eq!(gunzip(&packed), array(n).into_bytes());
    }
}

#[tokio::test]
async fn an_answer_under_a_kib_stays_plain_and_says_vary() {
    let r = call(app("application/json"), "GET", 1023, "gzip").await;
    assert_eq!(header(&r, header::CONTENT_ENCODING), None);
    assert_eq!(header(&r, header::VARY), Some("Accept-Encoding"));
    assert_eq!(header(&r, header::CONTENT_LENGTH), Some("1023"));
    assert_eq!(body(r).await, array(1023).into_bytes());
}

#[tokio::test]
async fn a_head_has_the_headers_of_the_packed_get_and_no_body() {
    let r = call(app("application/json"), "HEAD", 4096, "gzip").await;
    assert_eq!(header(&r, header::CONTENT_ENCODING), Some("gzip"));
    assert_eq!(header(&r, header::VARY), Some("Accept-Encoding"));
    let get = call(app("application/json"), "GET", 4096, "gzip").await;
    assert_eq!(
        header(&r, header::CONTENT_LENGTH),
        header(&get, header::CONTENT_LENGTH)
    );
    assert_eq!(body(r).await, b"");
}

#[tokio::test]
async fn only_application_json_is_packed_with_or_without_parameters() {
    let cases = [
        (
            "application/json; charset=utf-8",
            Some("gzip"),
            Some("Accept-Encoding"),
        ),
        ("Application/JSON", Some("gzip"), Some("Accept-Encoding")),
        ("application/jsonl", None, None),
        ("application/json-seq", None, None),
        ("text/plain", None, None),
    ];
    for (kind, coding, vary) in cases {
        let r = call(app(kind), "GET", 4096, "gzip").await;
        let got = (
            header(&r, header::CONTENT_ENCODING),
            header(&r, header::VARY),
        );
        assert_eq!(got, (coding, vary), "{kind}");
    }
}

#[tokio::test]
async fn a_request_that_refuses_gzip_gets_plain_json() {
    for encoding in ["identity", "gzip;q=0", "br"] {
        let r = call(app("application/json"), "GET", 4096, encoding).await;
        assert_eq!(header(&r, header::CONTENT_ENCODING), None, "{encoding}");
        assert_eq!(header(&r, header::VARY), Some("Accept-Encoding"));
        assert_eq!(body(r).await, array(4096).into_bytes());
    }
}
