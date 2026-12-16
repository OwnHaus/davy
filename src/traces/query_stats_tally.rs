//! The groups a span stats call keeps, at most a cap of them, by the
//! Space-Saving rule of a grouped log count (`src/logs/aggregate_tally.rs`):
//! past the cap the half with the fewest spans is dropped, and a group
//! that comes back starts at the highest count dropped, the floor. Its
//! histogram, errors and total start empty, so they are of the spans seen
//! since, and the group is partial. Each group lives in a slot, which a
//! reader may remember until the tally drops groups and its generation
//! moves on. See "Span stats" under "Traces" in docs/design.md.

use super::hist::Histogram;
use crate::logs::store::aggregate::{Key, MAX_VALUE_CHARS};
use std::collections::{HashMap, HashSet};

/// What a group holds since it last came in.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    /// Spans seen with the group since it came in.
    pub(super) seen: u64,
    /// The floor when it came in: at most this many spans before that.
    pub(super) before: u64,
    pub(super) errors: u64,
    /// Their durations summed, in nanoseconds.
    pub(super) total: u128,
    pub(super) hist: Histogram,
}

impl Entry {
    fn new(before: u64) -> Self {
        Self {
            seen: 0,
            before,
            errors: 0,
            total: 0,
            hist: Histogram::new(),
        }
    }

    pub(super) fn upper(&self) -> u64 {
        self.seen.saturating_add(self.before)
    }
}

/// A group's value as a reader finds it, before the tally keeps it.
#[derive(Clone, Copy)]
pub(super) enum KeyRef<'a> {
    Num(u64),
    Text(&'a str),
}

/// The groups of one stats call, and the spans without a value aside.
pub(super) struct Tally {
    cap: usize,
    slots: Vec<(Key, Entry)>,
    nums: HashMap<u64, usize>,
    texts: HashMap<Box<str>, usize>,
    floor: u64,
    capped: bool,
    /// Spans counted, those without a value included.
    pub(super) total: u64,
    pub(super) missing: u64,
    /// Moves on each time groups are dropped and slots change.
    pub(super) generation: u64,
    /// Spans counted whose rate the store held, and the lowest and
    /// highest of those rates.
    rated: u64,
    low: f64,
    high: f64,
    /// The values it keeps groups for, numbers and texts, none for every
    /// value.
    keep: Option<(HashSet<u64>, HashSet<Box<str>>)>,
}

impl Tally {
    /// A tally of at most `cap` groups.
    pub(super) fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(2),
            slots: Vec::new(),
            nums: HashMap::new(),
            texts: HashMap::new(),
            floor: 0,
            capped: false,
            total: 0,
            missing: 0,
            generation: 0,
            rated: 0,
            low: f64::INFINITY,
            high: f64::NEG_INFINITY,
            keep: None,
        }
    }

    /// The same, counting only the spans of one of `values`, text cut as
    /// [`add`](Self::add) cuts it, when there are any: a span of another
    /// value or of none counts nowhere, not even in the total.
    pub(super) fn keeping(mut self, values: &[Key]) -> Self {
        if values.is_empty() {
            return self;
        }
        let (mut nums, mut texts) = (HashSet::new(), HashSet::new());
        for v in values {
            match v {
                Key::Num(n) => nums.insert(*n),
                Key::Text(t) => texts.insert(cut(t).into()),
            };
        }
        self.keep = Some((nums, texts));
        self
    }

    /// Whether a span of `key` counts.
    pub(super) fn keeps(&self, key: Option<KeyRef<'_>>) -> bool {
        match (&self.keep, key) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some((nums, _)), Some(KeyRef::Num(v))) => nums.contains(&v),
            (Some((_, texts)), Some(KeyRef::Text(v))) => texts.contains(cut(v)),
        }
    }

    /// Notes the rate a span counted was kept at, `None` when the store
    /// does not hold it.
    fn rate(&mut self, rate: Option<f64>) {
        if let Some(r) = rate {
            self.rated += 1;
            self.low = self.low.min(r);
            self.high = self.high.max(r);
        }
    }

    /// The lowest and highest rate the spans counted were kept at, when
    /// the store held it for every one: a range of some of them would
    /// stand for all of them, and none is better than that.
    pub(super) fn rates(&self) -> Option<(f64, f64)> {
        (self.total > 0 && self.rated == self.total).then_some((self.low, self.high))
    }

    /// Counts a span of `duration` with `key`, `None` for no value, that
    /// failed when `error` and was kept at `rate`, `None` when the store
    /// does not hold it. Text is cut to [`MAX_VALUE_CHARS`]. Returns the
    /// group's slot while it is kept, none for a span it does not
    /// [`keep`](Self::keeps), which it leaves out.
    pub(super) fn add(
        &mut self,
        key: Option<KeyRef<'_>>,
        duration: u64,
        error: bool,
        rate: Option<f64>,
    ) -> Option<usize> {
        if !self.keeps(key) {
            return None;
        }
        let Some(key) = key else {
            self.add_missing(rate);
            return None;
        };
        if let Some(slot) = self.slot_of(key) {
            self.add_at(slot, duration, error, rate);
            return Some(slot);
        }
        let slot = self.slots.len();
        let owned = match key {
            KeyRef::Num(v) => {
                self.nums.insert(v, slot);
                Key::Num(v)
            }
            KeyRef::Text(v) => {
                let v: Box<str> = cut(v).into();
                self.texts.insert(v.clone(), slot);
                Key::Text(v)
            }
        };
        self.slots.push((owned, Entry::new(self.floor)));
        self.add_at(slot, duration, error, rate);
        if self.shrink() {
            return self.slot_of(key);
        }
        Some(slot)
    }

    /// The slot of the group of `key`, if it is kept.
    fn slot_of(&self, key: KeyRef<'_>) -> Option<usize> {
        match key {
            KeyRef::Num(v) => self.nums.get(&v),
            KeyRef::Text(v) => self.texts.get(cut(v)),
        }
        .copied()
    }

    /// Counts a span without a value, kept at `rate`.
    pub(super) fn add_missing(&mut self, rate: Option<f64>) {
        self.rate(rate);
        self.total += 1;
        self.missing += 1;
    }

    /// Counts a span as [`add`] does in the group of `slot`, which [`add`]
    /// gave in this generation.
    ///
    /// [`add`]: Self::add
    pub(super) fn add_at(&mut self, slot: usize, duration: u64, error: bool, rate: Option<f64>) {
        self.rate(rate);
        let e = &mut self.slots[slot].1;
        e.seen += 1;
        e.errors += u64::from(error);
        e.total += u128::from(duration);
        e.hist.add(duration);
        self.total += 1;
    }

    /// Drops the half of the groups with the fewest spans once there are
    /// more than the cap. Returns whether it did.
    fn shrink(&mut self) -> bool {
        let len = self.slots.len();
        if len <= self.cap {
            return false;
        }
        let mut uppers: Vec<u64> = self.slots.iter().map(|(_, e)| e.upper()).collect();
        let (_, cut, _) = uppers.select_nth_unstable(len / 2);
        let cut = *cut;
        let mut dropped = 0;
        self.slots.retain(|(_, e)| {
            let keep = e.upper() > cut;
            if !keep {
                dropped = dropped.max(e.upper());
            }
            keep
        });
        self.floor = self.floor.max(dropped);
        self.capped = true;
        self.generation += 1;
        self.nums.clear();
        self.texts.clear();
        for (slot, (key, _)) in self.slots.iter().enumerate() {
            match key {
                Key::Num(v) => self.nums.insert(*v, slot),
                Key::Text(v) => self.texts.insert(v.clone(), slot),
            };
        }
        true
    }

    /// The cap, when the spans had more values than it.
    pub(super) fn capped(&self) -> Option<usize> {
        self.capped.then_some(self.cap)
    }

    /// The groups kept, and how many values the spans had, `None` past
    /// the cap.
    pub(super) fn into_groups(self) -> (Vec<(Key, Entry)>, Option<u64>) {
        let distinct = (!self.capped).then(|| u64::try_from(self.slots.len()).unwrap_or(u64::MAX));
        (self.slots, distinct)
    }
}

/// `text` cut to [`MAX_VALUE_CHARS`] characters.
fn cut(text: &str) -> &str {
    text.char_indices()
        .nth(MAX_VALUE_CHARS)
        .map_or(text, |(at, _)| &text[..at])
}
