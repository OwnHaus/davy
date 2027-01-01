//! The checks of a logout token, after its signature, and what Davy keeps
//! of the logouts it took. See "Back-channel logout" in docs/design.md.

use super::id_token::{self, Expect};
use serde_json::{Map, Value};
use std::collections::HashMap;

/// The member of `events` that makes a JWT a logout token.
const EVENT: &str = "http://schemas.openid.net/event/backchannel-logout";
/// Logout tokens whose `jti` is kept to refuse a replay; when full, the
/// one that is kept the shortest goes.
pub(crate) const MAX_SEEN: usize = 10_000;
/// Subjects and session ids whose ID tokens are refused after a logout,
/// each; when full, the one that is kept the shortest goes.
pub(crate) const MAX_ENDED: usize = 10_000;
/// How long ID tokens are refused after a logout, in milliseconds: as
/// long as Davy takes an ID token issued before it, so none of those gets
/// past the subject rule. The logout's own `iat` may be up to the leeway
/// ahead of Davy's clock, and an ID token issued in that second passes
/// for the oldest age plus the leeway after it, one second more for the
/// rounding of `iat`.
pub(crate) const ENDED_MS: i64 = (id_token::MAX_AGE_S + 2 * id_token::LEEWAY_S + 1) * 1000;

/// A logout token that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logout {
    pub subject: Option<String>,
    pub sid: Option<String>,
    jti: String,
    /// Unix seconds, of the provider's clock.
    iat: i64,
    exp: i64,
}

/// Why a logout token was not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// It fails a check. The text is Davy's.
    Invalid(String),
    /// Davy cannot check it now; the provider may send it again after
    /// `retry_s` seconds.
    Later { why: String, retry_s: u64 },
}

/// Whether the header's `typ`, when present, is `logout+jwt` or `JWT`.
/// Section 2.4 of Back-Channel Logout 1.0 only recommends `logout+jwt`,
/// and some JOSE libraries write `JWT` whatever the token is. An ID token
/// is kept out by `events` and `nonce` instead.
pub fn typ(token: &str) -> Result<(), String> {
    let header = jsonwebtoken::decode_header(token)
        .map_err(|_unreadable| "its header cannot be read".to_owned())?;
    let Some(typ) = header.typ else {
        return Ok(());
    };
    let typ = typ.to_ascii_lowercase();
    match typ.strip_prefix("application/").unwrap_or(&typ) {
        "logout+jwt" | "jwt" => Ok(()),
        _ => Err("its typ is neither logout+jwt nor JWT".to_owned()),
    }
}

/// The logout the claims name, once every check of section 2.6 passes.
/// `expect.nonce` is not looked at: a logout token has none.
pub fn check(claims: &Map<String, Value>, expect: &Expect) -> Result<Logout, String> {
    id_token::shared(claims, expect)?;
    let text = |name: &str| claims.get(name).and_then(Value::as_str);
    let jti = text("jti").filter(|j| id_token::fits(j));
    let Some(jti) = jti else {
        return Err("jti is missing, empty or longer than 255 characters".to_owned());
    };
    let event = claims
        .get("events")
        .and_then(Value::as_object)
        .and_then(|events| events.get(EVENT));
    if !event.is_some_and(Value::is_object) {
        return Err("events has no back-channel logout event".to_owned());
    }
    let named = |name: &str| match claims.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if id_token::fits(s) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{name} is not a string of 1 to 255 characters")),
    };
    let (subject, sid) = (named("sub")?, named("sid")?);
    if subject.is_none() && sid.is_none() {
        return Err("it has neither sub nor sid".to_owned());
    }
    if claims.contains_key("nonce") {
        return Err("it has a nonce".to_owned());
    }
    let time = |name: &str| claims.get(name).and_then(id_token::seconds);
    Ok(Logout {
        subject,
        sid,
        jti: jti.to_owned(),
        iat: time("iat").unwrap_or_default(),
        exp: time("exp").unwrap_or_default(),
    })
}

/// The logouts Davy took lately: the `jti` of each, and whose ID tokens
/// they end. In memory, as an ID token reaches Davy only from its own
/// request to the token endpoint and lives minutes. Keys are BLAKE3
/// hashes, so an entry has a fixed size whatever the provider sent.
#[derive(Default)]
pub struct Memory {
    /// When each `jti` may be taken again, in Unix milliseconds.
    seen: HashMap<blake3::Hash, i64>,
    /// For each subject, whose ID tokens its logouts end.
    subjects: HashMap<blake3::Hash, Ended>,
    /// For each session id, until when its ID tokens are refused.
    sids: HashMap<blake3::Hash, i64>,
}

/// The logouts of one subject: ID tokens issued up to the `iat` of the
/// newest one are refused until `until`, in Unix milliseconds.
#[derive(Clone, Copy)]
struct Ended {
    /// Of a logout by `sub` alone, which ends every ID token.
    every: Option<i64>,
    /// Of a logout by `sub` and `sid`, which ends ID tokens without `sid`
    /// too.
    sidless: Option<i64>,
    until: i64,
}

impl Memory {
    /// Keeps `logout`, taken at `now` in Unix milliseconds, unless its
    /// `jti` came before.
    pub fn take(&mut self, logout: &Logout, now: i64) -> Result<(), String> {
        let jti = blake3::hash(logout.jti.as_bytes());
        if self.seen.get(&jti).is_some_and(|until| *until > now) {
            return Err("its jti was taken before".to_owned());
        }
        // The last second the token passes the checks of `exp` and `iat`,
        // and 1 more, as the checks read the clock in whole seconds.
        let last = logout
            .exp
            .min(logout.iat.saturating_add(id_token::MAX_AGE_S))
            .saturating_add(id_token::LEEWAY_S + 1);
        keep(
            &mut self.seen,
            jti,
            last.saturating_mul(1000),
            |u| *u,
            now,
            MAX_SEEN,
        );
        let until = now + ENDED_MS;
        if let Some(subject) = &logout.subject {
            let key = blake3::hash(subject.as_bytes());
            let mut ended = self
                .subjects
                .get(&key)
                .copied()
                .filter(|e| e.until > now)
                .unwrap_or(Ended {
                    every: None,
                    sidless: None,
                    until,
                });
            let newest = |old: Option<i64>| Some(old.map_or(logout.iat, |i| i.max(logout.iat)));
            if logout.sid.is_some() {
                ended.sidless = newest(ended.sidless);
            } else {
                ended.every = newest(ended.every);
            }
            ended.until = until;
            keep(&mut self.subjects, key, ended, |e| e.until, now, MAX_ENDED);
        }
        if let Some(sid) = &logout.sid {
            let key = blake3::hash(sid.as_bytes());
            keep(&mut self.sids, key, until, |u| *u, now, MAX_ENDED);
        }
        Ok(())
    }

    /// Forgets the `jti` of `logout`, whose sessions could not be ended,
    /// so the provider may send it again. The ID tokens it ends stay
    /// refused.
    pub fn forget(&mut self, logout: &Logout) {
        self.seen.remove(&blake3::hash(logout.jti.as_bytes()));
    }

    /// Whether a logout ended the ID token of `subject` with `sid`, issued
    /// at `iat` in Unix seconds, at `now` in Unix milliseconds. An ID token
    /// issued in the logout's second is ended too: whole seconds cannot
    /// order the two.
    pub fn ended(&self, subject: &str, sid: Option<&str>, iat: i64, now: i64) -> bool {
        let by_subject = self
            .subjects
            .get(&blake3::hash(subject.as_bytes()))
            .filter(|e| e.until > now)
            .is_some_and(|e| {
                let sidless = e.sidless.filter(|_| sid.is_none());
                e.every.max(sidless).is_some_and(|ended| iat <= ended)
            });
        let by_sid = sid.is_some_and(|sid| {
            self.sids
                .get(&blake3::hash(sid.as_bytes()))
                .is_some_and(|until| *until > now)
        });
        by_subject || by_sid
    }
}

/// Puts `value` under `key` in `map`, which holds at most `max`. When
/// full, the entries that ended by `now` go, then the one that ends the
/// soonest.
fn keep<V>(
    map: &mut HashMap<blake3::Hash, V>,
    key: blake3::Hash,
    value: V,
    until: fn(&V) -> i64,
    now: i64,
    max: usize,
) {
    if map.len() >= max && !map.contains_key(&key) {
        map.retain(|_, v| until(v) > now);
    }
    if map.len() >= max && !map.contains_key(&key) {
        let soonest = map.iter().min_by_key(|(_, v)| until(v)).map(|(k, _)| *k);
        if let Some(soonest) = soonest {
            map.remove(&soonest);
        }
    }
    map.insert(key, value);
}

#[cfg(test)]
#[path = "logout_tests.rs"]
mod tests;
