//! The HTTP layer's key map: from a keyed hash of an OTLP point's raw
//! attributes, as received, to its series key, so a point whose
//! attributes were seen costs one hash of their bytes and not the
//! dropping, renaming and masking of "Series". See "The cost of a key"
//! under "Metrics" in docs/design.md.

use super::{
    Invalid, SeriesKey,
    cumulative::{resize, shrink},
    series::HashKey,
};
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap},
    sync::{Mutex, PoisonError},
};

/// The bytes one project's entries may hold.
pub const PROJECT: usize = 4 << 20;
/// The bytes the entries of all projects may hold.
pub const TOTAL: usize = 16 << 20;

/// Raw attributes to series keys and the digest of the attributes in
/// their canonical order, which a stream's identity hashes, bounded by bytes per project and in
/// all. Past either bound the entry seen least recently goes, of the
/// project that holds the most, and a point whose entry is gone pays for
/// its key again.
pub struct KeyMap {
    key: HashKey,
    project: usize,
    total: usize,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    projects: HashMap<i64, Project>,
    bytes: usize,
    /// A count that orders the uses of every entry.
    tick: u64,
    /// The projects by their bytes, the lowest id first of equals: the
    /// last is the one that loses an entry past the bound of all.
    sizes: BTreeSet<(usize, Reverse<i64>)>,
}

#[derive(Default)]
struct Project {
    entries: HashMap<u128, Entry>,
    /// The entries by their last use, oldest first.
    order: BTreeSet<(u64, u128)>,
    bytes: usize,
}

struct Entry {
    series: SeriesKey,
    digest: u128,
    tick: u64,
    bytes: usize,
}

impl KeyMap {
    pub fn new(key: HashKey) -> Self {
        Self::with_limits(key, PROJECT, TOTAL)
    }

    /// A map with its own bounds, for tests.
    pub fn with_limits(key: HashKey, project: usize, total: usize) -> Self {
        Self {
            key,
            project,
            total,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// The series key and the digest of the raw attributes `raw` in
    /// `project`: the ones held, else what `make` gives, held when it
    /// gives a key. `make` runs outside the map's lock.
    pub fn series(
        &self,
        project: i64,
        raw: &[u8],
        make: impl FnOnce() -> Result<(SeriesKey, u128), Invalid>,
    ) -> Result<(SeriesKey, u128), Invalid> {
        let id = self.key.hash(raw);
        if let Some(found) = self.lock().find(project, id) {
            return Ok(found);
        }
        let (series, digest) = make()?;
        let bytes = weight(&series);
        let mut inner = self.lock();
        inner.put(project, id, series.clone(), digest, bytes);
        inner.bound(project, self.project, self.total);
        Ok((series, digest))
    }

    /// The bytes held, by all projects.
    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// The bytes and the entries `project` holds.
    pub fn held(&self, project: i64) -> (usize, usize) {
        self.lock()
            .projects
            .get(&project)
            .map_or((0, 0), |p| (p.bytes, p.entries.len()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Inner {
    fn find(&mut self, project: i64, id: u128) -> Option<(SeriesKey, u128)> {
        self.tick += 1;
        let tick = self.tick;
        let p = self.projects.get_mut(&project)?;
        let entry = p.entries.get_mut(&id)?;
        p.order.remove(&(entry.tick, id));
        entry.tick = tick;
        p.order.insert((tick, id));
        Some((entry.series.clone(), entry.digest))
    }

    fn put(&mut self, project: i64, id: u128, series: SeriesKey, digest: u128, bytes: usize) {
        self.tick += 1;
        let tick = self.tick;
        let p = self.projects.entry(project).or_default();
        let before = p.bytes;
        let entry = Entry {
            series,
            digest,
            tick,
            bytes,
        };
        if let Some(old) = p.entries.insert(id, entry) {
            // Two requests made the same key at once: the later one stays.
            p.order.remove(&(old.tick, id));
            p.bytes -= old.bytes;
            self.bytes -= old.bytes;
        }
        p.order.insert((tick, id));
        p.bytes += bytes;
        self.bytes += bytes;
        let after = p.bytes;
        resize(&mut self.sizes, project, before, after);
    }

    /// Drops the oldest entries of `project` past its bound, then of the
    /// project that holds the most past the bound of all.
    fn bound(&mut self, project: i64, per_project: usize, total: usize) {
        while self
            .projects
            .get(&project)
            .is_some_and(|p| p.bytes > per_project)
        {
            if !self.drop_oldest(project) {
                return;
            }
        }
        while self.bytes > total {
            let Some(&(_, Reverse(largest))) = self.sizes.last() else {
                return;
            };
            if !self.drop_oldest(largest) {
                return;
            }
        }
    }

    /// Drops the entry of `project` used least recently. A project left
    /// without entries goes whole, and its table shrinks as it empties.
    /// False when the project had no entry to drop.
    fn drop_oldest(&mut self, project: i64) -> bool {
        let Some(p) = self.projects.get_mut(&project) else {
            return false;
        };
        let before = p.bytes;
        let Some((_, id)) = p.order.pop_first() else {
            return false;
        };
        if let Some(entry) = p.entries.remove(&id) {
            p.bytes -= entry.bytes;
            self.bytes -= entry.bytes;
        }
        shrink(&mut p.entries);
        let after = p.bytes;
        if p.entries.is_empty() {
            self.projects.remove(&project);
        }
        resize(&mut self.sizes, project, before, after);
        true
    }
}

/// What an entry holds: its slot in the map and the order, twice as a
/// growing table may, and the heap of its key.
fn weight(series: &SeriesKey) -> usize {
    let slots = 2 * (size_of::<(u128, Entry)>() + size_of::<(u64, u128)>());
    let attrs = series.attrs().as_slice();
    let texts: usize = attrs
        .iter()
        .map(|(k, v)| {
            k.len()
                + match v {
                    super::AttrValue::Str(s) => s.len(),
                    _ => 0,
                }
        })
        .sum();
    slots + series.name().len() + series.unit().len() + size_of_val(attrs) + texts
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
