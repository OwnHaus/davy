//! The provider's key set: which keys Davy takes and which one checks a
//! token.

use base64::Engine as _;
use jsonwebtoken::{Algorithm, DecodingKey};
use serde_json::Value;

/// At most this many keys of a set are read.
const MAX_KEYS: usize = 100;
/// An RSA modulus has at least this many bytes, 2,048 bits.
const MIN_RSA_BYTES: usize = 256;
/// And at most this many, 8,192 bits, so a hostile key set cannot make
/// each signature check cost seconds.
const MAX_RSA_BYTES: usize = 1024;
/// A P-256 coordinate has this many bytes.
const P256_BYTES: usize = 32;

/// A key Davy can check a signature with, and the one algorithm it is for.
#[derive(Clone)]
pub struct Key {
    pub kid: Option<String>,
    pub alg: Algorithm,
    pub decoding: DecodingKey,
}

/// What [`pick`] found for a token.
#[derive(Clone, Copy)]
pub enum Pick<'a> {
    Found(&'a Key),
    /// No key has the token's `kid`: the provider may have rotated.
    Unknown,
    /// The token has no `kid` and more than one key would fit.
    Ambiguous,
}

/// The usable keys of a JWKS document. A key Davy cannot use is skipped.
pub fn parse(body: &[u8]) -> Result<Vec<Key>, String> {
    let doc: Value =
        serde_json::from_slice(body).map_err(|_not_json| "the key set is not JSON".to_owned())?;
    let keys = doc
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| "the key set has no keys list".to_owned())?;
    Ok(keys.iter().take(MAX_KEYS).filter_map(key).collect())
}

fn key(jwk: &Value) -> Option<Key> {
    let text = |name: &str| jwk.get(name).and_then(Value::as_str);
    if jwk.get("use").is_some() && text("use") != Some("sig") {
        return None;
    }
    let kid = text("kid").map(str::to_owned);
    let (alg, key) = match text("kty")? {
        "RSA" => {
            if !matches!(text("alg"), None | Some("RS256")) {
                return None;
            }
            let n = bytes(text("n")?)?;
            let e = bytes(text("e")?)?;
            let significant = n.iter().skip_while(|b| **b == 0).count();
            if !(MIN_RSA_BYTES..=MAX_RSA_BYTES).contains(&significant) {
                return None;
            }
            (
                Algorithm::RS256,
                DecodingKey::from_rsa_raw_components(&n, &e),
            )
        }
        "EC" => {
            if text("crv")? != "P-256" || !matches!(text("alg"), None | Some("ES256")) {
                return None;
            }
            let (x, y) = (text("x")?, text("y")?);
            if bytes(x)?.len() != P256_BYTES || bytes(y)?.len() != P256_BYTES {
                return None;
            }
            (
                Algorithm::ES256,
                DecodingKey::from_ec_components(x, y).ok()?,
            )
        }
        _ => return None,
    };
    Some(Key {
        kid,
        alg,
        decoding: key,
    })
}

fn bytes(s: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s.trim_end_matches('='))
        .ok()
}

/// The key that checks a token with header `kid` and `alg`.
pub fn pick<'a>(keys: &'a [Key], kid: Option<&str>, alg: Algorithm) -> Pick<'a> {
    if let Some(kid) = kid {
        return keys
            .iter()
            .find(|k| k.kid.as_deref() == Some(kid) && k.alg == alg)
            .map_or(Pick::Unknown, Pick::Found);
    }
    let mut fits = keys.iter().filter(|k| k.alg == alg);
    match (fits.next(), fits.next()) {
        (Some(k), None) => Pick::Found(k),
        (None, _) => Pick::Unknown,
        (Some(_), Some(_)) => Pick::Ambiguous,
    }
}
