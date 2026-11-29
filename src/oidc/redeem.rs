//! The token endpoint: a code and its PKCE verifier for an ID token.

use super::{Endpoints, Failure, Provider, fetch};
use reqwest::{Method, header};
use url::form_urlencoded;

impl Provider {
    /// The ID token for `code`, from Davy's own request to the provider.
    /// The access token and any refresh token are dropped unread.
    pub(super) async fn redeem(
        &self,
        endpoints: &Endpoints,
        code: &str,
        verifier: &str,
    ) -> Result<String, Failure> {
        let mut request = self
            .request(Method::POST, endpoints.token.as_str())
            .map_err(Failure::Provider)?
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        // The form is done before the request waits: its encoder is not Send.
        let body = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", "authorization_code")
                .append_pair("code", code)
                .append_pair("redirect_uri", &self.redirect)
                .append_pair("code_verifier", verifier);
            if endpoints.secret_in_form {
                form.append_pair("client_id", &self.config.client_id)
                    .append_pair("client_secret", &self.secret);
            } else {
                // RFC 6749 2.3.1: both are form-encoded before they are joined.
                let encode =
                    |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
                request =
                    request.basic_auth(encode(&self.config.client_id), Some(encode(&self.secret)));
            }
            form.finish()
        };
        let answer = fetch::send(
            request.body(body),
            fetch::MAX_DOCUMENT,
            "the token endpoint",
        )
        .await
        .map_err(Failure::Provider)?;
        let doc: serde_json::Value = serde_json::from_slice(&answer.body).unwrap_or_default();
        if answer.status != 200 {
            return Err(Failure::Provider(format!(
                "the token endpoint answered {}{}",
                answer.status,
                error_code(&doc)
                    .map(|e| format!(" with {e}"))
                    .unwrap_or_default()
            )));
        }
        doc.get("id_token")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| Failure::Provider("the token endpoint sent no ID token".to_owned()))
    }
}

/// The `error` of a refusal when it is a plain OAuth error code, so the log
/// never holds free text from the provider.
fn error_code(doc: &serde_json::Value) -> Option<&str> {
    doc.get("error")
        .and_then(serde_json::Value::as_str)
        .filter(|e| e.len() <= 64 && e.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
}
