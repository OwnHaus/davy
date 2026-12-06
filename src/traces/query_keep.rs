//! What a trace lookup keeps of a trace, whatever its size: the spans
//! that started first and the slowest, a bounded number of each, and how
//! many spans there were.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashSet},
};

/// The spans a lookup answers with, by start.
pub(super) const EARLY: usize = 500;
/// The slowest kept beside them: the slowest 20 of the rest are among the
/// slowest 520 of all, whichever 500 started first.
pub(super) const SLOW: usize = EARLY + 20;

/// The first [`EARLY`] spans by start and the [`SLOW`] slowest offered,
/// each as a `T`: a document address while a hot index is read, a span
/// once it is.
pub(super) struct Keeper<T> {
    /// By start, then the order offered.
    early: BTreeMap<(i64, u64), (u64, T)>,
    /// By duration, the latest start first among equals, so the first
    /// entry is the one to drop.
    slow: BTreeMap<(u64, Reverse<(i64, u64)>), T>,
    offered: u64,
    total: u64,
}

impl<T: Clone> Default for Keeper<T> {
    fn default() -> Self {
        Self {
            early: BTreeMap::new(),
            slow: BTreeMap::new(),
            offered: 0,
            total: 0,
        }
    }
}

impl<T: Clone> Keeper<T> {
    /// Counts a span that started at `start` and took `duration`, and
    /// keeps it if it is among the first or the slowest.
    pub(super) fn push(&mut self, start: i64, duration: u64, value: T) {
        self.total += 1;
        self.offer(start, duration, value);
    }

    /// Keeps a span already counted, if it is among the first or the
    /// slowest.
    fn offer(&mut self, start: i64, duration: u64, value: T) {
        let seq = self.offered;
        self.offered += 1;
        let key = (start, seq);
        if self.early.len() < EARLY || self.early.last_key_value().is_some_and(|(l, _)| key < *l) {
            self.early.insert(key, (duration, value.clone()));
            if self.early.len() > EARLY {
                self.early.pop_last();
            }
        }
        let key = (duration, Reverse(key));
        if self.slow.len() < SLOW || self.slow.first_key_value().is_some_and(|(f, _)| key > *f) {
            self.slow.insert(key, value);
            if self.slow.len() > SLOW {
                self.slow.pop_first();
            }
        }
    }

    /// How many spans were counted.
    pub(super) fn total(&self) -> u64 {
        self.total
    }

    /// Takes in what `other` kept and counted.
    pub(super) fn merge(&mut self, other: Self) {
        self.total += other.total;
        for (start, duration, value) in other.items() {
            self.offer(start, duration, value);
        }
    }

    /// Takes in spans another reader counted, `total` of them, of which it
    /// kept `items`.
    pub(super) fn merge_items(&mut self, total: u64, items: Vec<(i64, u64, T)>) {
        self.total += total;
        for (start, duration, value) in items {
            self.offer(start, duration, value);
        }
    }

    /// Every span kept, once each, with its start and duration.
    pub(super) fn items(self) -> Vec<(i64, u64, T)> {
        self.marked()
            .into_iter()
            .map(|(start, duration, v, _)| (start, duration, v))
            .collect()
    }

    /// As [`Keeper::items`], each with whether it is among the first.
    pub(super) fn marked(self) -> Vec<(i64, u64, T, bool)> {
        let early: HashSet<u64> = self.early.keys().map(|(_, seq)| *seq).collect();
        let mut out: Vec<_> = self
            .early
            .into_iter()
            .map(|((start, _), (duration, v))| (start, duration, v, true))
            .collect();
        for ((duration, Reverse((start, seq))), v) in self.slow {
            if !early.contains(&seq) {
                out.push((start, duration, v, false));
            }
        }
        out
    }

    /// Applies `f` to every span kept as one of the slowest. The first
    /// keep a copy of their own, which [`Keeper::items`] and
    /// [`Keeper::split`] answer, and a span not among the first never
    /// becomes one: it has [`EARLY`] spans before it, which a merge offers
    /// first.
    pub(super) fn lean(&mut self, f: impl Fn(&mut T)) {
        self.slow.values_mut().for_each(f);
    }

    /// The first spans by start, and the slowest `rest` of the others,
    /// slowest first.
    pub(super) fn split(self, rest: usize) -> (Vec<T>, Vec<T>) {
        let early: HashSet<u64> = self.early.keys().map(|(_, seq)| *seq).collect();
        let first = self.early.into_values().map(|(_, v)| v).collect();
        let slowest = self
            .slow
            .into_iter()
            .rev()
            .filter(|((_, Reverse((_, seq))), _)| !early.contains(seq))
            .take(rest)
            .map(|(_, v)| v)
            .collect();
        (first, slowest)
    }
}

#[cfg(test)]
#[path = "query_keep_tests.rs"]
mod tests;
