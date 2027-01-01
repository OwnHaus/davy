//! The doctor check of the provider, against the in-process fake one.

use super::super::{Status, ok};
use super::{any_google_account, oidc};
use crate::{
    oidc::{
        Config, config,
        fake::{CLIENT_ID, CLIENT_SECRET, Fake},
    },
    test_support::scratch,
};
use std::path::{Path, PathBuf};
use url::Url;

fn public_url() -> Url {
    Url::parse("https://davy.example/").unwrap()
}

/// A data directory that sets the fake provider, with the client secret
/// in its file when `secret` is set.
fn data(fake: &Fake, secret: bool) -> PathBuf {
    let data = scratch("doctor-oidc");
    std::fs::create_dir_all(&data).unwrap();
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
    let text = serde_json::to_string(&config).unwrap();
    std::fs::write(data.join(config::FILE), text).unwrap();
    if secret {
        crate::install::setup::write(&data.join(config::SECRET_FILE), CLIENT_SECRET).unwrap();
    }
    data
}

/// The environment `davy serve` reads the secret from, as `serve::env`
/// builds it.
fn env(data: &Path) -> impl Fn(&str) -> Option<String> {
    crate::serve::env(data, |_unset| None)
}

#[tokio::test]
async fn without_a_setting_there_is_no_check() {
    let data = scratch("doctor-oidc-none");
    std::fs::create_dir_all(&data).unwrap();
    assert_eq!(oidc(&data, &public_url(), env(&data), "D").await, None);
}

#[tokio::test]
async fn a_provider_that_answers_with_keys_passes() {
    let fake = Fake::start().await;
    let data = data(&fake, true);
    let check = oidc(&data, &public_url(), env(&data), "D").await;
    let detail = format!("Test at {} answers with 2 keys Davy can use", fake.issuer);
    assert_eq!(check, Some(ok("oidc", detail)));
}

#[tokio::test]
async fn a_setting_without_its_secret_fails() {
    let fake = Fake::start().await;
    let data = data(&fake, false);
    let check = oidc(&data, &public_url(), env(&data), "D").await.unwrap();
    assert_eq!(check.status, Status::Fail);
    assert!(check.detail.contains("no client secret"), "{check:?}");
    let fix = check.fix.unwrap();
    assert!(
        fix.starts_with("write the client secret to D/oidc-client-secret"),
        "{fix}"
    );
}

#[tokio::test]
async fn a_provider_without_usable_keys_fails() {
    let fake = Fake::start().await;
    fake.with(|p| p.published.clear());
    let data = data(&fake, true);
    let check = oidc(&data, &public_url(), env(&data), "D").await.unwrap();
    assert_eq!(check.status, Status::Fail);
    assert!(check.detail.contains("no RS256 or ES256 key"), "{check:?}");
}

#[tokio::test]
async fn a_broken_setting_fails() {
    let fake = Fake::start().await;
    let data = data(&fake, true);
    std::fs::write(data.join(config::FILE), "{").unwrap();
    let check = oidc(&data, &public_url(), env(&data), "D").await.unwrap();
    assert_eq!(check.status, Status::Fail);
    assert!(check.fix.unwrap().starts_with("davy oidc set --data D"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_secret_others_can_read_warns() {
    use std::os::unix::fs::PermissionsExt;
    let fake = Fake::start().await;
    let data = data(&fake, true);
    let file = data.join(config::SECRET_FILE);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let check = oidc(&data, &public_url(), env(&data), "D").await.unwrap();
    assert_eq!(check.status, Status::Warn);
    assert_eq!(check.fix.unwrap(), format!("chmod 600 {}", file.display()));
}

#[test]
fn google_without_a_workspace_claim_warns() {
    let mut config = Config {
        issuer: "https://accounts.google.com".to_owned(),
        client_id: CLIENT_ID.to_owned(),
        label: "Google".to_owned(),
        domains: vec!["example.com".to_owned()],
        new_people: false,
        passwords: true,
        roles: Vec::new(),
        scopes: Vec::new(),
        require_claim: None,
    };
    let check = any_google_account(&config, "D").unwrap();
    assert_eq!(check.status, Status::Warn);
    assert!(check.detail.contains("outside a Workspace"), "{check:?}");
    let fix = check.fix.unwrap();
    assert!(fix.starts_with("davy oidc set --data D"), "{fix}");
    config.require_claim = Some(config::Claim {
        name: "hd".to_owned(),
        value: "example.com".to_owned(),
    });
    assert_eq!(any_google_account(&config, "D"), None);
}

#[tokio::test]
async fn a_written_setting_with_roles_and_passwords_fails() {
    let fake = Fake::start().await;
    let data = data(&fake, true);
    let text = std::fs::read_to_string(data.join(config::FILE)).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["roles"] = serde_json::json!([{"name": "ops", "level": "full"}]);
    std::fs::write(data.join(config::FILE), value.to_string()).unwrap();
    let check = oidc(&data, &public_url(), env(&data), "D").await.unwrap();
    assert_eq!(check.status, Status::Fail);
    let file = data.join(config::FILE);
    assert_eq!(
        check.detail,
        format!(
            "{}: roles need --passwords off: a password sign-in would bypass the provider's roles, run `davy oidc set` again",
            file.display()
        )
    );
}
