//! The checks of an ID token, after its signature, and of the e-mail in it.

use super::{Failure, config::Config, keys::Key};
use crate::accounts::Email;
use jsonwebtoken::{Algorithm, Validation, errors::ErrorKind};
use serde_json::{Map, Value};

/// Clock drift a token's times may have, in seconds.
pub const LEEWAY_S: i64 = 60;
/// How old a token's `iat` may be, in seconds.
pub const MAX_AGE_S: i64 = 10 * 60;
/// The most characters of `sub`, and of a logout token's `sid` and `jti`.
const MAX_SUBJECT_CHARS: usize = 255;
/// The most entries of the `roles` claim.
const MAX_ROLES: usize = 100;
/// The host of Entra ID's issuers, the one provider whose `xms_edov` Davy
/// takes for `email_verified`.
const ENTRA_HOST: &str = "login.microsoftonline.com";

/// What a token must match.
pub struct Expect<'a> {
    pub issuer: &'a str,
    pub client_id: &'a str,
    pub nonce: &'a str,
    /// Unix seconds.
    pub now: i64,
}

/// The header fields that pick a key: the algorithm, RS256 or ES256 only.
/// Every reason is fixed text, as the token is the provider's.
pub fn header(token: &str) -> Result<(Algorithm, Option<String>), Failure> {
    let header = jsonwebtoken::decode_header(token)
        .map_err(|_unreadable| Failure::Token("its header cannot be read".to_owned()))?;
    if !matches!(header.alg, Algorithm::RS256 | Algorithm::ES256) {
        return Err(Failure::Token(format!(
            "it is signed with {:?}, Davy takes RS256 and ES256",
            header.alg
        )));
    }
    Ok((header.alg, header.kid))
}

/// The claims of `token` once its signature holds for `key`. No claim is
/// checked yet.
pub fn decode(token: &str, key: &Key) -> Result<Map<String, Value>, Failure> {
    // One algorithm per key: a token cannot pick HMAC for an RSA key.
    let mut validation = Validation::new(key.alg);
    validation.validate_exp = false;
    validation.validate_aud = false;
    validation.required_spec_claims.clear();
    Ok(
        jsonwebtoken::decode::<Map<String, Value>>(token, &key.decoding, &validation)
            .map_err(|e| Failure::Token(refused(e.kind()).to_owned()))?
            .claims,
    )
}

/// Why the library refused a token, in words that hold nothing of it.
fn refused(kind: &ErrorKind) -> &'static str {
    match kind {
        ErrorKind::InvalidSignature => "its signature does not hold",
        ErrorKind::InvalidAlgorithm => "its algorithm is not its key's",
        _ => "it is not a well-formed JWT",
    }
}

/// Whether the claims of an ID token hold what `expect` says.
pub fn check(claims: &Map<String, Value>, expect: &Expect) -> Result<(), String> {
    shared(claims, expect)?;
    let text = |name: &str| claims.get(name).and_then(Value::as_str);
    let nonce = text("nonce").unwrap_or_default();
    // blake3's hashes compare in constant time.
    if blake3::hash(nonce.as_bytes()) != blake3::hash(expect.nonce.as_bytes()) {
        return Err("the nonce is not this sign-in's".to_owned());
    }
    let subject = text("sub").unwrap_or_default();
    if !fits(subject) {
        return Err("sub is empty or longer than 255 characters".to_owned());
    }
    Ok(())
}

/// Whether `s` holds 1 to 255 characters, the size Davy takes for `sub`,
/// `sid` and `jti`.
pub fn fits(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= MAX_SUBJECT_CHARS
}

/// The checks an ID token and a logout token share: `iss`, `aud`, `azp`,
/// `exp`, `nbf` and `iat`. `expect.nonce` is not looked at.
pub fn shared(claims: &Map<String, Value>, expect: &Expect) -> Result<(), String> {
    let text = |name: &str| claims.get(name).and_then(Value::as_str);
    if text("iss") != Some(expect.issuer) {
        return Err("iss is not the issuer".to_owned());
    }
    let audience: Vec<&str> = match claims.get("aud") {
        Some(Value::String(a)) => vec![a.as_str()],
        Some(Value::Array(list)) => list
            .iter()
            .map(Value::as_str)
            .collect::<Option<_>>()
            .ok_or("aud holds a value that is not a string")?,
        _ => Vec::new(),
    };
    if !audience.contains(&expect.client_id) {
        return Err("aud does not hold the client id".to_owned());
    }
    // Some JOSE libraries write every claim of a token type, `null` when
    // it has no value.
    let present = |name: &str| claims.get(name).filter(|v| !v.is_null());
    match (present("azp"), text("azp")) {
        (Some(_), None) => return Err("azp is not a string".to_owned()),
        (_, Some(azp)) if azp != expect.client_id => return Err("azp is another client".to_owned()),
        (None, _) if audience.len() > 1 => {
            return Err("aud has several clients and no azp".to_owned());
        }
        _ => {}
    }
    let time = |name: &str| claims.get(name).and_then(seconds);
    let now = expect.now;
    match time("exp") {
        Some(exp) if exp.saturating_add(LEEWAY_S) >= now => {}
        Some(_) => return Err("it expired".to_owned()),
        None => return Err("it has no exp".to_owned()),
    }
    match present("nbf").map(seconds) {
        Some(Some(nbf)) if nbf > now + LEEWAY_S => return Err("nbf is in the future".to_owned()),
        Some(None) => return Err("nbf is not a number".to_owned()),
        _ => {}
    }
    match time("iat") {
        Some(iat) if iat > now + LEEWAY_S => return Err("iat is in the future".to_owned()),
        Some(iat) if iat < now - MAX_AGE_S - LEEWAY_S => return Err("iat is too old".to_owned()),
        Some(_) => {}
        None => return Err("it has no iat".to_owned()),
    }
    Ok(())
}

/// The e-mail of `claims` when the provider verified it and `config` lets
/// it in.
pub fn email(claims: &Map<String, Value>, config: &Config) -> Result<Email, Failure> {
    let yes = |name: &str| match claims.get(name) {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => Some(s == "true"),
        _ => None,
    };
    // Entra ID sends no email_verified; its optional claim xms_edov stands
    // in. Another provider may let a person set a claim of that name.
    let entra = url::Url::parse(&config.issuer)
        .is_ok_and(|u| u.scheme() == "https" && u.host_str() == Some(ENTRA_HOST));
    let verified =
        yes("email_verified").or_else(|| yes("xms_edov").filter(|_| entra)) == Some(true);
    // Lowercasing beyond ASCII folds look-alikes such as the Kelvin sign
    // into another person's address, past the link and `--domain`.
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .filter(|e| e.is_ascii())
        .and_then(|e| Email::parse(e).ok());
    let (Some(email), true) = (email, verified) else {
        return Err(Failure::Unverified);
    };
    if !config.domain_allowed(&email) {
        return Err(Failure::Domain);
    }
    if let Some(required) = &config.require_claim {
        let holds = match claims.get(&required.name) {
            Some(Value::String(s)) => *s == required.value,
            Some(Value::Array(list)) => list.iter().any(|v| v.as_str() == Some(&required.value)),
            _ => false,
        };
        if !holds {
            return Err(Failure::Domain);
        }
    }
    Ok(email)
}

/// The names of the setting's roles that the token's `roles` holds,
/// sorted and without repeats. Absent or `null` holds none. Anything but
/// an array of at most 100 strings of 1 to 255 characters is refused.
pub fn roles(claims: &Map<String, Value>, config: &Config) -> Result<Vec<String>, Failure> {
    let list = match claims.get("roles") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) if list.len() <= MAX_ROLES => list,
        Some(_) => {
            return Err(Failure::Token(
                "roles is not an array of at most 100 entries".to_owned(),
            ));
        }
    };
    let mut held = Vec::new();
    for role in list {
        let Some(name) = role.as_str().filter(|n| fits(n)) else {
            return Err(Failure::Token(
                "a role is not a string of 1 to 255 characters".to_owned(),
            ));
        };
        if config.roles.iter().any(|r| r.name == name) {
            held.push(name.to_owned());
        }
    }
    held.sort_unstable();
    held.dedup();
    Ok(held)
}

/// A NumericDate in whole seconds. It may carry a fraction (RFC 7519 2),
/// which is dropped.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the fraction is dropped on purpose, and a float out of range saturates"
)]
pub fn seconds(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().filter(|t| t.is_finite()).map(|t| t as i64))
}
