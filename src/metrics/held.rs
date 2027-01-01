//! What the writer's open minutes are rows of: each series and set of
//! bounds an accumulator holds, under an id of the writer's own that no
//! segment gives. A row finds its segment's dense ids only when it is
//! written, so an accumulator never holds the id of a segment that was
//! dropped, ended or closed while its minute was open. See "Writer and
//! memory" under "Metrics" in docs/design.md.

use super::{Bounds, HashKey, Point, SeriesKey, point::key_heap, store::Segment};
use anyhow::{Context as _, Result};
use std::collections::HashMap;

/// What the writer holds of one series or set of bounds.
enum What {
    Series {
        hash: u128,
        project: i64,
        key: SeriesKey,
        noisy: bool,
    },
    Bounds(Bounds),
}

struct Entry {
    what: What,
    /// The accumulators that hold it.
    rows: usize,
}

/// The series and bounds of the open minutes, by the writer's ids from
/// 1. Id 0 is no bounds.
#[derive(Default)]
pub struct Held {
    series: HashMap<u128, u64>,
    bounds: HashMap<u128, Vec<u64>>,
    of: HashMap<u64, Entry>,
    last: u64,
}

/// What an entry costs besides what its key or bounds hold: the entry,
/// its slot in [`Held::of`] and its slot in the map of its hash.
const ENTRY: usize = 2 * size_of::<(u64, Entry)>() + 2 * size_of::<(u128, Vec<u64>)>();

impl Held {
    /// The writer's id of `point`'s series under `key`, `noisy` marking
    /// it, and the bytes a new entry costs.
    pub fn series(&mut self, point: &Point, key: &HashKey, noisy: bool) -> (u64, usize) {
        let hash = point.series.id(point.project_id, key);
        if let Some(&id) = self.series.get(&hash) {
            if let Some(Entry {
                what: What::Series { noisy: was, .. },
                ..
            }) = self.of.get_mut(&id)
            {
                *was |= noisy;
            }
            return (id, 0);
        }
        let id = self.new_id();
        let bytes = ENTRY + key_heap(&point.series);
        self.series.insert(hash, id);
        let what = What::Series {
            hash,
            project: point.project_id,
            key: point.series.clone(),
            noisy,
        };
        self.of.insert(id, Entry { what, rows: 0 });
        (id, bytes)
    }

    /// The writer's id of `bounds`, compared whole on a hit of its hash,
    /// and the bytes a new entry costs.
    pub fn bounds(&mut self, bounds: &Bounds) -> (u64, usize) {
        let ids = self.bounds.get(&bounds.id()).map_or(&[][..], Vec::as_slice);
        let same = ids.iter().copied().find(|id| {
            matches!(self.of.get(id), Some(Entry { what: What::Bounds(b), .. }) if b == bounds)
        });
        if let Some(id) = same {
            return (id, 0);
        }
        let id = self.new_id();
        let bytes = ENTRY + size_of_val(bounds.bounds());
        self.bounds.entry(bounds.id()).or_default().push(id);
        let what = What::Bounds(bounds.clone());
        self.of.insert(id, Entry { what, rows: 0 });
        (id, bytes)
    }

    fn new_id(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// One more accumulator holds `id`.
    pub fn hold(&mut self, id: u64) {
        if let Some(e) = self.of.get_mut(&id) {
            e.rows += 1;
        }
    }

    /// One accumulator less holds `id`; the bytes freed when it was the
    /// last.
    pub fn release(&mut self, id: u64) -> usize {
        let Some(e) = self.of.get_mut(&id) else {
            return 0;
        };
        e.rows = e.rows.saturating_sub(1);
        if e.rows > 0 {
            return 0;
        }
        let Some(e) = self.of.remove(&id) else {
            return 0;
        };
        match e.what {
            What::Series { hash, key, .. } => {
                self.series.remove(&hash);
                ENTRY + key_heap(&key)
            }
            What::Bounds(b) => {
                if let Some(ids) = self.bounds.get_mut(&b.id()) {
                    ids.retain(|i| *i != id);
                    if ids.is_empty() {
                        self.bounds.remove(&b.id());
                    }
                }
                ENTRY + size_of_val(b.bounds())
            }
        }
    }

    /// The project of the writer's series `id`.
    pub fn project(&self, id: u64) -> Option<i64> {
        match self.of.get(&id)?.what {
            What::Series { project, .. } => Some(project),
            What::Bounds(_) => None,
        }
    }

    /// The dense ids in `segment` of the writer's series `series` and
    /// bounds `bounds`, with their documents written when they are new
    /// there.
    pub fn ids(&self, segment: &mut Segment, series: u64, bounds: u64) -> Result<(u64, u64)> {
        let Some(Entry {
            what:
                What::Series {
                    hash,
                    project,
                    key,
                    noisy,
                },
            ..
        }) = self.of.get(&series)
        else {
            anyhow::bail!("the writer holds no series {series}");
        };
        let dense = segment.series_id(*hash, *project, key, *noisy)?;
        if bounds == 0 {
            return Ok((dense, 0));
        }
        let b = match self.of.get(&bounds) {
            Some(Entry {
                what: What::Bounds(b),
                ..
            }) => b,
            _ => None.with_context(|| format!("the writer holds no bounds {bounds}"))?,
        };
        Ok((dense, segment.bounds_id(b)?))
    }

    /// The entries held, for the tests.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.of.len()
    }
}
