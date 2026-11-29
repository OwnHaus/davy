//! Which keys of a key set Davy takes, and which one checks a token.

use super::keys::{Pick, parse, pick};
use base64::Engine as _;
use jsonwebtoken::Algorithm;
use serde_json::json;

fn b64(len: usize) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(vec![7_u8; len])
}

fn rsa(kid: &str, bytes: usize) -> serde_json::Value {
    json!({"kty": "RSA", "kid": kid, "n": b64(bytes), "e": "AQAB"})
}

fn ec(kid: &str, crv: &str) -> serde_json::Value {
    json!({"kty": "EC", "kid": kid, "crv": crv, "x": b64(32), "y": b64(32)})
}

fn kids(set: &serde_json::Value) -> Vec<String> {
    parse(set.to_string().as_bytes())
        .unwrap()
        .into_iter()
        .map(|k| k.kid.unwrap_or_default())
        .collect()
}

#[test]
fn keys_davy_cannot_use_are_skipped() {
    let mut encryption = rsa("enc", 256);
    encryption["use"] = json!("enc");
    let mut other_alg = rsa("ps", 256);
    other_alg["alg"] = json!("PS256");
    let set = json!({"keys": [
        rsa("small", 128), rsa("ok", 256), rsa("8192", 1024), rsa("huge", 1025),
        encryption, other_alg,
        ec("p384", "P-384"), ec("p256", "P-256"),
        {"kty": "oct", "kid": "hmac", "k": b64(32)},
        {"kty": "RSA", "kid": "no-n", "e": "AQAB"},
    ]});
    assert_eq!(kids(&set), ["ok", "8192", "p256"]);
}

#[test]
fn at_most_100_keys_are_read() {
    let keys: Vec<_> = (0..150).map(|i| rsa(&i.to_string(), 256)).collect();
    assert_eq!(kids(&json!({ "keys": keys })).len(), 100);
}

#[test]
fn a_key_set_without_keys_is_an_error() {
    assert!(parse(b"{}").is_err());
    assert!(parse(b"not json").is_err());
}

#[test]
fn the_kid_and_the_algorithm_pick_the_key() {
    let set = json!({"keys": [rsa("a", 256), rsa("b", 256), ec("c", "P-256")]});
    let keys = parse(set.to_string().as_bytes()).unwrap();
    let found = |kid, alg| match pick(&keys, kid, alg) {
        Pick::Found(k) => k.kid.clone(),
        Pick::Unknown => Some("unknown".to_owned()),
        Pick::Ambiguous => Some("ambiguous".to_owned()),
    };
    assert_eq!(found(Some("b"), Algorithm::RS256).as_deref(), Some("b"));
    // An RSA key never checks an ES256 token, whatever its kid says.
    assert_eq!(
        found(Some("b"), Algorithm::ES256).as_deref(),
        Some("unknown")
    );
    assert_eq!(
        found(Some("x"), Algorithm::RS256).as_deref(),
        Some("unknown")
    );
    assert_eq!(found(None, Algorithm::ES256).as_deref(), Some("c"));
    assert_eq!(found(None, Algorithm::RS256).as_deref(), Some("ambiguous"));
}
