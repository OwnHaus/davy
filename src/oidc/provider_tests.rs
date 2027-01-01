//! The slots that check the signature of a logout token and their queue,
//! held from here as a flood of logouts signed with a cached key would.

use super::Provider;
use crate::oidc::{
    Config,
    fake::{CLIENT_ID, CLIENT_SECRET, Fake},
    logout::Refused,
};
use serde_json::json;

async fn provider() -> (Provider, Fake) {
    let fake = Fake::start().await;
    let config = Config {
        issuer: fake.issuer.clone(),
        client_id: CLIENT_ID.to_owned(),
        label: "Test".to_owned(),
        domains: Vec::new(),
        new_people: false,
        passwords: true,
        roles: Vec::new(),
        scopes: Vec::new(),
        require_claim: None,
    };
    let public_url = url::Url::parse("https://davy.example/").unwrap();
    let provider = Provider::new(config, CLIENT_SECRET.to_owned(), &public_url).unwrap();
    (provider, fake)
}

#[tokio::test]
async fn a_logout_answers_later_when_16_wait_for_a_slot_or_none_frees_in_3_seconds() {
    let (p, fake) = provider().await;
    let token = || fake.with(|f| f.logout_token(&json!({})));
    p.logout(&token()).await.unwrap();
    let held = p.logout_checks.acquire_many(4).await.unwrap();
    let tokens: Vec<String> = (0..17).map(|_| token()).collect();
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let answers = futures::future::join_all(tokens.iter().map(|t| p.logout(t))).await;
    let waited = started.elapsed();
    let three_seconds =
        std::time::Duration::from_millis(3000)..std::time::Duration::from_millis(3010);
    assert!(three_seconds.contains(&waited), "{waited:?}");
    let later = |why: &str| {
        Err(Refused::Later {
            why: why.to_owned(),
            retry_s: 1,
        })
    };
    for (i, answer) in answers[..16].iter().enumerate() {
        let slow = later("4 logout tokens were being checked for 3 seconds");
        assert_eq!(answer, &slow, "waiting {i}");
    }
    let full = later("16 logout tokens wait to be checked");
    assert_eq!(answers[16], full);
    drop(held);
    assert!(p.logout(&tokens[0]).await.is_ok(), "its jti was not taken");
}
