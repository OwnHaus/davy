//! `davy oidc set` as an operator types it.

use super::{Oidc, run};
use crate::{oidc::config, test_support::scratch};
use clap::Parser;

#[derive(Parser)]
struct Davy {
    #[command(subcommand)]
    oidc: Oidc,
}

/// Runs `davy oidc set` with `args` on a new data directory, and says
/// whether it wrote the setting.
fn set(args: &[&str]) -> anyhow::Result<bool> {
    let data = scratch("oidc-cli");
    std::fs::create_dir_all(&data).unwrap();
    let dir = data.to_str().unwrap();
    let line = ["davy", "set", "--data", dir, "--client-id", "davy"];
    let davy = Davy::try_parse_from(line.iter().chain(args)).unwrap();
    run(&mut Vec::new(), davy.oidc)?;
    Ok(data.join(config::FILE).exists())
}

#[test]
fn google_without_a_workspace_claim_is_refused() {
    let google = ["--issuer", "https://accounts.google.com"];
    let refused = |more: &[&str]| {
        let args = [&google[..], more].concat();
        let e = set(&args).unwrap_err().to_string();
        assert!(e.contains("--require-claim hd=DOMAIN"), "{args:?}: {e}");
    };
    refused(&[]);
    refused(&["--domain", "example.com"]);
    refused(&["--domain", "example.com", "--domain", "gmail.com"]);
    refused(&["--require-claim", "org=example.com"]);
    let allowed = |more: &[&str]| assert!(set(&[&google[..], more].concat()).unwrap());
    allowed(&["--require-claim", "hd=example.com"]);
    allowed(&["--domain", "gmail.com"]);
    allowed(&["--domain", "gmail.com", "--domain", "googlemail.com"]);
    let other = ["--issuer", "https://login.example.com/tenant/v2.0"];
    assert!(set(&other).unwrap());
}

#[test]
fn show_prints_the_redirect_and_logout_uris_to_register() {
    let data = scratch("oidc-cli-show");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join(crate::install::SETTINGS_FILE),
        r#"{"public_url":"https://davy.example.com/","listen":"127.0.0.1:8000","mail_from":null}"#,
    )
    .unwrap();
    let dir = data.to_str().unwrap();
    let run_line = |line: &[&str]| {
        let mut out = Vec::new();
        run(&mut out, Davy::try_parse_from(line).unwrap().oidc).unwrap();
        String::from_utf8(out).unwrap()
    };
    let issuer = "https://login.example.com/tenant/v2.0";
    let set_line = [
        "davy",
        "set",
        "--data",
        dir,
        "--client-id",
        "davy",
        "--issuer",
        issuer,
    ];
    run_line(&set_line);
    assert_eq!(
        run_line(&["davy", "show", "--data", dir]),
        "issuer\thttps://login.example.com/tenant/v2.0\nclient id\tdavy\nlabel\tSSO\n\
         domains\tany\nnew people\tfalse\npasswords\ton\n\
         redirect URI\thttps://davy.example.com/ui/api/oidc/callback\n\
         logout URI\thttps://davy.example.com/ui/api/oidc/backchannel-logout\n"
    );
    let json: serde_json::Value =
        serde_json::from_str(&run_line(&["davy", "show", "--data", dir, "--json"])).unwrap();
    assert_eq!(
        (&json["redirect_uri"], &json["logout_uri"]),
        (
            &serde_json::json!("https://davy.example.com/ui/api/oidc/callback"),
            &serde_json::json!("https://davy.example.com/ui/api/oidc/backchannel-logout")
        )
    );
}
