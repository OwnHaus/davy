//! Notice pages, read on request: one LRU for the server of at most
//! [`ENTRIES`] pages and [`BYTES`] bytes, keyed by the notice, the page's
//! `version` and where a maintenance stands in its window, so a monitor
//! going up or down does not empty it. At most [`READS`] misses read at
//! once, and the requests for an entry being read wait for that read.

use super::{Body, Served, StatusCache, Window, lock};
use crate::status::{html, view};
use anyhow::Result;
use rusqlite::Connection;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::{OnceCell, Semaphore};

/// Notice pages kept.
const ENTRIES: usize = 64;
/// Bytes of notice pages kept, with their gzip copies.
const BYTES: usize = 16 << 20;
/// Misses read at once for the server.
const READS: usize = 4;

/// Page, notice, the page's `version`, and the maintenance's phase.
type Key = (i64, i64, i64, u8);

/// A read that is running, which the requests for its entry wait for.
type Flight = Arc<OnceCell<Option<Arc<Body>>>>;

/// Why a notice page was not served.
#[derive(Debug)]
pub enum Miss {
    /// [`READS`] misses are being read: answer 503 with `Retry-After`.
    Busy,
    Failed(String),
}

pub struct Notices {
    db: Mutex<Connection>,
    permits: Semaphore,
    flights: Mutex<HashMap<Key, Flight>>,
    kept: Mutex<Lru>,
    reads: AtomicU64,
}

#[derive(Default)]
struct Lru {
    /// Oldest use first.
    entries: VecDeque<(Key, Arc<Body>)>,
    bytes: usize,
}

impl Lru {
    fn get(&mut self, key: &Key) -> Option<Arc<Body>> {
        let at = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(at)?;
        let body = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        Some(body)
    }

    fn put(&mut self, key: Key, body: Arc<Body>) {
        if body.bytes() > BYTES || self.entries.iter().any(|(k, _)| *k == key) {
            return;
        }
        self.bytes += body.bytes();
        self.entries.push_back((key, body));
        while self.entries.len() > ENTRIES || self.bytes > BYTES {
            let Some((_, gone)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= gone.bytes();
        }
    }
}

/// Where a maintenance stands at `now`: before, in or after its window.
/// An incident's page does not move with the clock.
fn phase(window: Window, now: i64) -> u8 {
    match window {
        Some((_, Some(end))) if end <= now => 2,
        Some((start, _)) if start <= now => 1,
        _ => 0,
    }
}

impl Notices {
    pub fn new(db: Connection) -> Self {
        Self {
            db: Mutex::new(db),
            permits: Semaphore::new(READS),
            flights: Mutex::default(),
            kept: Mutex::default(),
            reads: AtomicU64::new(0),
        }
    }

    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// The flight of `key`, joined or started.
    fn flight(&self, key: Key) -> Flight {
        Arc::clone(lock(&self.flights).entry(key).or_default())
    }

    /// Ends the flight of `key`, keeping what it read.
    fn land(&self, key: Key, flight: &Flight) {
        let mut flights = lock(&self.flights);
        if flights.get(&key).is_some_and(|f| Arc::ptr_eq(f, flight)) {
            flights.remove(&key);
        }
        drop(flights);
        if let Some(Some(body)) = flight.get() {
            lock(&self.kept).put(key, Arc::clone(body));
        }
    }
}

impl StatusCache {
    /// The page of published notice `id` of `page`, `None` when the page
    /// has no such notice, which costs no read for an id it never had.
    pub async fn notice(
        self: &Arc<Self>,
        page: &Arc<Served>,
        id: i64,
    ) -> Result<Option<Arc<Body>>, Miss> {
        let Some(&window) = page.notices.get(&id) else {
            return Ok(None);
        };
        let now = (self.clock)();
        let key = (page.id, id, page.version, phase(window, now));
        if let Some(body) = lock(&self.notices.kept).get(&key) {
            return Ok(Some(body));
        }
        let flight = self.notices.flight(key);
        let read = flight
            .get_or_try_init(|| async {
                let Ok(_permit) = self.notices.permits.try_acquire() else {
                    return Err(Miss::Busy);
                };
                let me = Arc::clone(self);
                let page = Arc::clone(page);
                tokio::task::spawn_blocking(move || me.read_notice(&page, id, now))
                    .await
                    .map_err(|e| Miss::Failed(e.to_string()))?
                    .map_err(|e| Miss::Failed(format!("{e:#}")))
            })
            .await
            .cloned();
        self.notices.land(key, &flight);
        read
    }

    /// Reads and renders notice `id` of `page` at `now`.
    fn read_notice(&self, page: &Served, id: i64, now: i64) -> Result<Option<Arc<Body>>> {
        let db = lock(&self.notices.db);
        self.notices.reads.fetch_add(1, Ordering::Relaxed);
        let Some(notice) = view::notice(&db, page.id, id, now)? else {
            return Ok(None);
        };
        drop(db);
        let html = html::notice_page(&page.view, &notice, &page.base)?;
        Ok(Some(Arc::new(Body::new(html.into_bytes())?)))
    }

    /// Holds the connection notice pages read through, so a test can keep
    /// misses waiting without a wait of its own.
    #[cfg(test)]
    pub fn hold_notice_reads(&self) -> std::sync::MutexGuard<'_, Connection> {
        lock(&self.notices.db)
    }

    /// The misses being read now.
    #[cfg(test)]
    pub fn reading(&self) -> usize {
        READS - self.notices.permits.available_permits()
    }
}
