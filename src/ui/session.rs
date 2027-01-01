//! The [`Accounts`] of a self-hosted Davy: a session cookie looked up in the
//! SQLite tables, and what login needs to stay cheap under attack.

use super::{Refusal, oidc::Sso};
use crate::{
    accounts::{
        Accounts, Person, Secret,
        backoff::{self, Backoff, Target},
        store::{self, Change},
    },
    http::internal,
    store::{Job, Sender, Write},
    time,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use rusqlite::Connection;
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub const COOKIE: &str = "__Host-davy_session";
/// Argon2 runs at once at most this often, so logins cannot take every
/// blocking thread or more than this many times [`crate::accounts::HASH_MEMORY`].
pub const HASHES_AT_ONCE: usize = 2;
/// Requests that may wait for a hash slot, in the order they came, and for
/// how long. Logins that arrive together then wait their turn, and a flood
/// has to keep this many waiting to refuse anyone.
pub const HASH_QUEUE: usize = 32;
pub const HASH_WAIT: Duration = Duration::from_secs(3);
const TOO_MANY: &str = "too many attempts for this e-mail, wait";

/// Where [`Local`] reads the time that the waits of guesses count from.
pub(super) type Clock = Box<dyn Fn() -> Instant + Send + Sync>;

/// Which count an attempt to guess a password goes to. A login and a
/// password change in an open session count apart, so failed logins for an
/// e-mail do not keep its person from changing their password.
#[derive(Clone, Copy)]
pub(super) enum Guess {
    Login,
    Change,
}

pub struct Local {
    db: Mutex<Connection>,
    /// The writer's UI queue.
    pub(super) writes: Sender,
    logins: Mutex<Backoff>,
    changes: Mutex<Backoff>,
    /// At most [`HASHES_AT_ONCE`] hashes, so they never hold more memory
    /// than that many times [`crate::accounts::HASH_MEMORY`].
    pub(super) hashing: Arc<Semaphore>,
    pub(super) queue: Semaphore,
    /// [`Instant::now`], or in a test a clock that moves only when the test
    /// moves it.
    pub(super) clock: Clock,
    /// How long a request waits for a hash slot: [`HASH_WAIT`], or in a test
    /// longer than any hash takes on a loaded machine.
    pub(super) hash_wait: Duration,
    /// The OpenID Connect provider people sign in through, if one is set.
    pub(super) sso: Option<Sso>,
}

/// The right to run one Argon2 hash.
pub(super) struct Slot {
    _permit: OwnedSemaphorePermit,
}

impl Local {
    /// `db` reads the account tables and `writes` is
    /// [`crate::store::Writer::ui`].
    pub fn new(db: Connection, writes: Sender) -> Self {
        Self {
            db: Mutex::new(db),
            writes,
            logins: Mutex::new(Backoff::new(backoff::CAPACITY)),
            changes: Mutex::new(Backoff::new(backoff::CAPACITY)),
            hashing: Arc::new(Semaphore::new(HASHES_AT_ONCE)),
            queue: Semaphore::new(HASH_QUEUE),
            clock: Box::new(Instant::now),
            hash_wait: HASH_WAIT,
            sso: None,
        }
    }

    /// [`Self::new`] whose people sign in through `provider` too. The
    /// sessions of a provider no longer set end here, at start, and with
    /// passwords off so do the sessions passwords opened.
    pub fn with_sso(mut self, provider: Option<crate::oidc::Provider>) -> anyhow::Result<Self> {
        self.sso = provider.map(Sso::new);
        let db = self.db.lock().map_err(|e| anyhow::anyhow!("{e}"))?;
        let issuer = self.sso.as_ref().map(|s| s.provider.config.issuer.as_str());
        crate::accounts::sso::end_provider_sessions(&db, issuer)?;
        if !self.passwords() {
            crate::accounts::sso::end_password_sessions(&db)?;
        }
        drop(db);
        Ok(self)
    }

    /// Whether people may sign in with a password.
    pub(super) fn passwords(&self) -> bool {
        self.sso
            .as_ref()
            .is_none_or(|s| s.provider.config.passwords)
    }

    /// The level of `session` against the mapping and issuer set now, or
    /// `None` when the session no longer lets its person in. Without a
    /// mapping everyone is full. With one, a session that recorded no
    /// roles was opened before the mapping, and one whose roles another
    /// issuer sent reads names that meant something else; both end.
    fn level(&self, session: &store::Session) -> Option<crate::access::Level> {
        let config = self.sso.as_ref().map(|s| &s.provider.config);
        match config {
            Some(c) if !c.roles.is_empty() => {
                let issuer = crate::accounts::sso::issuer_hash(&c.issuer);
                if session.roles_issuer.as_deref() != Some(issuer.as_slice()) {
                    return None;
                }
                c.level(session.roles.as_deref()?)
            }
            _ => Some(crate::access::Level::Full),
        }
    }

    /// Refuses a login, welcome or password change when the provider is
    /// the only way in.
    pub(super) fn password_allowed(&self) -> Result<(), Refusal> {
        match &self.sso {
            Some(s) if !self.passwords() => Err(Refusal::new(
                StatusCode::FORBIDDEN,
                format!("This Davy signs in with {} only", s.provider.config.label),
            )),
            _ => Ok(()),
        }
    }

    pub(super) fn db(&self) -> Result<MutexGuard<'_, Connection>, Refusal> {
        self.db.lock().map_err(|e| internal(e).into())
    }

    /// A hash slot, after the requests that waited before this one, or `429`
    /// when [`HASH_QUEUE`] wait already or none frees in `hash_wait`.
    pub(super) async fn slot(&self) -> Result<Slot, Refusal> {
        let busy = || Refusal::wait(Duration::from_secs(1), "too many logins at once, try again");
        let _waiting = self.queue.try_acquire().map_err(|_full| busy())?;
        let permit =
            tokio::time::timeout(self.hash_wait, Arc::clone(&self.hashing).acquire_owned())
                .await
                .map_err(|_late| busy())?
                .map_err(internal)?;
        Ok(Slot { _permit: permit })
    }

    fn backoff(&self, guess: Guess) -> &Mutex<Backoff> {
        match guess {
            Guess::Login => &self.logins,
            Guess::Change => &self.changes,
        }
    }

    /// Refuses a guess at `target` that is still in its wait, without
    /// counting it. [`Self::attempt`] counts it later, once it has a slot.
    pub(super) fn check(&self, guess: Guess, target: Target<'_>) -> Result<(), Refusal> {
        let backoff = self.backoff(guess).lock().map_err(internal)?;
        match backoff.waiting(target, (self.clock)()) {
            Some(wait) => Err(Refusal::wait(wait, TOO_MANY)),
            None => Ok(()),
        }
    }

    /// Counts an attempt to guess the password of `target`, or says how
    /// long to wait.
    pub(super) fn attempt(&self, guess: Guess, target: Target<'_>) -> Result<(), Refusal> {
        let mut backoff = self.backoff(guess).lock().map_err(internal)?;
        backoff
            .attempt(target, (self.clock)())
            .map_err(|wait| Refusal::wait(wait, TOO_MANY))
    }

    pub(super) fn succeeded(&self, guess: Guess, user: i64) {
        if let Ok(mut backoff) = self.backoff(guess).lock() {
            backoff.succeeded(user);
        }
    }
}

impl Accounts for Local {
    fn person(&self, headers: &HeaderMap) -> anyhow::Result<Option<Person>> {
        let Some(secret) = secret(headers) else {
            return Ok(None);
        };
        let hash = secret.hash();
        let now = time::now_ms();
        let session = {
            let db = self.db.lock().map_err(|e| anyhow::anyhow!("{e}"))?;
            store::session(&db, &hash, now)?
        };
        // With passwords off, a session a password opened before ends.
        let session = session.filter(|s| s.sso || self.passwords());
        let Some(session) = session else {
            return Ok(None);
        };
        let Some(level) = self.level(&session) else {
            return Ok(None);
        };
        if session.stale {
            let (done, _) = tokio::sync::oneshot::channel();
            let job = Job::Account(Change::Touch {
                session: hash,
                at: now,
            });
            // A full queue skips this touch, and the next request tries again.
            drop(self.writes.try_send(Write { job, done }));
        }
        Ok(Some(Person {
            id: session.user_id,
            email: session.email,
            level,
        }))
    }
}

/// The session secret in the request's cookie, if it has a well-formed one.
pub fn secret(headers: &HeaderMap) -> Option<Secret> {
    cookie_value(headers, COOKIE).and_then(Secret::parse)
}

/// The value of the request's first cookie called `name`.
pub fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(n, _)| *n == name)
        .map(|(_, value)| value)
}

/// The cookie that holds `secret` for `max_age_ms`, until the session can
/// end at the latest.
pub fn cookie(secret: &Secret, max_age_ms: i64) -> Result<HeaderValue, Refusal> {
    let max_age = max_age_ms / 1000;
    let value = format!(
        "{COOKIE}={}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age}",
        secret.encode()
    );
    HeaderValue::try_from(value).map_err(|e| internal(e).into())
}

/// The cookie that makes the browser forget the session.
pub fn forget() -> HeaderValue {
    HeaderValue::from_static(
        "__Host-davy_session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0",
    )
}
