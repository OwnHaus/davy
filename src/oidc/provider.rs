//! The provider as the server sees it: its documents, cached, and the
//! redemption of a code for an [`Identity`].

use super::{
    Failure, Identity,
    config::{self, Config},
    discovery::{self, Endpoints},
    fetch, id_token,
    keys::{self, Key, Pick},
    logout::{self, Logout, Refused},
};
use crate::net::{Client, Reach};
use jsonwebtoken::Algorithm;
use reqwest::Method;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, Semaphore};
use url::Url;

/// How long the discovery document and the keys are kept.
const KEEP_MS: i64 = 60 * 60 * 1000;
/// How long after a failed fetch, or a fetch for an unknown `kid`, the next
/// one waits, in seconds.
const RETRY_S: i64 = 30;
const RETRY_MS: i64 = RETRY_S * 1000;
/// How many code redemptions run at once.
const EXCHANGES: usize = 4;
/// How many logout tokens are checked at once. Anyone can post one, and
/// each costs a signature check.
const LOGOUT_CHECKS: usize = 4;
/// How many logout tokens wait for one of them, and for how long. A slot
/// is held for the signature check alone, never across a fetch.
const LOGOUT_QUEUE: usize = 16;
const LOGOUT_WAIT: Duration = Duration::from_secs(3);
/// How many logout tokens wait for the provider's documents at once. Posts
/// with a made-up `kid` wait here, so they cannot hold a slot that a
/// logout signed with a cached key needs.
const LOGOUT_FETCHES: usize = 16;
/// What [`Provider::signed`] says of a `kid` no key has.
const NO_KID: &str = "no key of the provider has its kid";
/// How long a sign-in waits for one of them.
const EXCHANGE_WAIT: Duration = Duration::from_secs(3);

/// Unix milliseconds, [`crate::time::now_ms`] outside tests.
pub type Wall = Box<dyn Fn() -> i64 + Send + Sync>;

/// The configured provider, with what Davy fetched from it.
pub struct Provider {
    pub config: Config,
    issuer: Url,
    secret: String,
    redirect: String,
    http: Client,
    cache: Arc<Mutex<Cache>>,
    /// Held while discovery is fetched, and while the keys are, by the
    /// task that fetches, so a request that is dropped cannot let go of it.
    discovering: Arc<Mutex<()>>,
    fetching_keys: Arc<Mutex<()>>,
    exchanges: Semaphore,
    logout_checks: Semaphore,
    logout_queue: Semaphore,
    logout_fetches: Semaphore,
    wall: Arc<dyn Fn() -> i64 + Send + Sync>,
    logouts: std::sync::Mutex<logout::Memory>,
}

/// Why [`Provider::signed`] did not check a signature.
enum Unsigned {
    Failed(Failure),
    /// No key has the token's `kid`, and the keys were fetched before the
    /// token came: the provider may have rotated since.
    KeysBehind,
}

impl From<Failure> for Unsigned {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

#[derive(Default)]
struct Cache {
    endpoints: Fetched<Endpoints>,
    keys: Fetched<Arc<[Key]>>,
}

/// A document of the provider: the last one fetched and when, and the
/// last try and why it failed. A try is recorded with its outcome, once
/// the fetch has ended.
struct Fetched<T> {
    value: Option<(T, i64)>,
    tried: Option<i64>,
    failure: String,
}

impl<T> Default for Fetched<T> {
    fn default() -> Self {
        Self {
            value: None,
            tried: None,
            failure: String::new(),
        }
    }
}

/// What [`Fetched::look`] says to do.
enum Cached<T> {
    Use(T),
    /// The last try failed less than [`RETRY_MS`] ago, for this reason.
    Fail(String),
    /// Fetch it; the old one, if any, in case that fails.
    Fetch(Option<T>),
}

impl<T: Clone> Fetched<T> {
    /// At `now`, a value younger than `keep` is used. Within [`RETRY_MS`]
    /// of the last try nothing is fetched: the old value is used when it is
    /// younger than [`KEEP_MS`] or `stale_ok`, else the try's failure.
    fn look(&self, now: i64, keep: i64, stale_ok: bool) -> Cached<T> {
        match (&self.value, self.tried) {
            (Some((value, at)), _) if now - at < keep => Cached::Use(value.clone()),
            (value, Some(tried)) if now - tried < RETRY_MS => match value {
                Some((value, at)) if stale_ok || now - at < KEEP_MS => Cached::Use(value.clone()),
                _ => Cached::Fail(self.failure.clone()),
            },
            (value, _) => Cached::Fetch(value.as_ref().map(|(v, _)| v.clone())),
        }
    }
}

impl<T> Cached<T> {
    /// The answer, unless a fetch is needed first.
    fn done(self) -> Option<Result<T, Failure>> {
        match self {
            Self::Use(value) => Some(Ok(value)),
            Self::Fail(why) => Some(Err(Failure::Provider(why))),
            Self::Fetch(_) => None,
        }
    }
}

impl Provider {
    /// The provider of `config`. Fetches nothing yet.
    pub fn new(config: Config, secret: String, public_url: &Url) -> anyhow::Result<Self> {
        Self::with_wall(config, secret, public_url, Box::new(crate::time::now_ms))
    }

    pub fn with_wall(
        config: Config,
        secret: String,
        public_url: &Url,
        wall: Wall,
    ) -> anyhow::Result<Self> {
        config.check().map_err(anyhow::Error::msg)?;
        anyhow::ensure!(!secret.is_empty(), "the OIDC client secret is empty");
        Ok(Self {
            issuer: config::issuer_url(&config.issuer).map_err(anyhow::Error::msg)?,
            redirect: config::redirect_uri(public_url),
            // Only someone with a shell on the host sets the issuer, and a
            // redirect would take the client secret elsewhere. A proxy from
            // the environment would read the secret sent to a loopback
            // issuer over http.
            http: Client::without_proxy(Reach::Any, 0)?,
            config,
            secret,
            cache: Arc::default(),
            discovering: Arc::default(),
            fetching_keys: Arc::default(),
            exchanges: Semaphore::new(EXCHANGES),
            logout_checks: Semaphore::new(LOGOUT_CHECKS),
            logout_queue: Semaphore::new(LOGOUT_QUEUE),
            logout_fetches: Semaphore::new(LOGOUT_FETCHES),
            wall: Arc::from(wall),
            logouts: std::sync::Mutex::default(),
        })
    }

    /// The redirect URI registered at the provider.
    pub fn redirect_uri(&self) -> &str {
        &self.redirect
    }

    /// Where to send the browser to sign in.
    pub async fn authorize_url(
        &self,
        state: &str,
        nonce: &str,
        challenge: &str,
    ) -> Result<String, Failure> {
        let mut url = self.endpoints().await?.authorize;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &self.redirect)
            .append_pair("scope", &self.config.scope())
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url.into())
    }

    /// Redeems `code` and checks the ID token and its e-mail.
    pub async fn sign_in(
        &self,
        code: &str,
        verifier: &str,
        nonce: &str,
    ) -> Result<Identity, Failure> {
        let _place = tokio::time::timeout(EXCHANGE_WAIT, self.exchanges.acquire())
            .await
            .map_err(|_elapsed| Failure::Busy)?
            .map_err(|_closed| Failure::Busy)?;
        let endpoints = self.endpoints().await?;
        let token = self.redeem(&endpoints, code, verifier).await?;
        let claims = self
            .signed(&endpoints, &token)
            .await
            .map_err(|unsigned| match unsigned {
                Unsigned::Failed(failure) => failure,
                Unsigned::KeysBehind => Failure::Token(NO_KID.to_owned()),
            })?;
        // One reading of the clock for the checks of the token and of the
        // logouts, so the two agree on what time it is.
        let now = (self.wall)();
        id_token::check(&claims, &self.expect(nonce, now)).map_err(Failure::Token)?;
        let sid = match claims.get("sid") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if id_token::fits(s) => Some(s.clone()),
            Some(_) => {
                return Err(Failure::Token(
                    "sid is not a string of 1 to 255 characters".to_owned(),
                ));
            }
        };
        let email = id_token::email(&claims, &self.config)?;
        let roles = if self.config.roles.is_empty() {
            None
        } else {
            let held = id_token::roles(&claims, &self.config)?;
            if self.config.level(&held).is_none() {
                return Err(Failure::Role);
            }
            Some(held)
        };
        let text = |name: &str| claims.get(name).and_then(serde_json::Value::as_str);
        let who = Identity {
            issuer: self.config.issuer.clone(),
            subject: text("sub").unwrap_or_default().to_owned(),
            email,
            sid,
            issued_at: claims
                .get("iat")
                .and_then(id_token::seconds)
                .unwrap_or_default(),
            roles,
        };
        if self.ended_at(&who, now) {
            return Err(Failure::Ended);
        }
        Ok(who)
    }

    /// Checks a logout token as section 2.6 of Back-Channel Logout 1.0
    /// says, and keeps it: a second one with its `jti` is refused, and the
    /// ID tokens it ends are refused for [`logout::ENDED_MS`]. The reason
    /// of a refusal is Davy's text. A caller whose sessions do not end
    /// hands it to [`Provider::forget`].
    pub async fn logout(&self, token: &str) -> Result<Logout, Refused> {
        let came = (self.wall)();
        logout::typ(token).map_err(Refused::Invalid)?;
        let later = |why: String| Refused::Later {
            why,
            retry_s: RETRY_S.unsigned_abs(),
        };
        let refused = |unsigned| match unsigned {
            Unsigned::Failed(Failure::Token(why)) => Refused::Invalid(why),
            Unsigned::Failed(other) => later(other.to_string()),
            Unsigned::KeysBehind => later(format!(
                "{NO_KID}, and the keys were fetched less than {RETRY_S} seconds ago"
            )),
        };
        let (alg, kid) = id_token::header(token).map_err(|failure| refused(failure.into()))?;
        let key = match self.cached_key(alg, kid.as_deref()).await {
            Some(key) => key,
            None => self.fetched_key(alg, kid.as_deref(), came).await?,
        }
        .map_err(refused)?;
        let claims = {
            let _slot = self.logout_slot().await?;
            id_token::decode(token, &key).map_err(|failure| refused(failure.into()))?
        };
        let now = (self.wall)();
        let said = logout::check(&claims, &self.expect("", now)).map_err(Refused::Invalid)?;
        self.memory().take(&said, now).map_err(Refused::Invalid)?;
        Ok(said)
    }

    /// The key `alg` and `kid` name in the keys fetched less than
    /// [`KEEP_MS`] ago, or `None` when Davy would have to fetch them.
    async fn cached_key(&self, alg: Algorithm, kid: Option<&str>) -> Option<Result<Key, Unsigned>> {
        let now = (self.wall)();
        let Cached::Use(keys) = self.cache.lock().await.keys.look(now, KEEP_MS, false) else {
            return None;
        };
        match keys::pick(&keys, kid, alg) {
            Pick::Unknown => None,
            picked => Some(Self::picked(picked, false)),
        }
    }

    /// The key through the provider's documents, in one of
    /// [`LOGOUT_FETCHES`] places, or `Later` when they are all taken.
    async fn fetched_key(
        &self,
        alg: Algorithm,
        kid: Option<&str>,
        came: i64,
    ) -> Result<Result<Key, Unsigned>, Refused> {
        let _place = self
            .logout_fetches
            .try_acquire()
            .map_err(|_full| Refused::Later {
                why: format!("{LOGOUT_FETCHES} logout tokens wait for the provider's documents"),
                retry_s: 1,
            })?;
        Ok(match self.endpoints().await {
            Ok(endpoints) => self.key(&endpoints, alg, kid, came).await,
            Err(failure) => Err(failure.into()),
        })
    }

    /// One of [`LOGOUT_CHECKS`] slots, after the logouts that waited
    /// before this one, or `Later` when [`LOGOUT_QUEUE`] wait already or
    /// none frees in [`LOGOUT_WAIT`].
    async fn logout_slot(&self) -> Result<tokio::sync::SemaphorePermit<'_>, Refused> {
        let busy = |why: String| Refused::Later { why, retry_s: 1 };
        let _waiting = self
            .logout_queue
            .try_acquire()
            .map_err(|_full| busy(format!("{LOGOUT_QUEUE} logout tokens wait to be checked")))?;
        let checking = || {
            busy(format!(
                "{LOGOUT_CHECKS} logout tokens were being checked for {} seconds",
                LOGOUT_WAIT.as_secs()
            ))
        };
        tokio::time::timeout(LOGOUT_WAIT, self.logout_checks.acquire())
            .await
            .map_err(|_late| checking())?
            .map_err(|_closed| checking())
    }

    /// Lets the `jti` of `logout`, whose sessions could not be ended, be
    /// sent again.
    pub fn forget(&self, logout: &Logout) {
        self.memory().forget(logout);
    }

    /// Whether a logout ended the session `who` comes from, so their ID
    /// token may not open one.
    pub fn ended(&self, who: &Identity) -> bool {
        self.ended_at(who, (self.wall)())
    }

    /// [`Provider::ended`] at `now`, in Unix milliseconds.
    fn ended_at(&self, who: &Identity, now: i64) -> bool {
        self.memory()
            .ended(&who.subject, who.sid.as_deref(), who.issued_at, now)
    }

    /// The logouts kept. A panic while they were held leaves them as they
    /// were between two statements of safe code, so they stay in use: a
    /// lock refused for good would refuse every sign-in after.
    fn memory(&self) -> std::sync::MutexGuard<'_, logout::Memory> {
        self.logouts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Fetches the discovery document and the keys, for `davy doctor`, and
    /// says how many keys Davy can use.
    pub async fn check(&self) -> Result<usize, Failure> {
        let endpoints = self.endpoints().await?;
        let keys = self.keys(&endpoints, false).await?;
        if keys.is_empty() {
            return Err(Failure::Provider(
                "the key set holds no RS256 or ES256 key Davy can use".to_owned(),
            ));
        }
        Ok(keys.len())
    }

    async fn endpoints(&self) -> Result<Endpoints, Failure> {
        // A provider down for a minute costs no sign-in: a failed refresh
        // keeps the old document.
        self.cached(
            &self.discovering,
            |c| &mut c.endpoints,
            KEEP_MS,
            true,
            || self.discover(),
        )
        .await
    }

    fn discover(&self) -> impl Future<Output = Result<Endpoints, String>> + Send + use<> {
        let request = self.request(Method::GET, &discovery::url(&self.config.issuer));
        let (name, issuer) = (self.config.issuer.clone(), self.issuer.clone());
        async move {
            let doc = fetch::json(request?, fetch::MAX_DOCUMENT, "the discovery document").await?;
            discovery::endpoints(&name, &issuer, &doc)
        }
    }

    fn request(&self, method: Method, url: &str) -> Result<reqwest::RequestBuilder, String> {
        self.http
            .request(method, url)
            .map_err(|e| format!("cannot reach the provider: {e}"))
    }

    /// The keys, fetched again when they are old, or when `unknown_kid` and
    /// the last fetch is older than [`RETRY_MS`].
    async fn keys(&self, endpoints: &Endpoints, unknown_kid: bool) -> Result<Arc<[Key]>, Failure> {
        let keep = if unknown_kid { 0 } else { KEEP_MS };
        let fetch = || self.fetch_keys(&endpoints.keys);
        self.cached(&self.fetching_keys, |c| &mut c.keys, keep, false, fetch)
            .await
    }

    fn fetch_keys(
        &self,
        url: &Url,
    ) -> impl Future<Output = Result<Arc<[Key]>, String>> + Send + use<> {
        let request = self.request(Method::GET, url.as_str());
        async move {
            let answer = fetch::send(request?, fetch::MAX_KEYS, "the key set").await?;
            if answer.status != 200 {
                return Err(format!("the key set answered {}", answer.status));
            }
            Ok(keys::parse(&answer.body)?.into())
        }
    }

    /// The document `which` picks from the cache, fetched by `fetch` when
    /// it is older than `keep` and the last try is older than
    /// [`RETRY_MS`]. One fetch of it runs at a time, with the cache
    /// unlocked. A request that finds one running waits for it and looks
    /// at the cache again, so it takes what the fetch got. The fetch runs
    /// as a task of its own and records its outcome even when the request
    /// that started it is dropped.
    async fn cached<T, F>(
        &self,
        one_at_a_time: &Arc<Mutex<()>>,
        which: fn(&mut Cache) -> &mut Fetched<T>,
        keep: i64,
        stale_ok: bool,
        fetch: impl FnOnce() -> F,
    ) -> Result<T, Failure>
    where
        T: Clone + Send + 'static,
        F: Future<Output = Result<T, String>> + Send + 'static,
    {
        let look = |f: &Fetched<T>, now| f.look(now, keep, stale_ok);
        if let Some(done) = look(which(&mut *self.cache.lock().await), (self.wall)()).done() {
            return done;
        }
        let fetching = one_at_a_time.clone().lock_owned().await;
        let now = (self.wall)();
        let stale = match look(which(&mut *self.cache.lock().await), now) {
            Cached::Fetch(stale) => stale,
            Cached::Use(value) => return Ok(value),
            Cached::Fail(why) => return Err(Failure::Provider(why)),
        };
        let (cache, wall, fetch) = (self.cache.clone(), self.wall.clone(), fetch());
        let task = tokio::spawn(async move {
            let got = fetch.await;
            let mut cache = cache.lock().await;
            let fetched = which(&mut cache);
            fetched.tried = Some(wall());
            match &got {
                Ok(value) => fetched.value = Some((value.clone(), now)),
                Err(why) => fetched.failure.clone_from(why),
            }
            drop((cache, fetching));
            got
        });
        let got = task
            .await
            .map_err(|e| Failure::Provider(format!("the fetch stopped: {e}")))?;
        got.or_else(|why| stale.filter(|_| stale_ok).ok_or(Failure::Provider(why)))
    }

    /// What a token must hold at `now`, in Unix milliseconds.
    fn expect<'a>(&'a self, nonce: &'a str, now: i64) -> id_token::Expect<'a> {
        id_token::Expect {
            issuer: &self.config.issuer,
            client_id: &self.config.client_id,
            nonce,
            now: now / 1000,
        }
    }

    /// The claims of `token` once its signature holds for the provider's
    /// key its header names.
    async fn signed(
        &self,
        endpoints: &Endpoints,
        token: &str,
    ) -> Result<serde_json::Map<String, serde_json::Value>, Unsigned> {
        let came = (self.wall)();
        let (alg, kid) = id_token::header(token)?;
        let key = self.key(endpoints, alg, kid.as_deref(), came).await?;
        Ok(id_token::decode(token, &key)?)
    }

    /// The provider's key `alg` and `kid` name, for a token that came at
    /// `came`. The keys are fetched again for a `kid` Davy does not know,
    /// at most once per [`RETRY_MS`].
    async fn key(
        &self,
        endpoints: &Endpoints,
        alg: Algorithm,
        kid: Option<&str>,
        came: i64,
    ) -> Result<Key, Unsigned> {
        let mut keys = self.keys(endpoints, false).await?;
        let mut behind = false;
        if matches!(keys::pick(&keys, kid, alg), Pick::Unknown) {
            keys = self.keys(endpoints, true).await?;
            let cache = self.cache.lock().await;
            behind = !cache
                .keys
                .value
                .as_ref()
                .is_some_and(|(cached, at)| Arc::ptr_eq(cached, &keys) && *at >= came);
        }
        Self::picked(keys::pick(&keys, kid, alg), behind)
    }

    /// What [`keys::pick`] found, as the key or why there is none.
    fn picked(pick: Pick<'_>, behind: bool) -> Result<Key, Unsigned> {
        match pick {
            Pick::Found(key) => Ok(key.clone()),
            Pick::Unknown if behind => Err(Unsigned::KeysBehind),
            Pick::Unknown => Err(Failure::Token(NO_KID.to_owned()).into()),
            Pick::Ambiguous => {
                Err(Failure::Token("it has no kid and several keys would fit".to_owned()).into())
            }
        }
    }
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;

#[path = "redeem.rs"]
mod redeem;
