//! Back-channel logout: the provider's server posts a logout token, and
//! Davy ends the sessions it names. No cookie, no `Origin`: the logout
//! token, signed by the provider, is the credential. See "Back-channel
//! logout" in docs/design.md.

use super::{Refusal, account::BODY_TIMEOUT, busy, oidc::Sso, session::Local};
use crate::{
    accounts::{
        sso::{SignOut, sid_hash},
        store::Change,
    },
    http::{body, client::ClientAddr},
    oidc::{self, logout::Refused},
    store::{self, Job},
    time,
};
use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Where the provider posts logout tokens.
pub const ROUTE: &str = "/ui/api/oidc/backchannel-logout";
/// What a logout request body may weigh. A logout token is a few hundred
/// bytes to a few KiB.
pub const MAX_BODY: usize = 16 * 1024;
/// What every refusal answers, as section 2.8 of Back-Channel Logout 1.0
/// has it. The reason goes to the log only.
const REFUSED: &str = "invalid_request";
/// What a token Davy cannot check now answers, the OAuth 2.0 error for a
/// server that cannot take a request for now.
const LATER: &str = "temporarily_unavailable";

/// The route, when a provider is set. Without one the path answers as
/// any other unknown route.
pub fn routes(local: Arc<Local>) -> Router {
    if local.sso.is_none() {
        return Router::new();
    }
    Router::new().route(ROUTE, post(logout)).with_state(local)
}

async fn logout(
    State(local): State<Arc<Local>>,
    client: ClientAddr,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(sso) = local.sso.as_ref() else {
        return Refusal::bad(REFUSED).into_response();
    };
    let token = match logout_token(&headers, body).await {
        Ok(token) => token,
        Err(why) => return refused(sso, client, why),
    };
    let said = match sso.provider.logout(&token).await {
        Ok(said) => said,
        Err(Refused::Invalid(why)) => return refused(sso, client, &why),
        Err(Refused::Later { why, retry_s }) => return later(sso, client, &why, retry_s),
    };
    let issuer = &sso.provider.config.issuer;
    let ended = Arc::new(AtomicUsize::new(0));
    let change = Change::OidcLogout(SignOut {
        issuer: issuer.clone(),
        subject: said.subject.clone(),
        sid: said.sid.as_deref().map(|sid| sid_hash(issuer, sid)),
        passwords_off: !local.passwords(),
        ended: Arc::clone(&ended),
    });
    // The logout was kept before its sessions end, so a sign-in racing it
    // is refused. When they do not end, the provider may send it again.
    let refusal = match store::submit(&local.writes, Job::Account(change)).await {
        Ok(()) => None,
        Err(store::Refused::Full) => {
            warn(
                sso,
                format_args!("a logout from {client} was not applied: the writer is busy"),
            );
            Some(busy())
        }
        Err(e @ (store::Refused::Stopped | store::Refused::Failed(_))) => {
            Some(Refusal::from(crate::http::internal(e)))
        }
    };
    if let Some(refusal) = refusal {
        sso.provider.forget(&said);
        return refusal.into_response();
    }
    let ended = ended.load(Ordering::Relaxed);
    crate::self_report::info(
        "oidc",
        format_args!(
            "a logout from {} ended {ended} sessions",
            oidc::quoted(issuer)
        ),
    );
    StatusCode::OK.into_response()
}

/// The one `logout_token` of a form body of at most [`MAX_BODY`] bytes.
/// Every reason is Davy's text.
async fn logout_token(headers: &HeaderMap, body: Body) -> Result<String, &'static str> {
    let form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| {
            m.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        });
    if !form {
        return Err("the body is not a form");
    }
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if length.is_some_and(|n| n > MAX_BODY as u64) {
        return Err("the body is larger than 16 KiB");
    }
    let bytes = body::read_small(body, MAX_BODY, BODY_TIMEOUT)
        .await
        .map_err(|_refused| "the body is larger than 16 KiB or came too slowly")?;
    let mut tokens = url::form_urlencoded::parse(&bytes)
        .filter(|(name, _)| name == "logout_token")
        .map(|(_, value)| value);
    match (tokens.next(), tokens.next()) {
        (Some(token), None) => Ok(token.into_owned()),
        (None, _) => Err("the form has no logout_token"),
        (Some(_), Some(_)) => Err("the form has more than one logout_token"),
    }
}

/// `400` with [`REFUSED`], and the reason in the log.
fn refused(sso: &Sso, client: ClientAddr, why: &str) -> Response {
    warn(
        sso,
        format_args!("a logout from {client} was refused: {why}"),
    );
    Refusal::bad(REFUSED).into_response()
}

/// `503` with [`LATER`] and `Retry-After`, for a token Davy cannot check
/// now, and the reason in the log.
fn later(sso: &Sso, client: ClientAddr, why: &str, retry_s: u64) -> Response {
    warn(
        sso,
        format_args!("a logout from {client} could not be checked: {why}"),
    );
    Refusal::unavailable(Duration::from_secs(retry_s), LATER).into_response()
}

/// `line` in the log, one line per 10 seconds at most, as anyone can post
/// here.
fn warn(sso: &Sso, line: std::fmt::Arguments<'_>) {
    match sso.logouts_warned.may(time::now_ms()) {
        Some(0) => crate::self_report::warn("oidc", line),
        Some(skipped) => crate::self_report::warn(
            "oidc",
            format_args!("{line}; {skipped} more failed before, not logged"),
        ),
        None => {}
    }
}
