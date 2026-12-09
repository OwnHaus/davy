//! What `davy serve` keeps of each status page: the page, the JSON and
//! the feed, rendered once per change, each with a gzip copy and the
//! `ETag` of both, so a request reads memory and nothing else. One task
//! reads a fingerprint of every page each second and rebuilds the pages
//! whose fingerprint changed, and computes every view again each minute.
//! Notice pages are read on request into a small LRU.

mod book;
mod notices;

pub use book::STALE_MS;
pub use notices::Miss;

use super::{atom, html, json, json::Base, view::View};
use anyhow::Result;
use axum::body::Bytes;
use flate2::{Compression, write::GzEncoder};
use rusqlite::Connection;
use std::{
    collections::HashMap,
    io::Write as _,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use url::Url;

/// How often the task reads the fingerprint.
const EVERY: Duration = Duration::from_secs(1);
/// Fingerprint reads between two passes that compute every view again.
const MINUTE: u32 = 60;
/// The least time between two warnings of the cache.
const WARN_EVERY_MS: u64 = 60_000;

/// One body as it is served: the plain bytes and their gzip copy, each
/// with its strong `ETag`, 16 hex characters of the plain bytes' blake3,
/// `-gz` added for the copy. The copy uses gzip's fast level: every
/// rebuild packs all bodies again, and the size budgets hold at that level.
#[derive(Clone, Debug)]
pub struct Body {
    pub plain: Bytes,
    pub gzip: Bytes,
    pub etag: String,
    pub etag_gz: String,
}

impl Body {
    pub fn new(plain: Vec<u8>) -> Result<Self> {
        let mut gz = GzEncoder::new(Vec::with_capacity(plain.len() / 4), Compression::fast());
        gz.write_all(&plain)?;
        let gzip = gz.finish()?;
        let hex = blake3::hash(&plain).to_hex();
        let tag = &hex.as_str()[..16];
        Ok(Self {
            etag: format!("\"{tag}\""),
            etag_gz: format!("\"{tag}-gz\""),
            plain: Bytes::from(plain),
            gzip: Bytes::from(gzip),
        })
    }

    /// The bytes the body holds.
    pub fn bytes(&self) -> usize {
        self.plain.len() + self.gzip.len() + self.etag.len() + self.etag_gz.len()
    }
}

/// A page's three bodies, rendered from one view.
#[derive(Clone, Debug)]
pub struct Rendered {
    pub html: Body,
    pub json: Body,
    pub feed: Body,
}

impl Rendered {
    /// The bodies of view `v` with links under `base`.
    pub fn build(v: &View, base: &Base) -> Result<Self> {
        Ok(Self {
            html: Body::new(html::page(v, base)?.into_bytes())?,
            json: Body::new(json::render(v, base)?.into_bytes())?,
            feed: Body::new(atom::feed(v, base)?.into_bytes())?,
        })
    }

    /// The bytes the three bodies hold.
    pub fn bytes(&self) -> usize {
        self.html.bytes() + self.json.bytes() + self.feed.bytes()
    }
}

/// A maintenance's window, from its start to its end, which moves its
/// state by the clock. An incident has none.
type Window = Option<(i64, Option<i64>)>;

/// A published notice as its page reads it: its window while it is
/// maintenance, and when its newest update was published, which every
/// publish of the notice moves up and nothing else moves.
type Published = (Window, i64);

/// What a request reads of one page: its three bodies, and what its
/// notice pages are rendered from.
pub struct Served {
    pub id: i64,
    /// The page's `version` when this was read.
    pub version: i64,
    /// A hash of what a notice page shows of its page: the title, the
    /// URL, and the ids and names of the components, which a removal by
    /// cascade changes without a `version` bump.
    shown: u64,
    pub rendered: Arc<Rendered>,
    /// What the bodies were rendered from.
    pub view: Arc<View>,
    base: Arc<Base>,
    /// The page's published notices, the newest [`super::MAX_NOTICES`],
    /// so an id that is not here answers 404 without a read.
    notices: HashMap<i64, Published>,
}

/// One page's place in the cache. A rebuild swaps what it serves, and a
/// request holds the lock only to clone the `Arc`. It is empty while the
/// page has not been built, or its rebuilds have failed for longer than
/// [`book::STALE_MS`], and its routes then answer 503.
#[derive(Default)]
struct Slot(RwLock<Option<Arc<Served>>>);

impl Slot {
    fn get(&self) -> Option<Arc<Served>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(Arc::clone)
    }

    fn set(&self, served: Option<Arc<Served>>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = served;
    }
}

/// The pages by slug, and by host for those served on a host of their own.
#[derive(Default)]
struct Index {
    slugs: HashMap<String, Arc<Slot>>,
    hosts: HashMap<String, Arc<Slot>>,
}

/// The time in milliseconds, a parameter so tests set it.
pub type Clock = Box<dyn Fn() -> i64 + Send + Sync>;

/// Every status page `davy serve` answers, as the public sees it.
pub struct StatusCache {
    public: Url,
    clock: Clock,
    index: RwLock<Arc<Index>>,
    book: Mutex<book::Book>,
    notices: notices::Notices,
    /// When the cache last warned, by its clock.
    warned_at: AtomicI64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl StatusCache {
    /// An empty cache whose rebuilds read `db` and whose notice pages
    /// read `notices`, linking pages without a host under `public`.
    /// Nothing is served until the first [`StatusCache::refresh`].
    pub fn new(db: Connection, notices: Connection, public: Url, clock: Clock) -> Arc<Self> {
        Arc::new(Self {
            public,
            clock,
            index: RwLock::default(),
            book: Mutex::new(book::Book::new(db)),
            notices: notices::Notices::new(notices),
            warned_at: AtomicI64::new(i64::MIN),
        })
    }

    /// Reads the fingerprint once and rebuilds each page whose
    /// fingerprint changed, and returns when they are rebuilt.
    pub async fn refresh(self: &Arc<Self>) -> Result<()> {
        self.pass(false).await
    }

    /// [`StatusCache::refresh`], and computes every other page's view
    /// again too, which moves maintenance across its window and today's
    /// bar. A page is rendered again only when its view changed.
    pub async fn minute(self: &Arc<Self>) -> Result<()> {
        self.pass(true).await
    }

    async fn pass(self: &Arc<Self>, minute: bool) -> Result<()> {
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || me.pass_now(minute)).await?
    }

    fn pass_now(&self, minute: bool) -> Result<()> {
        let mut book = lock(&self.book);
        let now = (self.clock)();
        let (index, result) = book.pass(&self.public, now, minute);
        if let Some(index) = index {
            *self.index.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(index);
        }
        result
    }

    fn index(&self) -> Arc<Index> {
        Arc::clone(&self.index.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// The page served at the root of `host`, a lowercase host name:
    /// `None` when no page names it, `Some(None)` when its page is not
    /// served now.
    pub fn on_host(&self, host: &str) -> Option<Option<Arc<Served>>> {
        self.index().hosts.get(host).map(|s| s.get())
    }

    /// The page served at `/status/{slug}`, as [`StatusCache::on_host`].
    pub fn on_slug(&self, slug: &str) -> Option<Option<Arc<Served>>> {
        self.index().slugs.get(slug).map(|s| s.get())
    }

    /// Warns of `message` to stderr and Davy's own log, at most once a
    /// minute by the cache's clock, so a failure that lasts does not
    /// write a line each second or each request. Gives whether it warned.
    pub fn warn(&self, message: std::fmt::Arguments<'_>) -> bool {
        let now = (self.clock)();
        let last = self.warned_at.load(Ordering::Relaxed);
        if last != i64::MIN && now.abs_diff(last) < WARN_EVERY_MS {
            return false;
        }
        if self
            .warned_at
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        crate::self_report::warn("status pages", message);
        true
    }

    /// The database reads notice pages made, for the tests that assert a
    /// request made none.
    pub fn reads(&self) -> u64 {
        self.notices.reads()
    }

    /// The check rows the folds of the rebuilds read, for the tests that
    /// bound a rebuild's work.
    pub fn check_rows(&self) -> u64 {
        lock(&self.book).check_rows()
    }
}

/// The task of `davy serve` that keeps `cache`: a fingerprint read each
/// second and every view each minute, after the first pass, which
/// `davy serve` makes with [`StatusCache::minute`] before it is ready.
pub async fn run(cache: Arc<StatusCache>) {
    let mut ticks = tokio::time::interval(EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut n = 1;
    loop {
        ticks.tick().await;
        let pass = if n == 0 {
            cache.minute().await
        } else {
            cache.refresh().await
        };
        if let Err(e) = pass {
            cache.warn(format_args!("not rebuilt: {e:#}"));
        }
        n = (n + 1) % MINUTE;
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
