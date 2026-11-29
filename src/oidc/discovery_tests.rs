//! What Davy takes from the provider's discovery document and key set.

use super::{T, t};
use crate::oidc::{Failure, config};
use serde_json::json;

fn provider_failure(r: &Result<impl std::fmt::Debug, Failure>) -> String {
    match r {
        Err(Failure::Provider(why)) => why.clone(),
        other => panic!("not a provider failure: {other:?}"),
    }
}

fn with_document(t: &T, change: impl FnOnce(&mut serde_json::Value)) {
    let mut doc = t.fake.with(|p| p.document());
    change(&mut doc);
    t.fake.with(|p| p.document = Some(doc));
}

#[tokio::test]
async fn a_document_that_names_another_issuer_is_refused() {
    let t = t().await;
    with_document(&t, |d| d["issuer"] = json!("https://evil.example"));
    let why = provider_failure(&t.sign_in().await);
    assert!(why.contains("names the issuer"), "{why}");
}

#[test]
fn the_document_of_an_issuer_with_a_slash_has_one_slash() {
    let url = crate::oidc::discovery::url;
    let want = "https://login.example.com/t/.well-known/openid-configuration";
    assert_eq!(url("https://login.example.com/t/"), want);
    assert_eq!(url("https://login.example.com/t"), want);
}

#[tokio::test]
async fn an_endpoint_in_plain_http_elsewhere_is_refused() {
    for field in ["authorization_endpoint", "token_endpoint", "jwks_uri"] {
        let each = t().await;
        with_document(&each, |d| d[field] = json!("http://example.com/x"));
        let why = provider_failure(&each.sign_in().await);
        assert!(why.contains(field), "{why}");
    }
    let user = t().await;
    with_document(&user, |d| {
        d["jwks_uri"] = json!("https://user:pw@example.com/keys");
    });
    provider_failure(&user.sign_in().await);
}

#[tokio::test]
async fn a_provider_without_s256_or_a_known_algorithm_is_refused() {
    let plain = t().await;
    with_document(&plain, |d| {
        d["code_challenge_methods_supported"] = json!(["plain"]);
    });
    let why = provider_failure(&plain.sign_in().await);
    assert!(why.contains("S256"), "{why}");
    let hs = t().await;
    with_document(&hs, |d| {
        d["id_token_signing_alg_values_supported"] = json!(["HS256"]);
    });
    let why = provider_failure(&hs.sign_in().await);
    assert!(why.contains("RS256"), "{why}");
}

#[tokio::test]
async fn a_key_set_over_its_cap_is_refused() {
    let t = t().await;
    t.fake.with(|p| p.keys_padding = 256 * 1024);
    let why = provider_failure(&t.sign_in().await);
    assert!(why.contains("longer than 256 KiB"), "{why}");
}

#[tokio::test]
async fn a_document_that_breaks_later_keeps_the_last_good_one() {
    let t = t().await;
    t.sign_in().await.unwrap();
    with_document(&t, |d| d["issuer"] = json!("https://evil.example"));
    t.later(61 * 60 * 1000);
    t.sign_in().await.unwrap();
}

#[tokio::test]
async fn the_doctor_check_counts_the_usable_keys() {
    let t = t().await;
    assert_eq!(t.provider.check().await, Ok(2));
    t.fake.with(|p| p.published.clear());
    t.later(61 * 60 * 1000);
    provider_failure(&t.provider.check().await);
}

#[test]
fn a_setting_is_checked_before_it_is_written() {
    let fine = super::config("https://login.example.com/tenant/v2.0");
    assert_eq!(fine.check(), Ok(()));
    let refused = |f: fn(&mut crate::oidc::Config)| {
        let mut c = fine.clone();
        f(&mut c);
        assert!(c.check().is_err(), "{c:?}");
    };
    refused(|c| c.issuer = "http://login.example.com".to_owned());
    refused(|c| c.issuer = "https://user:pw@login.example.com".to_owned());
    refused(|c| c.issuer = "https://login.example.com/?x=1".to_owned());
    refused(|c| c.label = String::new());
    refused(|c| c.label = "x".repeat(41));
    refused(|c| c.client_id = String::new());
    refused(|c| c.domains = vec!["Example.com".to_owned()]);
    refused(|c| c.domains = vec!["a@example.com".to_owned()]);
    refused(|c| c.new_people = true);
    let mut loopback = fine.clone();
    loopback.issuer = "http://127.0.0.1:9000".to_owned();
    assert_eq!(loopback.check(), Ok(()));
    let url = url::Url::parse("https://davy.example/").unwrap();
    assert_eq!(
        config::redirect_uri(&url),
        "https://davy.example/ui/api/oidc/callback"
    );
}

#[tokio::test]
async fn a_document_names_its_issuer_quoted_and_cut() {
    let t = t().await;
    let issuer = format!("https://evil.example/\n{}", "x".repeat(500));
    with_document(&t, |d| d["issuer"] = json!(issuer));
    let why = provider_failure(&t.sign_in().await);
    assert!(!why.contains('\n') && why.contains("\\n"), "{why}");
    assert!(why.len() < 250 && why.contains("..."), "{why}");
}

#[tokio::test]
async fn a_provider_down_from_the_start_is_asked_again_after_30_s() {
    let t = t().await;
    with_document(&t, |d| d["issuer"] = json!("https://evil.example"));
    let first = provider_failure(&t.sign_in().await);
    assert_eq!(provider_failure(&t.sign_in().await), first);
    assert_eq!(t.fake.with(|p| p.discovery_fetches), 1);
    t.fake.with(|p| p.document = None);
    t.later(31_000);
    t.sign_in().await.unwrap();
    assert_eq!(t.fake.with(|p| p.discovery_fetches), 2);
}

#[tokio::test]
async fn a_slow_key_set_holds_up_no_other_sign_in() {
    let t = t().await;
    t.provider.authorize_url("s", "n", "c").await.unwrap();
    let asked = slow_keys(&t, std::time::Duration::from_secs(3));
    let other = async {
        asked.notified().await;
        let started = std::time::Instant::now();
        t.provider.authorize_url("s", "n", "c").await.unwrap();
        started.elapsed()
    };
    let (slow, took) = tokio::join!(t.sign_in(), other);
    slow.unwrap();
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    assert_eq!(t.fake.with(|p| p.key_fetches), 1);
}

/// Makes the key set answer after `delay`, and says when it is asked.
fn slow_keys(t: &T, delay: std::time::Duration) -> std::sync::Arc<tokio::sync::Notify> {
    t.fake.with(|p| {
        p.keys_delay = delay;
        p.keys_asked.clone()
    })
}

#[tokio::test]
async fn a_sign_in_during_a_key_fetch_waits_for_it() {
    let t = t().await;
    t.provider.authorize_url("s", "n", "c").await.unwrap();
    let asked = slow_keys(&t, std::time::Duration::from_millis(1500));
    let second = async {
        asked.notified().await;
        t.sign_in().await
    };
    let (first, second) = tokio::join!(t.sign_in(), second);
    first.unwrap();
    second.unwrap();
    assert_eq!(t.fake.with(|p| p.key_fetches), 1);
}

#[tokio::test]
async fn a_sign_in_dropped_during_a_key_fetch_fails_no_other() {
    let t = t().await;
    t.provider.authorize_url("s", "n", "c").await.unwrap();
    let asked = slow_keys(&t, std::time::Duration::from_millis(500));
    tokio::select! {
        r = t.sign_in() => panic!("the sign-in ended before the key set answered: {r:?}"),
        () = asked.notified() => {}
    }
    t.sign_in().await.unwrap();
    assert_eq!(t.fake.with(|p| p.key_fetches), 1);
}
