//! The provider's discovery document: where to send the browser, where to
//! redeem a code and where the keys are.

use super::config::endpoint_allowed;
use serde::Deserialize;
use url::Url;

/// The fields of the discovery document Davy reads.
#[derive(Debug, Deserialize)]
pub struct Document {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    code_challenge_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    id_token_signing_alg_values_supported: Option<Vec<String>>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
}

/// What a sign-in needs from the document.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub authorize: Url,
    pub token: Url,
    pub keys: Url,
    /// Send the client secret in the form, not in `Authorization`.
    pub secret_in_form: bool,
}

/// The URL of the discovery document of `issuer`.
pub fn url(issuer: &str) -> String {
    let base = issuer.strip_suffix('/').unwrap_or(issuer);
    format!("{base}/.well-known/openid-configuration")
}

/// The endpoints of `doc`, or why Davy cannot use it.
pub fn endpoints(issuer: &str, issuer_url: &Url, doc: &Document) -> Result<Endpoints, String> {
    if doc.issuer != issuer {
        return Err(format!(
            "the discovery document names the issuer {}, not {issuer:?}",
            super::quoted(&doc.issuer)
        ));
    }
    let endpoint = |name: &str, s: &str| {
        Url::parse(s)
            .ok()
            .filter(|u| endpoint_allowed(issuer_url, u))
            .ok_or_else(|| format!("its {name} is not an https URL"))
    };
    let holds = |list: &Option<Vec<String>>, value: &str| {
        list.as_ref().is_some_and(|l| l.iter().any(|v| v == value))
    };
    if doc.code_challenge_methods_supported.is_some()
        && !holds(&doc.code_challenge_methods_supported, "S256")
    {
        return Err("the provider does not offer PKCE with S256".to_owned());
    }
    if doc.id_token_signing_alg_values_supported.is_some()
        && !holds(&doc.id_token_signing_alg_values_supported, "RS256")
        && !holds(&doc.id_token_signing_alg_values_supported, "ES256")
    {
        return Err("the provider signs ID tokens with neither RS256 nor ES256".to_owned());
    }
    let methods = &doc.token_endpoint_auth_methods_supported;
    let secret_in_form =
        holds(methods, "client_secret_post") && !holds(methods, "client_secret_basic");
    Ok(Endpoints {
        authorize: endpoint("authorization_endpoint", &doc.authorization_endpoint)?,
        token: endpoint("token_endpoint", &doc.token_endpoint)?,
        keys: endpoint("jwks_uri", &doc.jwks_uri)?,
        secret_in_form,
    })
}
