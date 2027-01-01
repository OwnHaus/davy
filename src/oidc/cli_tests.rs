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

#[test]
fn a_role_mapping_is_refused_with_its_reason() {
    let issuer = ["--issuer", "https://login.example.com/tenant/v2.0"];
    let refused = |more: &[&str]| set(&[&issuer[..], more].concat()).unwrap_err().to_string();
    let off = ["--passwords", "off"];
    assert_eq!(
        refused(&["--role", "davy-admin=full"]),
        "roles need --passwords off: a password sign-in would bypass the provider's roles"
    );
    assert_eq!(
        refused(&[&off[..], &["--role", "davy admin=full"]].concat()),
        "the role \"davy admin\" is not 1 to 100 ASCII letters, digits and . _ - : /"
    );
    let long = format!("{}=read", "a".repeat(101));
    assert_eq!(
        refused(&[&off[..], &["--role", &long]].concat()),
        format!(
            "the role {:?} is not 1 to 100 ASCII letters, digits and . _ - : /",
            "a".repeat(101)
        )
    );
    assert_eq!(
        refused(&[&off[..], &["--role", "=read"]].concat()),
        "the role \"\" is not 1 to 100 ASCII letters, digits and . _ - : /"
    );
    assert_eq!(
        refused(&[&off[..], &["--role", "davy-admin=admin"]].concat()),
        "unknown level \"admin\": give read, triage or full"
    );
    assert_eq!(
        refused(&[&off[..], &["--role", "davy-admin"]].concat()),
        "--role is NAME=LEVEL"
    );
    let twice = ["--role", "ops=triage", "--role", "ops=full"];
    assert_eq!(
        refused(&[&off[..], &twice].concat()),
        "the role \"ops\" is given twice"
    );
    let fine = [
        "--role",
        "/davy/Ops:on-call_1.x=triage",
        "--role",
        "ops=full",
    ];
    assert!(set(&[&issuer[..], &off, &fine].concat()).unwrap());
}

#[test]
fn show_prints_the_roles_in_the_order_given() {
    let data = scratch("oidc-cli-roles");
    std::fs::create_dir_all(&data).unwrap();
    let dir = data.to_str().unwrap();
    let run_line = |line: &[&str]| {
        let mut out = Vec::new();
        run(&mut out, Davy::try_parse_from(line).unwrap().oidc).unwrap();
        String::from_utf8(out).unwrap()
    };
    let mut line = vec!["davy", "set", "--data", dir, "--client-id", "davy"];
    line.extend(["--issuer", "https://login.example.com/tenant/v2.0"]);
    line.extend(["--passwords", "off", "--role", "viewer=read"]);
    line.extend(["--role", "ops=full"]);
    run_line(&line);
    assert_eq!(
        run_line(&["davy", "show", "--data", dir]),
        "issuer\thttps://login.example.com/tenant/v2.0\nclient id\tdavy\nlabel\tSSO\n\
         domains\tany\nnew people\tfalse\npasswords\toff\n\
         role\tviewer=read\nrole\tops=full\n\
         redirect URI\tPUBLIC_URL/ui/api/oidc/callback\n\
         logout URI\tPUBLIC_URL/ui/api/oidc/backchannel-logout\n"
    );
    let json: serde_json::Value =
        serde_json::from_str(&run_line(&["davy", "show", "--data", dir, "--json"])).unwrap();
    assert_eq!(
        json["oidc"]["roles"],
        serde_json::json!([
            {"name": "viewer", "level": "read"},
            {"name": "ops", "level": "full"}
        ])
    );
}

#[test]
fn a_scope_is_refused_with_its_reason() {
    let issuer = ["--issuer", "https://login.example.com/tenant/v2.0"];
    let refused = |more: &[&str]| set(&[&issuer[..], more].concat()).unwrap_err().to_string();
    assert_eq!(
        refused(&["--scope", "openid"]),
        "the scope \"openid\" is always asked for"
    );
    assert_eq!(
        refused(&["--scope", "email"]),
        "the scope \"email\" is always asked for"
    );
    assert_eq!(
        refused(&["--scope", "roles", "--scope", "roles"]),
        "the scope \"roles\" is given twice"
    );
    assert_eq!(
        refused(&["--scope", "roles profile"]),
        "the scope \"roles profile\" is not 1 to 100 ASCII letters, digits and . _ - : /"
    );
    assert_eq!(
        refused(&["--scope", ""]),
        "the scope \"\" is not 1 to 100 ASCII letters, digits and . _ - : /"
    );
    let fine = ["--scope", "roles", "--scope", "api://davy/read.all"];
    assert!(set(&[&issuer[..], &fine].concat()).unwrap());
}

#[test]
fn google_with_a_role_mapping_is_refused() {
    let args = [
        "--issuer",
        "https://accounts.google.com",
        "--require-claim",
        "hd=example.com",
        "--passwords",
        "off",
        "--role",
        "admin=full",
    ];
    assert_eq!(
        set(&args).unwrap_err().to_string(),
        "Google sends no roles claim: leave out --role"
    );
    assert!(set(&args[..6]).unwrap());
}

#[test]
fn show_prints_the_scopes_after_openid_email() {
    let data = scratch("oidc-cli-scopes");
    std::fs::create_dir_all(&data).unwrap();
    let dir = data.to_str().unwrap();
    let run_line = |line: &[&str]| {
        let mut out = Vec::new();
        run(&mut out, Davy::try_parse_from(line).unwrap().oidc).unwrap();
        String::from_utf8(out).unwrap()
    };
    let mut line = vec!["davy", "set", "--data", dir, "--client-id", "davy"];
    line.extend(["--issuer", "https://login.example.com/tenant/v2.0"]);
    line.extend(["--scope", "roles", "--scope", "groups"]);
    run_line(&line);
    assert_eq!(
        run_line(&["davy", "show", "--data", dir]),
        "issuer\thttps://login.example.com/tenant/v2.0\nclient id\tdavy\nlabel\tSSO\n\
         domains\tany\nnew people\tfalse\npasswords\ton\n\
         scope\topenid email roles groups\n\
         redirect URI\tPUBLIC_URL/ui/api/oidc/callback\n\
         logout URI\tPUBLIC_URL/ui/api/oidc/backchannel-logout\n"
    );
    let json: serde_json::Value =
        serde_json::from_str(&run_line(&["davy", "show", "--data", dir, "--json"])).unwrap();
    assert_eq!(
        json["oidc"]["scopes"],
        serde_json::json!(["roles", "groups"])
    );
}

#[test]
fn a_set_that_drops_the_role_mapping_warns_that_everyone_is_full() {
    let data = scratch("oidc-cli-dropped");
    std::fs::create_dir_all(&data).unwrap();
    let dir = data.to_str().unwrap();
    let run_line = |more: &[&str]| {
        let mut line = vec!["davy", "set", "--data", dir, "--client-id", "davy"];
        line.extend(["--issuer", "https://login.example.com/tenant/v2.0"]);
        line.extend(["--passwords", "off"]);
        line.extend(more);
        let mut out = Vec::new();
        run(&mut out, Davy::try_parse_from(line).unwrap().oidc).unwrap();
        String::from_utf8(out).unwrap()
    };
    let note = "the setting before mapped roles and this one maps none: after a restart every person is full";
    assert!(!run_line(&["--role", "ops=full"]).contains(note));
    let text = run_line(&[]);
    assert!(
        text.ends_with(&format!("restart davy serve to apply\n{note}\n")),
        "{text}"
    );
    assert!(!run_line(&[]).contains(note), "nothing is mapped before");
    run_line(&["--role", "ops=full"]);
    let json: serde_json::Value = serde_json::from_str(&run_line(&["--json"])).unwrap();
    assert_eq!(json["note"], note);
    assert_eq!(json["oidc"].get("roles"), None);
}
