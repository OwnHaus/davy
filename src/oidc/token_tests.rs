//! The signature and the claims of an ID token, refused at the right layer.
//! A test here fails when the signature is not checked.

use super::{T, config, t};
use crate::oidc::{Failure, fake::Sign, id_token, keys};
use serde_json::json;

#[track_caller]
fn refused_as(r: &Result<crate::oidc::Identity, Failure>, why: &str) {
    assert_eq!(r, &Err(Failure::Token(why.to_owned())));
}

const BAD_SIGNATURE: &str = "its signature does not hold";

/// Signs with `sign` under the `kid` of a listed key of the same kind.
async fn signed_by_another_key(sign: Sign, kid: &str) -> Result<crate::oidc::Identity, Failure> {
    let t = t().await;
    t.fake.with(|p| {
        p.sign = sign;
        p.kid = Some(kid.to_owned());
    });
    t.sign_in().await
}

#[tokio::test]
async fn a_token_signed_by_another_key_under_a_known_kid_is_refused() {
    refused_as(
        &signed_by_another_key(Sign::Rsa(1), "rsa-1").await,
        BAD_SIGNATURE,
    );
    refused_as(
        &signed_by_another_key(Sign::Ec(1), "ec-1").await,
        BAD_SIGNATURE,
    );
}

async fn changed_after_signing(t: &T, sign: Sign) -> Result<crate::oidc::Identity, Failure> {
    t.fake.with(|p| {
        p.sign = sign;
        p.after_signing = json!({"sub": "subject-2"}).as_object().unwrap().clone();
    });
    t.sign_in().await
}

#[tokio::test]
async fn a_token_changed_after_signing_is_refused() {
    let t = t().await;
    refused_as(
        &changed_after_signing(&t, Sign::Rsa(0)).await,
        BAD_SIGNATURE,
    );
    refused_as(&changed_after_signing(&t, Sign::Ec(0)).await, BAD_SIGNATURE);
}

#[tokio::test]
async fn an_hs256_token_keyed_with_the_public_key_is_refused_by_both_layers() {
    let t = t().await;
    t.fake.with(|p| p.sign = Sign::HmacWithRsa(0));
    refused_as(
        &t.sign_in().await,
        "it is signed with HS256, Davy takes RS256 and ES256",
    );
    // Past the header check, the key's own algorithm still refuses it.
    let (token, set) = t.fake.with(|p| (p.token("n"), p.key_set()));
    let keys = keys::parse(set.to_string().as_bytes()).unwrap();
    let rsa = keys
        .iter()
        .find(|k| k.kid.as_deref() == Some("rsa-1"))
        .unwrap();
    let expect = id_token::Expect {
        issuer: &t.fake.issuer,
        client_id: crate::oidc::fake::CLIENT_ID,
        nonce: "n",
        now: super::now(),
    };
    let r = id_token::verify(&token, rsa, &expect).map(|_| ());
    assert_eq!(
        r,
        Err(Failure::Token("its algorithm is not its key's".to_owned()))
    );
}

#[tokio::test]
async fn a_claim_of_another_type_is_refused() {
    let t = t().await;
    refused_as(
        &t.sign_in_claiming(json!({"azp": 5})).await,
        "azp is not a string",
    );
    let aud = json!({"aud": [crate::oidc::fake::CLIENT_ID, 5]});
    refused_as(
        &t.sign_in_claiming(aud).await,
        "aud holds a value that is not a string",
    );
}

#[tokio::test]
async fn the_largest_exp_does_not_overflow() {
    let t = t().await;
    t.sign_in_claiming(json!({ "exp": i64::MAX }))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_refused_token_names_no_text_of_the_provider() {
    let t = t().await;
    let iss = json!({"iss": "https://evil.example/\u{1b}[31m forged line"});
    refused_as(&t.sign_in_claiming(iss).await, "iss is not the issuer");
}

fn claims(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    let serde_json::Value::Object(map) = v else {
        panic!("{v} is not an object")
    };
    map
}

#[test]
fn xms_edov_stands_in_only_for_entra_id() {
    let edov = claims(json!({"email": "ana@example.com", "xms_edov": true}));
    let entra = config("https://login.microsoftonline.com/tenant-1/v2.0");
    assert_eq!(
        id_token::email(&edov, &entra).unwrap().as_str(),
        "ana@example.com"
    );
    for issuer in [
        "https://login.example.com/tenant-1",
        "https://login.microsoftonline.com.example.com/t",
        "http://login.microsoftonline.com/tenant-1/v2.0",
    ] {
        let other = config(issuer);
        assert_eq!(
            id_token::email(&edov, &other),
            Err(Failure::Unverified),
            "{issuer}"
        );
    }
}

#[test]
fn an_email_beyond_ascii_is_refused() {
    let any = config("https://login.example.com");
    // U+212A, the Kelvin sign, lowercases to the letter k.
    let kelvin = claims(json!({"email": "\u{212A}im@example.com", "email_verified": true}));
    assert_eq!(id_token::email(&kelvin, &any), Err(Failure::Unverified));
    let mut domain = config("https://login.example.com");
    domain.domains = vec!["kompany.example".to_owned()];
    let inside = claims(json!({"email": "ana@\u{212A}ompany.example", "email_verified": true}));
    assert_eq!(id_token::email(&inside, &domain), Err(Failure::Unverified));
    let ascii = claims(json!({"email": "Kim@Kompany.example", "email_verified": true}));
    assert_eq!(
        id_token::email(&ascii, &domain).unwrap().as_str(),
        "kim@kompany.example"
    );
}
