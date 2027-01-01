//! The setting `davy oidc set` writes to `DATA/oidc.json`, which the server,
//! `davy doctor` and `davy user add` read.

use crate::accounts::Email;
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::path::Path;
use url::Url;

/// The setting, in the data directory.
pub const FILE: &str = "oidc.json";
/// The client secret when neither variable below is set.
pub const SECRET_FILE: &str = "oidc-client-secret";
/// The variable that holds the client secret; `_FILE` names a file.
pub const SECRET_VAR: &str = "DAVY_OIDC_CLIENT_SECRET";
/// The path of the callback under the public URL.
pub const CALLBACK: &str = "ui/api/oidc/callback";
/// The path of the back-channel logout route under the public URL.
pub const LOGOUT: &str = "ui/api/oidc/backchannel-logout";
const MAX_LABEL_CHARS: usize = 40;
const MAX_DOMAINS: usize = 50;
const MAX_TEXT_BYTES: usize = 1024;
/// The host of Google's issuer, where anyone can make an account.
const GOOGLE: &str = "accounts.google.com";
/// The domains whose every address is a Google account Google made.
const GMAIL: [&str; 2] = ["gmail.com", "googlemail.com"];
/// Why a setting that [`Config::any_google_account`] is refused.
pub const ANY_GOOGLE_ACCOUNT: &str = "a Google account outside a Workspace can hold a verified address at any domain, and would sign in as the user with that e-mail: add --require-claim hd=DOMAIN with the Workspace's primary domain, or let in only --domain gmail.com";

/// Which provider signs people in, and who may.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Kept as typed: every token's `iss` must equal it.
    pub issuer: String,
    pub client_id: String,
    /// The name on the button.
    pub label: String,
    /// When not empty, an e-mail's domain must be one of these.
    #[serde(default)]
    pub domains: Vec<String>,
    /// Whether an allowed e-mail without a user gets one.
    #[serde(default)]
    pub new_people: bool,
    /// Whether people may still sign in with a password.
    pub passwords: bool,
    /// A claim every token must carry with this value.
    #[serde(default)]
    pub require_claim: Option<Claim>,
}

/// A claim and the value it must have, or hold when it is a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub name: String,
    pub value: String,
}

impl Config {
    /// Refuses a setting the server could not run, with the reason.
    pub fn check(&self) -> Result<(), String> {
        issuer_url(&self.issuer)?;
        if self.client_id.is_empty() || self.client_id.len() > MAX_TEXT_BYTES {
            return Err("the client id is empty or longer than 1,024 bytes".to_owned());
        }
        let chars = self.label.chars().count();
        if chars == 0 || chars > MAX_LABEL_CHARS || self.label.chars().any(char::is_control) {
            return Err("the label has 1 to 40 printable characters".to_owned());
        }
        if self.domains.len() > MAX_DOMAINS {
            return Err(format!("at most {MAX_DOMAINS} domains"));
        }
        for d in &self.domains {
            if Email::parse(&format!("a@{d}")).is_err() || d != &d.to_lowercase() || d.contains('@')
            {
                return Err(format!(
                    "{d:?} is not a lowercase domain such as example.com"
                ));
            }
        }
        if self.new_people && self.domains.is_empty() {
            return Err(
                "new people need at least one --domain, so no setting lets a whole provider in"
                    .to_owned(),
            );
        }
        if let Some(c) = &self.require_claim
            && (c.name.is_empty() || c.value.is_empty() || c.name.len() + c.value.len() > 256)
        {
            return Err("a required claim is NAME=VALUE, 256 bytes at most".to_owned());
        }
        Ok(())
    }

    /// The setting in `data`, or `None` when there is none.
    pub fn load(data: &Path) -> anyhow::Result<Option<Self>> {
        let path = data.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let config: Self = serde_json::from_str(&text).with_context(|| {
            format!("{} is not valid, run `davy oidc set` again", path.display())
        })?;
        config
            .check()
            .map_err(|e| anyhow::anyhow!("{}: {e}, run `davy oidc set` again", path.display()))?;
        Ok(Some(config))
    }

    /// Whether the issuer is Google's and lets in an account outside a
    /// Workspace with a verified address at the company's domain: no `hd`
    /// claim is required, and a domain other than Gmail's may sign in.
    pub fn any_google_account(&self) -> bool {
        let google = Url::parse(&self.issuer).is_ok_and(|u| u.host_str() == Some(GOOGLE));
        let hd = self.require_claim.as_ref().is_some_and(|c| c.name == "hd");
        let gmail = !self.domains.is_empty() && self.domains.iter().all(|d| GMAIL.contains(&&**d));
        google && !hd && !gmail
    }

    /// Whether `email` may sign in by the domain list.
    pub fn domain_allowed(&self, email: &Email) -> bool {
        let domain = email.as_str().rsplit_once('@').map_or("", |(_, d)| d);
        self.domains.is_empty() || self.domains.iter().any(|d| d == domain)
    }
}

/// The redirect URI registered at the provider.
pub fn redirect_uri(public_url: &Url) -> String {
    let base = public_url.as_str().trim_end_matches('/');
    format!("{base}/{CALLBACK}")
}

/// The back-channel logout URI registered at the provider.
pub fn logout_uri(public_url: &Url) -> String {
    let base = public_url.as_str().trim_end_matches('/');
    format!("{base}/{LOGOUT}")
}

/// The issuer as a URL: https, or http to a loopback address, without user
/// info, query or fragment.
pub fn issuer_url(issuer: &str) -> Result<Url, String> {
    let url = Url::parse(issuer).map_err(|e| format!("the issuer {issuer:?} is not a URL: {e}"))?;
    if !crate::install::encrypted_or_local(&url) {
        return Err(format!(
            "the issuer {issuer:?} is not https, nor http to a loopback address"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the issuer holds a user name or password".to_owned());
    }
    if url.query().is_some() || url.fragment().is_some() || url.host_str().is_none() {
        return Err(format!(
            "the issuer {issuer:?} has a query, a fragment or no host"
        ));
    }
    Ok(url)
}

/// Whether `endpoint`, read from the provider's documents, may be reached:
/// https without user info, or loopback http when the issuer is too.
pub fn endpoint_allowed(issuer: &Url, endpoint: &Url) -> bool {
    let clean = endpoint.username().is_empty() && endpoint.password().is_none();
    let scheme = endpoint.scheme() == "https"
        || (issuer.scheme() == "http"
            && crate::install::loopback(issuer)
            && crate::install::loopback(endpoint)
            && endpoint.scheme() == "http");
    clean && scheme && endpoint.host_str().is_some()
}
