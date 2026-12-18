//! Notice pages, read on request: one LRU for the server of at most
//! [`ENTRIES`] pages and [`BYTES`] bytes, keyed by what a notice page
//! shows: the notice and when it was last published, what it shows of
//! its page, and where a maintenance stands in its window. A monitor
//! going up or down, a draft or a discard does not empty it; a publish
//! makes its notice's page a miss. At most [`READS`] misses read at
//! once, and the requests for an entry being read wait for that read.
//! A read owns its permit and its landing, so a request that goes away
//! neither frees the permit early nor throws the read away.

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
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// Notice pages kept.
const ENTRIES: usize = 64;
/// Bytes of notice pages kept, with their gzip copies.
const BYTES: usize = 16 << 20;
/// Misses read at once for the server.
const READS: usize = 4;

/// Page, notice, when the notice was last published, the hash of what
/// it shows of its page, and the maintenance's phase.
type Key = (i64, i64, i64, u64, u8);

/// What a read gives: the page, `None` when the notice is gone, or why
/// it failed.
type Read = Result<Option<Arc<Body>>, String>;

/// A read that is running, which the requests for its entry wait for.
type Flight = watch::Receiver<Option<Read>>;
type Sender = watch::Sender<Option<Read>>;

/// Why a notice page was not served.
#[derive(Debug)]
pub enum Miss {
    /// [`READS`] misses are being read: answer 503 with `Retry-After`.
    Busy,
    Failed(String),
}

pub struct Notices {
    db: Mutex<Connection>,
    permits: Arc<Semaphore>,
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

/// What a request does about a notice page that is not kept.
enum Join {
    Kept(Arc<Body>),
    Wait(Flight),
    Start(Flight, OwnedSemaphorePermit, Sender),
}

impl Notices {
    pub fn new(db: Connection) -> Self {
        Self {
            db: Mutex::new(db),
            permits: Arc::new(Semaphore::new(READS)),
            flights: Mutex::default(),
            kept: Mutex::default(),
            reads: AtomicU64::new(0),
        }
    }

    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// The entry of `key`, its flight joined, or a new flight with its
    /// permit, `None` when every permit is taken. The LRU is read again
    /// under the lock of the flights, as a read keeps its page before it
    /// leaves them, so a finished read is never read twice.
    fn join(&self, key: Key) -> Option<Join> {
        let mut flights = lock(&self.flights);
        if let Some(body) = lock(&self.kept).get(&key) {
            return Some(Join::Kept(body));
        }
        // A flight whose read ended without landing, by a panic, is
        // left behind closed, and a new read takes its place.
        if let Some(flight) = flights.get(&key)
            && flight.has_changed().is_ok()
        {
            return Some(Join::Wait(flight.clone()));
        }
        let permit = Arc::clone(&self.permits).try_acquire_owned().ok()?;
        let (tx, rx) = watch::channel(None);
        flights.insert(key, rx.clone());
        Some(Join::Start(rx, permit, tx))
    }

    /// Ends the flight of `key` with `read`: frees the permit, keeps the
    /// page, leaves the flights and only then wakes the waiters, so a
    /// request that finds the page, kept or sent, finds the permit free.
    /// The flight stays open until the page is kept, so a request for
    /// `key` in between waits for it instead of reading it again.
    fn land(&self, key: Key, read: Read, permit: OwnedSemaphorePermit, tx: &Sender) {
        drop(permit);
        if let Ok(Some(body)) = &read {
            lock(&self.kept).put(key, Arc::clone(body));
        }
        let mine = tx.subscribe();
        let mut flights = lock(&self.flights);
        if flights.get(&key).is_some_and(|f| f.same_channel(&mine)) {
            flights.remove(&key);
        }
        drop(flights);
        tx.send_replace(Some(read));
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
        let Some(&(window, published)) = page.notices.get(&id) else {
            return Ok(None);
        };
        let now = (self.clock)();
        let key = (page.id, id, published, page.shown, phase(window, now));
        if let Some(body) = lock(&self.notices.kept).get(&key) {
            return Ok(Some(body));
        }
        let mut flight = match self.notices.join(key) {
            None => return Err(Miss::Busy),
            Some(Join::Kept(body)) => return Ok(Some(body)),
            Some(Join::Wait(flight)) => flight,
            Some(Join::Start(flight, permit, tx)) => {
                let me = Arc::clone(self);
                let page = Arc::clone(page);
                // Not awaited: the read runs to its end and lands even
                // when the request that started it goes away.
                drop(tokio::task::spawn_blocking(move || {
                    let read = me.read_notice(&page, id, now).map_err(|e| format!("{e:#}"));
                    me.notices.land(key, read, permit, &tx);
                }));
                flight
            }
        };
        let read = flight
            .wait_for(Option::is_some)
            .await
            .map_err(|e| Miss::Failed(format!("the read of the notice stopped: {e}")))?
            .clone();
        read.unwrap_or_else(|| Err("the read of the notice stopped".to_owned()))
            .map_err(Miss::Failed)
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
