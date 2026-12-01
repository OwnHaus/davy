//! The values a grouped count keeps, at most a cap of them, with counts
//! that stay exact below the cap and become bounds past it.
//!
//! Past the cap the half with the fewest logs is dropped, and a value that
//! comes back starts at the highest count dropped, the floor, as the
//! Space-Saving algorithm does. A value absent from the tally gains no
//! logs while absent, as its next log brings it back, so its logs before
//! it came back are at most the floor it came back at: each count lies
//! between the logs seen since and that plus the floor. See "Aggregations
//! over logs" in docs/design.md.

use std::{collections::HashMap, hash::Hash};

/// A value as a tally keeps it: a number for a level, project or pattern,
/// text for a service or an attribute.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    Num(u64),
    Text(Box<str>),
}

/// The logs of one value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Entry {
    /// Logs seen with the value since it last came in.
    seen: u64,
    /// The floor when it came in: at most this many logs before that.
    before: u64,
    /// Logs seen per bucket, empty unless the tally keeps buckets.
    buckets: Vec<u64>,
}

impl Entry {
    fn upper(&self) -> u64 {
        self.seen.saturating_add(self.before)
    }
}

/// Entries of one kind of key, numbers or text.
struct Map<K> {
    entries: HashMap<K, Entry>,
}

impl<K: Hash + Eq> Map<K> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Keeps the entries whose upper count is above `cut`, and returns the
    /// highest upper count of those dropped.
    fn drop_to(&mut self, cut: u64) -> u64 {
        let mut dropped = 0;
        self.entries.retain(|_, e| {
            let keep = e.upper() > cut;
            if !keep {
                dropped = dropped.max(e.upper());
            }
            keep
        });
        dropped
    }
}

/// Counts per value of a grouped count, the logs without a value aside.
pub struct Tally {
    cap: usize,
    /// Buckets per value, 0 for none.
    buckets: usize,
    nums: Map<u64>,
    texts: Map<Box<str>>,
    floor: u64,
    capped: bool,
    missing: u64,
}

/// One value of a tally's answer.
#[derive(Debug, PartialEq, Eq)]
pub struct Ranked {
    pub key: Key,
    /// Logs seen with the value: all of them below the cap.
    pub count: u64,
    /// The most logs it may have, when that is more than `count`.
    pub up_to: Option<u64>,
    /// Logs per bucket, empty unless the tally kept buckets.
    pub buckets: Vec<u64>,
}

/// What a tally answers.
#[derive(Debug, PartialEq, Eq)]
pub struct Top {
    pub groups: Vec<Ranked>,
    /// Logs with a value not in `groups`. Past the cap the counts in
    /// `groups` are their lower ends, so this is the upper end.
    pub other: u64,
    pub missing: u64,
    /// How many values the logs had, `None` past the cap.
    pub distinct: Option<u64>,
    /// The cap, when the logs had more values than it.
    pub capped: Option<usize>,
}

impl Tally {
    /// A tally of at most `cap` values, each with `buckets` buckets of its
    /// own, 0 for none.
    pub fn new(cap: usize, buckets: usize) -> Self {
        Self {
            cap: cap.max(2),
            buckets,
            nums: Map::new(),
            texts: Map::new(),
            floor: 0,
            capped: false,
            missing: 0,
        }
    }

    /// Counts `n` logs with number `v` in bucket `bucket`.
    pub fn add_num(&mut self, v: u64, bucket: usize, n: u64) {
        let (floor, buckets) = (self.floor, self.buckets);
        let e = self
            .nums
            .entries
            .entry(v)
            .or_insert_with(|| fresh(floor, buckets));
        count(e, bucket, n);
        self.shrink();
    }

    /// Counts `n` logs with text `v` in bucket `bucket`.
    pub fn add_text(&mut self, v: &str, bucket: usize, n: u64) {
        if let Some(e) = self.texts.entries.get_mut(v) {
            count(e, bucket, n);
            return;
        }
        let mut e = fresh(self.floor, self.buckets);
        count(&mut e, bucket, n);
        self.texts.entries.insert(v.into(), e);
        self.shrink();
    }

    /// Counts `n` logs without a value.
    pub fn add_missing(&mut self, n: u64) {
        self.missing += n;
    }

    /// Drops the half of the values with the fewest logs once there are
    /// more than the cap.
    fn shrink(&mut self) {
        let len = self.nums.entries.len() + self.texts.entries.len();
        if len <= self.cap {
            return;
        }
        let mut uppers: Vec<u64> = (self.nums.entries.values())
            .chain(self.texts.entries.values())
            .map(Entry::upper)
            .collect();
        let (_, cut, _) = uppers.select_nth_unstable(len / 2);
        let cut = *cut;
        let dropped = self.nums.drop_to(cut).max(self.texts.drop_to(cut));
        self.floor = self.floor.max(dropped);
        self.capped = true;
    }

    /// The `top` values with the most logs seen, most first, ties by
    /// value, out of `total` matching logs. Past the cap a value's upper
    /// bound is no rank: a value that came back late at a high floor would
    /// list above one counted exactly.
    pub fn top(self, top: usize, total: u64) -> Top {
        let distinct = (!self.capped).then(|| {
            let n = self.nums.entries.len() + self.texts.entries.len();
            u64::try_from(n).unwrap_or(u64::MAX)
        });
        let nums = (self.nums.entries.into_iter()).map(|(k, e)| (Key::Num(k), e));
        let texts = (self.texts.entries.into_iter()).map(|(k, e)| (Key::Text(k), e));
        let mut all: Vec<(Key, Entry)> = nums.chain(texts).collect();
        all.sort_unstable_by(|(ka, a), (kb, b)| b.seen.cmp(&a.seen).then_with(|| ka.cmp(kb)));
        all.truncate(top);
        let listed: u64 = all.iter().map(|(_, e)| e.seen).sum();
        let groups = all
            .into_iter()
            .map(|(key, e)| Ranked {
                key,
                count: e.seen,
                up_to: (e.before > 0).then(|| e.upper()),
                buckets: e.buckets,
            })
            .collect();
        Top {
            groups,
            other: total.saturating_sub(listed).saturating_sub(self.missing),
            missing: self.missing,
            distinct,
            capped: self.capped.then_some(self.cap),
        }
    }
}

fn fresh(floor: u64, buckets: usize) -> Entry {
    Entry {
        seen: 0,
        before: floor,
        buckets: vec![0; buckets],
    }
}

fn count(e: &mut Entry, bucket: usize, n: u64) {
    e.seen += n;
    if let Some(b) = e.buckets.get_mut(bucket) {
        *b += n;
    }
}

#[cfg(test)]
#[path = "aggregate_tally_tests.rs"]
mod tests;
