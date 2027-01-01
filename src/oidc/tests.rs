//! Each rule of a sign-in through the provider, against the fake provider.
//! Every test fails when its rule is taken out.

use super::{
    Config, Failure, Identity, Provider, challenge,
    config::Claim,
    fake::{CLIENT_ID, CLIENT_SECRET, EMAIL, Fake, Sign},
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

struct T {
    fake: Fake,
    provider: Provider,
    /// Added to Davy's clock, in milliseconds.
    skew: Arc<AtomicI64>,
}

fn config(issuer: &str) -> Config {
    Config {
        issuer: issuer.to_owned(),
        client_id: CLIENT_ID.to_owned(),
        label: "Test".to_owned(),
        domains: Vec::new(),
        new_people: false,
        passwords: true,
        roles: Vec::new(),
        scopes: Vec::new(),
        require_claim: None,
    }
}

async fn t() -> T {
    t_with(|_| {}).await
}

async fn t_with(f: impl FnOnce(&mut Config)) -> T {
    let fake = Fake::start().await;
    let mut c = config(&fake.issuer);
    f(&mut c);
    let skew = Arc::new(AtomicI64::new(0));
    let clock = skew.clone();
    let public_url = url::Url::parse("https://davy.example/").unwrap();
    let wall = Box::new(move || crate::time::now_ms() + clock.load(Ordering::Relaxed));
    let provider = Provider::with_wall(c, CLIENT_SECRET.to_owned(), &public_url, wall).unwrap();
    T {
        fake,
        provider,
        skew,
    }
}

impl T {
    async fn sign_in(&self) -> Result<Identity, Failure> {
        let verifier = crate::accounts::Secret::random().unwrap().encode();
        let url = self
            .provider
            .authorize_url("state-1", "nonce-1", &challenge(&verifier))
            .await?;
        let (code, state) = self.fake.grant(&url);
        assert_eq!(state, "state-1");
        self.provider.sign_in(&code, &verifier, "nonce-1").await
    }

    /// Signs in with `claims` merged into the token.
    async fn sign_in_claiming(&self, claims: serde_json::Value) -> Result<Identity, Failure> {
        self.fake
            .with(|p| p.claims = claims.as_object().unwrap().clone());
        self.sign_in().await
    }

    /// Moves both clocks, Davy's and the provider's.
    fn later(&self, ms: i64) {
        self.skew.fetch_add(ms, Ordering::Relaxed);
        self.fake.with(|p| p.skew_s += ms / 1000);
    }

    /// Moves Davy's clock only.
    fn davy_off_by(&self, ms: i64) {
        self.skew.fetch_add(ms, Ordering::Relaxed);
    }
}

fn now() -> i64 {
    crate::time::now_ms() / 1000
}

#[track_caller]
fn refused_token(r: &Result<Identity, Failure>) {
    assert!(matches!(r, Err(Failure::Token(_))), "{r:?}");
}

#[tokio::test]
async fn a_good_token_signs_in() {
    let t = t().await;
    let who = t.sign_in().await.unwrap();
    assert_eq!(who.email.as_str(), EMAIL);
    assert_eq!(who.subject, "subject-1");
    assert_eq!(who.issuer, t.fake.issuer);
    assert_eq!(t.fake.with(|p| p.last_auth), "basic");
}

#[tokio::test]
async fn an_es256_token_signs_in() {
    let t = t().await;
    t.fake.with(|p| p.sign = Sign::Ec(0));
    t.sign_in().await.unwrap();
}

#[tokio::test]
async fn the_authorize_url_asks_for_a_code_with_pkce_s256() {
    let t = t().await;
    let url = t.provider.authorize_url("s", "n", "c").await.unwrap();
    let url = url::Url::parse(&url).unwrap();
    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(
        q["redirect_uri"],
        "https://davy.example/ui/api/oidc/callback"
    );
    assert_eq!(q["scope"], "openid email");
}

#[tokio::test]
async fn a_token_of_another_issuer_is_refused() {
    let t = t().await;
    refused_token(
        &t.sign_in_claiming(json!({"iss": "https://evil.example"}))
            .await,
    );
    let slash = format!("{}/", t.fake.issuer);
    refused_token(&t.sign_in_claiming(json!({ "iss": slash })).await);
}

#[tokio::test]
async fn a_token_for_another_client_is_refused() {
    let t = t().await;
    refused_token(&t.sign_in_claiming(json!({"aud": "another-client"})).await);
    refused_token(&t.sign_in_claiming(json!({"aud": null})).await);
}

#[tokio::test]
async fn azp_must_be_davy_and_is_needed_with_several_audiences() {
    let t = t().await;
    refused_token(&t.sign_in_claiming(json!({"azp": "another-client"})).await);
    let several = json!({"aud": [CLIENT_ID, "another-client"]});
    refused_token(&t.sign_in_claiming(several).await);
    let named = json!({"aud": [CLIENT_ID, "another-client"], "azp": CLIENT_ID});
    t.sign_in_claiming(named).await.unwrap();
}

#[tokio::test]
async fn a_token_of_another_sign_in_is_refused() {
    let t = t().await;
    refused_token(&t.sign_in_claiming(json!({"nonce": "nonce-2"})).await);
    refused_token(&t.sign_in_claiming(json!({"nonce": null})).await);
}

#[tokio::test]
async fn an_unsigned_token_is_refused() {
    let t = t().await;
    t.fake.with(|p| p.sign = Sign::Unsigned);
    refused_token(&t.sign_in().await);
}

#[tokio::test]
async fn an_hs256_token_keyed_with_the_public_key_is_refused() {
    let t = t().await;
    t.fake.with(|p| p.sign = Sign::HmacWithRsa(0));
    refused_token(&t.sign_in().await);
}

#[tokio::test]
async fn an_expired_token_is_refused_past_the_leeway() {
    let t = t().await;
    refused_token(&t.sign_in_claiming(json!({"exp": now() - 61})).await);
    refused_token(&t.sign_in_claiming(json!({"exp": null})).await);
    t.sign_in_claiming(json!({"exp": now() - 30}))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_token_issued_in_the_future_or_long_ago_is_refused() {
    let t = t().await;
    refused_token(&t.sign_in_claiming(json!({"iat": now() + 120})).await);
    refused_token(&t.sign_in_claiming(json!({"nbf": now() + 120})).await);
    refused_token(
        &t.sign_in_claiming(json!({"iat": now() - 11 * 60 - 61}))
            .await,
    );
    refused_token(&t.sign_in_claiming(json!({"iat": null})).await);
}

#[tokio::test]
async fn an_nbf_that_is_not_a_number_is_refused() {
    let t = t().await;
    for nbf in [json!("0"), json!(true), json!({})] {
        let r = t.sign_in_claiming(json!({"nbf": nbf})).await;
        assert!(
            matches!(&r, Err(Failure::Token(why)) if why == "nbf is not a number"),
            "{nbf}: {r:?}"
        );
    }
}

#[tokio::test]
async fn an_optional_claim_that_is_null_counts_as_absent() {
    let t = t().await;
    for name in ["sid", "azp", "nbf"] {
        t.fake.with(|p| p.nulls = vec![name]);
        let who = t.sign_in().await;
        assert!(
            matches!(&who, Ok(who) if who.sid.is_none()),
            "{name}: {who:?}"
        );
    }
    t.fake.with(|p| p.nulls = vec!["azp"]);
    let several = json!({"aud": [CLIENT_ID, "another-client"]});
    refused_token(&t.sign_in_claiming(several).await);
}

#[tokio::test]
async fn a_nonce_that_is_null_is_refused() {
    let t = t().await;
    t.fake.with(|p| p.nulls = vec!["nonce"]);
    refused_token(&t.sign_in().await);
}

#[tokio::test]
async fn a_clock_off_by_less_than_a_minute_still_signs_in() {
    let t = t().await;
    t.davy_off_by(-45_000);
    t.sign_in().await.unwrap();
    t.davy_off_by(90_000);
    t.sign_in().await.unwrap();
}

#[tokio::test]
async fn a_subject_must_be_there_and_short() {
    let t = t().await;
    refused_token(&t.sign_in_claiming(json!({"sub": ""})).await);
    refused_token(&t.sign_in_claiming(json!({"sub": "x".repeat(256)})).await);
}

#[tokio::test]
async fn an_unknown_kid_fetches_the_keys_again_once() {
    let t = t().await;
    t.sign_in().await.unwrap();
    assert_eq!(t.fake.with(|p| p.key_fetches), 1);
    // The provider rotates: a new key, listed, signs.
    t.later(31_000);
    t.fake.with(|p| {
        p.published.push("rsa-2".to_owned());
        p.sign = Sign::Rsa(1);
    });
    t.sign_in().await.unwrap();
    assert_eq!(t.fake.with(|p| p.key_fetches), 2);
    // A made-up kid right after costs no fetch.
    t.fake.with(|p| p.kid = Some("made-up".to_owned()));
    refused_token(&t.sign_in().await);
    assert_eq!(t.fake.with(|p| p.key_fetches), 2);
    t.later(31_000);
    refused_token(&t.sign_in().await);
    assert_eq!(t.fake.with(|p| p.key_fetches), 3);
}

#[tokio::test]
async fn a_key_the_provider_dropped_stops_working_within_the_hour() {
    let t = t().await;
    t.sign_in().await.unwrap();
    t.fake.with(|p| p.published = vec!["rsa-2".to_owned()]);
    t.later(61 * 60 * 1000);
    refused_token(&t.sign_in().await);
}

#[tokio::test]
async fn a_token_without_kid_needs_exactly_one_fitting_key() {
    let t = t().await;
    t.fake.with(|p| p.no_kid = true);
    t.sign_in().await.unwrap();
    t.fake.with(|p| p.published.push("rsa-2".to_owned()));
    t.later(61 * 60 * 1000);
    refused_token(&t.sign_in().await);
}

#[tokio::test]
async fn an_unverified_email_is_refused() {
    let t = t().await;
    let r = t.sign_in_claiming(json!({"email_verified": false})).await;
    assert_eq!(r, Err(Failure::Unverified));
    let r = t.sign_in_claiming(json!({"email_verified": null})).await;
    assert_eq!(r, Err(Failure::Unverified));
    let r = t.sign_in_claiming(json!({"email": null})).await;
    assert_eq!(r, Err(Failure::Unverified));
    let r = t
        .sign_in_claiming(json!({"email_verified": false, "xms_edov": true}))
        .await;
    assert_eq!(r, Err(Failure::Unverified));
    t.sign_in_claiming(json!({"email_verified": "true"}))
        .await
        .unwrap();
    // xms_edov counts only from Entra ID, see token_tests.
    let r = t
        .sign_in_claiming(json!({"email_verified": null, "xms_edov": true}))
        .await;
    assert_eq!(r, Err(Failure::Unverified));
}

#[tokio::test]
async fn an_email_outside_the_domains_is_refused() {
    let t = t_with(|c| c.domains = vec!["company.example".to_owned()]).await;
    assert_eq!(t.sign_in().await, Err(Failure::Domain));
    let inside = t
        .sign_in_claiming(json!({"email": "ana@company.example"}))
        .await;
    assert_eq!(inside.unwrap().email.as_str(), "ana@company.example");
    let sub = t
        .sign_in_claiming(json!({"email": "ana@x.company.example"}))
        .await;
    assert_eq!(sub, Err(Failure::Domain));
}

#[tokio::test]
async fn a_required_claim_must_match() {
    let claim = Claim {
        name: "hd".to_owned(),
        value: "example.com".to_owned(),
    };
    let t = t_with(|c| c.require_claim = Some(claim)).await;
    assert_eq!(t.sign_in().await, Err(Failure::Domain));
    let r = t.sign_in_claiming(json!({"hd": "other.example"})).await;
    assert_eq!(r, Err(Failure::Domain));
    t.sign_in_claiming(json!({"hd": "example.com"}))
        .await
        .unwrap();
    t.sign_in_claiming(json!({"hd": ["x", "example.com"]}))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_code_works_once() {
    let t = t().await;
    let verifier = crate::accounts::Secret::random().unwrap().encode();
    let url = t
        .provider
        .authorize_url("s", "n", &challenge(&verifier))
        .await
        .unwrap();
    let (code, _) = t.fake.grant(&url);
    t.provider.sign_in(&code, &verifier, "n").await.unwrap();
    let again = t.provider.sign_in(&code, &verifier, "n").await;
    assert_eq!(
        again,
        Err(Failure::Provider(
            "the token endpoint answered 400 with invalid_grant".to_owned()
        ))
    );
}

#[tokio::test]
async fn the_secret_goes_in_the_form_when_only_that_is_offered() {
    let t = t().await;
    let mut doc = t.fake.with(|p| p.document());
    doc["token_endpoint_auth_methods_supported"] = json!(["client_secret_post"]);
    t.fake.with(|p| p.document = Some(doc));
    t.sign_in().await.unwrap();
    assert_eq!(t.fake.with(|p| p.last_auth), "post");
}

#[path = "discovery_tests.rs"]
mod discovery_tests;
#[path = "token_tests.rs"]
mod token_tests;
