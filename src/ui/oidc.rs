//! Sign-in through the OpenID Connect provider. `start` sends the browser
//! to the provider with a fresh state, nonce and PKCE verifier, kept here
//! under a short-lived cookie; `callback` takes the browser back, redeems
//! the code and opens a session. See "Sign in with OIDC" in docs/design.md.

use super::{
    Refusal, json,
    session::{self, Local},
    write,
};
use crate::{
    accounts::{
        Secret, SecretHash,
        sso::{self, SignIn},
        store::Change,
    },
    http::{client::ClientAddr, internal},
    oidc::{self, Failure, Provider},
    time,
};
use axum::{
    Router,
    extract::{RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// The cookie that ties a callback to the browser that started it.
pub const COOKIE: &str = "__Host-davy_oidc";
/// How long a started sign-in waits for the browser to come back.
const PENDING_MS: i64 = 10 * 60 * 1000;
/// Started sign-ins kept at most; a new one pushes out the oldest.
pub(super) const MAX_PENDING: usize = 10_000;
/// A session from the provider ends this long after sign-in, used or not.
pub const SESSION_MS: i64 = 12 * 60 * 60 * 1000;
/// The longest `next` kept with a started sign-in; a longer one is
/// replaced by `/ui/`, so the map stays small when full.
pub(super) const MAX_NEXT: usize = 2048;
/// At most one failed sign-in, and one refused logout, is logged in this
/// window; the next line counts the ones left out.
const WARN_EVERY_MS: i64 = 10_000;

/// The provider, and the sign-ins started with it that wait for the
/// browser, by the hash of their cookie.
pub struct Sso {
    pub provider: Provider,
    pending: Mutex<HashMap<SecretHash, Started>>,
    /// Failed sign-ins.
    pub(super) warned: Warned,
    /// Refused back-channel logouts, apart, so that posts anyone can
    /// make do not keep failed sign-ins out of the log.
    pub(super) logouts_warned: Warned,
}

/// When a line of one kind was last logged, and how many were left out
/// since.
#[derive(Default)]
pub(super) struct Warned(Mutex<(Option<i64>, u64)>);

impl Warned {
    /// Whether a line at `now` is logged, and if so how many were left
    /// out before it.
    pub(super) fn may(&self, now: i64) -> Option<u64> {
        let mut warned = self.0.lock().ok()?;
        let (last, skipped) = &mut *warned;
        if last.is_some_and(|at| now - at < WARN_EVERY_MS) {
            *skipped += 1;
            return None;
        }
        *last = Some(now);
        Some(std::mem::take(skipped))
    }
}

struct Started {
    state: String,
    nonce: String,
    verifier: String,
    /// The page under `/ui/` to go to after.
    next: String,
    at: i64,
}

impl Sso {
    pub fn new(provider: Provider) -> Self {
        Self {
            provider,
            pending: Mutex::default(),
            warned: Warned::default(),
            logouts_warned: Warned::default(),
        }
    }

    fn keep(&self, key: SecretHash, started: Started) -> Result<(), Refusal> {
        let mut pending = self.pending.lock().map_err(internal)?;
        if pending.len() >= MAX_PENDING {
            let now = started.at;
            pending.retain(|_, s| now - s.at < PENDING_MS);
        }
        if pending.len() >= MAX_PENDING {
            let oldest = pending.iter().min_by_key(|(_, s)| s.at).map(|(k, _)| *k);
            if let Some(oldest) = oldest {
                pending.remove(&oldest);
            }
        }
        pending.insert(key, started);
        Ok(())
    }

    /// The sign-in started under `key`, once: a second callback with the
    /// same cookie finds nothing.
    fn take(&self, key: &SecretHash, now: i64) -> Result<Option<Started>, Refusal> {
        let started = self.pending.lock().map_err(internal)?.remove(key);
        Ok(started.filter(|s| now - s.at < PENDING_MS))
    }

    #[cfg(test)]
    pub(super) fn pending(&self) -> usize {
        self.pending.lock().map_or(0, |p| p.len())
    }

    /// Moves the start of every sign-in so far `ms` earlier.
    #[cfg(test)]
    pub(super) fn age(&self, ms: i64) {
        let mut pending = self.pending.lock().unwrap();
        pending.values_mut().for_each(|s| s.at -= ms);
    }

    /// Starts `n` sign-ins at `at` that no browser comes back for.
    #[cfg(test)]
    pub(super) fn fill(&self, n: usize, at: i64) {
        for _ in 0..n {
            let started = Started {
                state: String::new(),
                nonce: String::new(),
                verifier: String::new(),
                next: String::new(),
                at,
            };
            let key = Secret::random().map(|s| s.hash());
            assert!(key.is_ok_and(|k| self.keep(k, started).is_ok()));
        }
    }
}

/// How the login page offers to sign in.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(super) struct SignInOptions {
    /// The label of "Sign in with LABEL", without a provider `null`.
    provider: Option<String>,
    passwords: bool,
}

/// The sign-in routes, which need no session.
pub fn routes(local: Arc<Local>) -> Router {
    Router::new()
        .route("/ui/api/sign-in", get(options))
        .route("/ui/api/oidc/start", get(start))
        .route("/ui/api/oidc/callback", get(callback))
        .with_state(local)
}

async fn options(State(local): State<Arc<Local>>) -> Result<Response, Refusal> {
    let provider = local.sso.as_ref().map(|s| s.provider.config.label.clone());
    json(&SignInOptions {
        provider,
        passwords: local.passwords(),
    })
}

fn enabled(local: &Local) -> Result<&Sso, Refusal> {
    local.sso.as_ref().ok_or_else(|| {
        Refusal::new(
            StatusCode::NOT_FOUND,
            "this Davy signs in with passwords only",
        )
    })
}

fn query(raw: Option<String>) -> HashMap<String, String> {
    url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

async fn start(
    State(local): State<Arc<Local>>,
    client: ClientAddr,
    RawQuery(raw): RawQuery,
) -> Result<Response, Refusal> {
    let sso = enabled(&local)?;
    let next = super::account::next_page(query(raw).get("next").map(String::as_str));
    // Checked once made whole, as percent-encoding can triple its length.
    let next = if next.len() > MAX_NEXT {
        "/ui/".to_owned()
    } else {
        next
    };
    let random = || Secret::random().map(|s| s.encode()).map_err(internal);
    let (state, nonce, verifier) = (random()?, random()?, random()?);
    let challenge = oidc::challenge(&verifier);
    let url = match sso.provider.authorize_url(&state, &nonce, &challenge).await {
        Ok(url) => url,
        Err(failure) => return refused(sso, &failure, client),
    };
    let key = Secret::random().map_err(internal)?;
    let started = Started {
        state,
        nonce,
        verifier,
        next,
        at: time::now_ms(),
    };
    sso.keep(key.hash(), started)?;
    let max_age = PENDING_MS / 1000;
    let cookie = format!(
        "{COOKIE}={}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age}",
        key.encode()
    );
    see_other(&url, &[HeaderValue::try_from(cookie).map_err(internal)?])
}

async fn callback(
    State(local): State<Arc<Local>>,
    client: ClientAddr,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, Refusal> {
    let sso = enabled(&local)?;
    let q = query(raw);
    let started = match pending(&headers) {
        Some(key) => sso.take(&key.hash(), time::now_ms())?,
        None => None,
    };
    // Only the browser that started this sign-in here comes back with its
    // state: a sign-in the provider started, a replay and a forged link
    // all end here.
    let state = q.get("state").map(String::as_str);
    let Some(started) = started.filter(|s| state.is_some_and(|st| same(st, &s.state))) else {
        return failed("expired");
    };
    let (None, Some(code)) = (q.get("error"), q.get("code")) else {
        return failed("denied");
    };
    // One of the places password logins wait in, so a flood of callbacks
    // and logins share one bound.
    let Ok(_waiting) = local.queue.try_acquire() else {
        return failed("busy");
    };
    let who = match sso
        .provider
        .sign_in(code, &started.verifier, &started.nonce)
        .await
    {
        Ok(who) => who,
        Err(failure) => return refused(sso, &failure, client),
    };
    let secret = Secret::random().map_err(internal)?;
    let at = time::now_ms();
    let change = Change::OidcLogin(SignIn {
        issuer: who.issuer.clone(),
        subject: who.subject.clone(),
        email: who.email.clone(),
        may_create: sso.provider.config.new_people,
        session: secret.hash(),
        sid: who
            .sid
            .as_deref()
            .map(|sid| sso::sid_hash(&who.issuer, sid)),
        roles: who.roles.clone(),
        at,
        ends_at: at + SESSION_MS,
    });
    match write(&local.writes, change).await {
        Ok(Ok(())) => {}
        Ok(Err(why)) if why == sso::LINKED => return turned_away(sso, "linked", &why, client),
        Ok(Err(why)) => return turned_away(sso, "unknown", &why, client),
        // A full writer queue: the browser lands on a page, not on JSON.
        Err(refusal) if refusal.retry_after.is_some() => return failed("busy"),
        Err(refusal) => return Err(refusal),
    }
    // A logout that came while the session opened found nothing to end.
    // It was kept before its sessions were ended, so it is seen here.
    if sso.provider.ended(&who) {
        let logout = Change::Logout {
            session: secret.hash(),
        };
        // No cookie names the session, so no one can use it, and it ends
        // with its 12 hours: the browser gets the login page either way.
        let kept = match write(&local.writes, logout).await {
            Ok(Ok(())) => None,
            Ok(Err(why)) => Some(why),
            Err(refusal) => Some(refusal.message),
        };
        if let Some(why) = kept {
            crate::self_report::warn(
                "oidc",
                format_args!(
                    "the session of a sign-in from {client} that a logout ended could not be deleted: {why}"
                ),
            );
        }
        return refused(sso, &Failure::Ended, client);
    }
    crate::self_report::info(
        "oidc",
        format_args!("a person signed in from {client} through {}", issuer(sso)),
    );
    see_other(
        &started.next,
        &[session::cookie(&secret, SESSION_MS)?, forget()],
    )
}

/// The pending cookie of the request, if it has a well-formed one.
fn pending(headers: &HeaderMap) -> Option<Secret> {
    session::cookie_value(headers, COOKIE).and_then(Secret::parse)
}

/// Whether `a` and `b` are equal, in a time that does not tell how much of
/// them matched.
fn same(a: &str, b: &str) -> bool {
    blake3::hash(a.as_bytes()) == blake3::hash(b.as_bytes())
}

/// The login page with the code of `failure`, and its reason in the log,
/// one line per [`WARN_EVERY_MS`] at most, as anyone can make a callback
/// fail. The reason is Davy's text, with the provider's quoted and cut.
fn refused(sso: &Sso, failure: &Failure, client: ClientAddr) -> Result<Response, Refusal> {
    if matches!(
        failure,
        Failure::Unverified | Failure::Domain | Failure::Role
    ) {
        return turned_away(sso, failure.code(), &failure.to_string(), client);
    }
    if matches!(
        failure,
        Failure::Provider(_) | Failure::Token(_) | Failure::Ended
    ) {
        match sso.warned.may(time::now_ms()) {
            Some(0) => {
                crate::self_report::warn(
                    "oidc",
                    format_args!("a sign-in from {client} failed: {failure}"),
                );
            }
            Some(skipped) => crate::self_report::warn(
                "oidc",
                format_args!(
                    "a sign-in from {client} failed: {failure}; {skipped} more failed before, not logged"
                ),
            ),
            None => {}
        }
    }
    failed(failure.code())
}

/// The login page with `code`, for a person the provider vouched for and
/// Davy does not let in, and a line in the log with `why`, Davy's own
/// text. Each one is logged, as each takes a sign-in at the provider, and
/// `linked` can be someone who tries to take over a user.
fn turned_away(sso: &Sso, code: &str, why: &str, client: ClientAddr) -> Result<Response, Refusal> {
    crate::self_report::warn(
        "oidc",
        format_args!(
            "a sign-in from {client} through {} was refused ({code}): {why}",
            issuer(sso)
        ),
    );
    failed(code)
}

/// The issuer as a log line shows it.
fn issuer(sso: &Sso) -> String {
    oidc::quoted(&sso.provider.config.issuer)
}

/// `/ui/login?failed=CODE`, where the page says what went wrong.
fn failed(code: &str) -> Result<Response, Refusal> {
    see_other(&format!("/ui/login?failed={code}"), &[forget()])
}

fn see_other(to: &str, cookies: &[HeaderValue]) -> Result<Response, Refusal> {
    let mut response = StatusCode::SEE_OTHER.into_response();
    let h = response.headers_mut();
    h.insert(
        header::LOCATION,
        HeaderValue::try_from(to).map_err(internal)?,
    );
    for cookie in cookies {
        h.append(header::SET_COOKIE, cookie.clone());
    }
    Ok(response)
}

/// The cookie that makes the browser forget a started sign-in.
fn forget() -> HeaderValue {
    HeaderValue::from_static("__Host-davy_oidc=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0")
}
