//! The published vectors: three of the AWS SigV4 test suite and the four
//! header-signed examples of the S3 documentation.

use super::*;

const SUITE: (&str, &str) = ("AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY");
const S3: (&str, &str) = (
    "AKIAIOSFODNN7EXAMPLE",
    "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
);

fn sign(key: (&str, &str), scope: (&str, &str, &str), req: &Request<'_>) -> String {
    let key = Key::new(key.0.into(), key.1.into());
    let scope = Scope {
        region: scope.0,
        service: scope.1,
        amz_date: scope.2,
    };
    authorization(&key, &scope, req)
}

fn suite(method: &str, query: &[(&str, &str)], extra: &[(&str, &str)]) -> String {
    let mut headers = vec![
        ("Host", "example.amazonaws.com"),
        ("X-Amz-Date", "20150830T123600Z"),
    ];
    headers.extend_from_slice(extra);
    let req = Request {
        method,
        path: "/",
        query,
        headers: &headers,
        payload: EMPTY_SHA256,
    };
    sign(SUITE, ("us-east-1", "service", "20150830T123600Z"), &req)
}

fn signature(auth: &str) -> &str {
    auth.rsplit("Signature=").next().unwrap()
}

#[test]
fn get_vanilla() {
    assert_eq!(
        suite("GET", &[], &[]),
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
    );
}

#[test]
fn get_vanilla_query_order_key_case() {
    let query = [("Param2", "value2"), ("Param1", "value1")];
    assert_eq!(
        signature(&suite("GET", &query, &[])),
        "b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500"
    );
}

#[test]
fn post_vanilla() {
    assert_eq!(
        signature(&suite("POST", &[], &[])),
        "5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b"
    );
}

fn s3(method: &str, path: &str, query: &[(&str, &str)], headers: &[(&str, &str)]) -> String {
    let payload = headers
        .iter()
        .find(|(k, _)| *k == "x-amz-content-sha256")
        .map(|(_, v)| *v)
        .unwrap();
    let req = Request {
        method,
        path,
        query,
        headers,
        payload,
    };
    sign(S3, ("us-east-1", "s3", "20130524T000000Z"), &req)
}

const HOST: (&str, &str) = ("host", "examplebucket.s3.amazonaws.com");
const DATE: (&str, &str) = ("x-amz-date", "20130524T000000Z");
const EMPTY: (&str, &str) = ("x-amz-content-sha256", EMPTY_SHA256);

#[test]
fn s3_get_object_with_a_range() {
    let headers = [HOST, ("range", "bytes=0-9"), EMPTY, DATE];
    assert_eq!(
        s3("GET", "/test.txt", &[], &headers),
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
    );
}

#[test]
fn s3_put_object() {
    let body = hex_sha256(b"Welcome to Amazon S3.");
    assert_eq!(
        body,
        "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
    );
    let headers = [
        ("date", "Fri, 24 May 2013 00:00:00 GMT"),
        HOST,
        ("x-amz-content-sha256", body.as_str()),
        DATE,
        ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
    ];
    let path = format!("/{}", encode("test$file.text", false));
    assert_eq!(path, "/test%24file.text");
    assert_eq!(
        signature(&s3("PUT", &path, &[], &headers)),
        "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
    );
}

#[test]
fn s3_get_bucket_lifecycle() {
    let headers = [HOST, EMPTY, DATE];
    assert_eq!(
        signature(&s3("GET", "/", &[("lifecycle", "")], &headers)),
        "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
    );
}

#[test]
fn s3_list_objects() {
    let headers = [HOST, EMPTY, DATE];
    let query = [("max-keys", "2"), ("prefix", "J")];
    assert_eq!(
        signature(&s3("GET", "/", &query, &headers)),
        "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
    );
}

#[test]
fn the_secret_is_never_printed() {
    let key = Key::new("AKID".into(), "very-secret".into());
    assert!(!format!("{key:?}").contains("very-secret"));
    assert!(!format!("{key:?}").contains("AKID"));
}

#[test]
fn encoding_keeps_only_the_unreserved_bytes() {
    assert_eq!(encode("a b/ü~", true), "a%20b%2F%C3%BC~");
    assert_eq!(encode("a b/ü~", false), "a%20b/%C3%BC~");
    assert_eq!(
        query(&[("prefix", "p/1"), ("list-type", "2")]),
        "list-type=2&prefix=p%2F1"
    );
}
