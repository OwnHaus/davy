//! Sign-in to the web UI through an OpenID Connect provider: the setting,
//! the provider's documents and keys, and the checks of an ID token. The
//! routes that use it live in `crate::ui::oidc`; docs/design.md, "Sign in
//! with OIDC", says why each rule is there.

pub mod cli;
pub mod config;
mod discovery;
mod fetch;
mod id_token;
mod keys;
pub mod logout;
pub mod provider;

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod keys_tests;
#[cfg(test)]
mod tests;

pub use config::Config;
pub use provider::Provider;

use crate::accounts::Email;

/// Who the provider says signed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub issuer: String,
    pub subject: String,
    pub email: Email,
    /// The provider's session id, when the ID token names one.
    pub sid: Option<String>,
    /// When the provider issued the ID token, in Unix seconds of its
    /// clock.
    pub issued_at: i64,
    /// The roles of the setting's mapping the ID token holds, sorted; `None`
    /// without a mapping.
    pub roles: Option<Vec<String>>,
}

/// Why a sign-in through the provider failed. The text goes to the server
/// log only; the browser gets [`Failure::code`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The provider could not be reached, or answered what Davy cannot use.
    Provider(String),
    /// The ID token failed a check.
    Token(String),
    /// The token has no e-mail the provider verified.
    Unverified,
    /// The e-mail's domain, or the required claim, is not one Davy lets in.
    Domain,
    /// The token holds no role the setting maps.
    Role,
    /// Too many sign-ins at once.
    Busy,
    /// A logout from the provider ended the session this ID token is from.
    Ended,
}

impl Failure {
    /// The fixed code the login page maps to a sentence.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Provider(_) => "provider",
            Self::Token(_) => "token",
            Self::Unverified => "unverified",
            Self::Domain => "domain",
            Self::Role => "role",
            Self::Busy => "busy",
            Self::Ended => "ended",
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Provider(why) => write!(f, "the provider: {why}"),
            Self::Token(why) => write!(f, "the ID token: {why}"),
            Self::Unverified => f.write_str("the token has no verified e-mail"),
            Self::Domain => f.write_str("the e-mail or the required claim is not allowed"),
            Self::Role => f.write_str("the token holds no role the setting maps"),
            Self::Busy => f.write_str("too many sign-ins at once"),
            Self::Ended => f.write_str("a logout from the provider ended this session"),
        }
    }
}

/// The provider set in `data`, with the client secret from `env`, or
/// `None` when people sign in with passwords only. A setting without a
/// secret stops the server, rather than starting without the sign-in.
pub fn load(
    data: &std::path::Path,
    env: impl Fn(&str) -> Option<String>,
    public_url: &url::Url,
) -> anyhow::Result<Option<Provider>> {
    let Some(config) = Config::load(data)? else {
        return Ok(None);
    };
    let secret = crate::secret::read(config::SECRET_VAR, env)?.ok_or_else(|| {
        anyhow::anyhow!(
            "{} sets a provider, but there is no client secret: write it to {} or set {}_FILE",
            data.join(config::FILE).display(),
            data.join(config::SECRET_FILE).display(),
            config::SECRET_VAR
        )
    })?;
    Provider::new(config, secret, public_url).map(Some)
}

/// Text from the provider as a log may show it: quoted with its control
/// characters escaped, and cut to [`MAX_QUOTED_CHARS`].
pub(crate) fn quoted(s: &str) -> String {
    let cut: String = s.chars().take(MAX_QUOTED_CHARS).collect();
    let more = if cut.len() < s.len() { "..." } else { "" };
    format!("{cut:?}{more}")
}

/// The most characters of the provider's text a log line quotes.
const MAX_QUOTED_CHARS: usize = 100;

/// The S256 code challenge of a PKCE verifier.
pub fn challenge(verifier: &str) -> String {
    use base64::Engine as _;
    use sha2::Digest as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier))
}
