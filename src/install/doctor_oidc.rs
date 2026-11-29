//! The doctor check `oidc`, when a provider is set: the setting loads, the
//! client secret is there and readable by its owner only, and the
//! provider answers discovery with keys Davy can use.

use super::{Check, Status, not_ok, ok, open_mode, sh};
use crate::oidc::{self, Config, config};
use std::path::Path;
use url::Url;

/// The check of the provider set in `data` for a server at `public_url`,
/// with `env` the environment `davy serve` reads the secret from, in the
/// data directory `d` names for a shell. `None` without a setting, so a
/// Davy that signs in with passwords only sees no new line.
pub(super) async fn oidc(
    data: &Path,
    public_url: &Url,
    env: impl Fn(&str) -> Option<String>,
    d: &str,
) -> Option<Check> {
    let again = format!(
        "davy oidc set --data {d} with the whole setting, or davy oidc off --data {d}, then restart the server"
    );
    let config = match Config::load(data) {
        Ok(config) => config?,
        Err(e) => return Some(not_ok("oidc", Status::Fail, format!("{e:#}"), again)),
    };
    let provider = match oidc::load(data, &env, public_url) {
        Ok(provider) => provider?,
        Err(e) => {
            let fix = format!(
                "write the client secret to {d}/{} and chmod 600 it, or set {}_FILE, then restart the server",
                config::SECRET_FILE,
                config::SECRET_VAR
            );
            return Some(not_ok("oidc", Status::Fail, format!("{e:#}"), fix));
        }
    };
    let (label, issuer) = (&config.label, &config.issuer);
    let keys = match provider.check().await {
        Ok(keys) => keys,
        Err(failure) => {
            let fix = format!(
                "check the issuer with davy oidc show --data {d}, and that this host reaches it"
            );
            return Some(not_ok(
                "oidc",
                Status::Fail,
                format!("{label} at {issuer}: {failure}"),
                fix,
            ));
        }
    };
    if let Some(warning) = any_google_account(&config, d) {
        return Some(warning);
    }
    let file = env(&format!("{}_FILE", config::SECRET_VAR));
    if let Some(file) = file.filter(|f| !f.is_empty())
        && let Some(mode) = open_mode(Path::new(&file))
    {
        let p = sh(&file);
        return Some(not_ok(
            "oidc",
            Status::Warn,
            format!("{p} can be read by other users (mode {mode:o})"),
            format!("chmod 600 {p}"),
        ));
    }
    let plural = if keys == 1 { "key" } else { "keys" };
    Some(ok(
        "oidc",
        format!("{label} at {issuer} answers with {keys} {plural} Davy can use"),
    ))
}

/// A warning for a setting of Google's issuer that `davy oidc set` now
/// refuses, such as one written before it did or by hand.
fn any_google_account(config: &Config, d: &str) -> Option<Check> {
    config.any_google_account().then(|| {
        not_ok(
            "oidc",
            Status::Warn,
            config::ANY_GOOGLE_ACCOUNT,
            format!(
                "davy oidc set --data {d} with the whole setting and --require-claim hd=DOMAIN, then restart the server"
            ),
        )
    })
}

#[cfg(test)]
#[path = "doctor_oidc_tests.rs"]
mod tests;
