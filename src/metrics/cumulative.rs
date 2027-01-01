//! Cumulative OTLP streams turned into increments, in memory. See
//! "Cumulative to delta" under "Metrics" in docs/design.md. Every clock
//! is a parameter: `now` is Davy's, a point's `at` and a stream's start
//! are the sender's.

use super::{Point, Value};
use crate::time::HOUR_NS;
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap},
};

/// The bytes the state of all projects may hold. A project holds at most
/// half of it.
pub const BUDGET: usize = 32 << 20;
/// How far ahead of Davy's clock a point may be, and so a project's first
/// horizon.
pub const AHEAD: i64 = HOUR_NS;
/// A gap shorter than this is never spread.
const GAP: i64 = 2 * MINUTE;
const MINUTE: i64 = 60_000_000_000;
/// The most minutes an increment is spread over.
const SPREAD: i64 = 60;
/// More resets of one stream than [`RESETS`] within this mark its series
/// `noisy`.
const NOISY_WITHIN: i64 = 10 * MINUTE;
/// The resets of one stream [`NOISY_WITHIN`] allows.
const RESETS: usize = 3;

/// What one request hands the metric queue: its points, and which of them
/// come from a stream reset more than [`RESETS`] times in
/// [`NOISY_WITHIN`], whose series the writer marks `noisy`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Batch {
    pub points: Vec<Point>,
    /// Indexes into `points`, increasing.
    pub noisy: Vec<usize>,
}

/// A point on its way to the queue. A cumulative one carries its stream
/// and its total since the start, which [`Streams::take`] turns into an
/// increment.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub point: Point,
    pub cumulative: Option<Cumulative>,
}

/// A cumulative point's stream: the keyed hash of its identity, and its
/// start time, unix nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cumulative {
    pub id: u128,
    pub start: i64,
}

/// What one request's cumulative points came to, besides the points.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Taken {
    /// Points that became the last of their stream and stored nothing.
    pub baselines: u64,
    /// Points at or before their stream's last: out of order or retried.
    pub skipped: u64,
    /// Points refused as `davy_invalid`, with the first reason.
    pub invalid: u64,
    pub reason: Option<String>,
}

/// The state of every cumulative stream, by project.
pub struct Streams {
    budget: usize,
    bytes: usize,
    projects: HashMap<i64, Project>,
    /// Every project's entries by the time they expire, so a project that
    /// stopped sending gives its room back before a live one is evicted.
    expiry: BTreeSet<(i64, i64, u128)>,
    /// The projects that hold bytes, by their bytes, the lowest id first
    /// of equals: the last is the one evicted past the whole budget.
    sizes: BTreeSet<(usize, Reverse<i64>)>,
}

struct Project {
    /// The largest start of a stream whose entry was dropped, or the
    /// project's first metric request plus [`AHEAD`].
    horizon: i64,
    /// Davy's clock at the last request refused before its body was read.
    refused_at: i64,
    entries: HashMap<u128, Entry>,
    /// Entries by eviction order: one-point entries first, then the least
    /// recently seen.
    victims: BTreeSet<(bool, i64, u128)>,
    /// Entries by the time they expire.
    expiry: BTreeSet<(i64, u128)>,
    bytes: usize,
}

#[derive(Clone)]
struct Entry {
    start: i64,
    /// The last point's time.
    at: i64,
    last: Last,
    /// Davy's clock when the entry was last written.
    seen_at: i64,
    /// The time between the last two points.
    interval: Option<i64>,
    /// The times of the stream's last [`RESETS`] resets, the oldest
    /// first, `i64::MIN` for none.
    resets: [i64; RESETS],
}

#[derive(Clone)]
enum Last {
    Sum(f64),
    Hist {
        bounds: u128,
        count: u64,
        counts: Box<[u64]>,
        sum: Option<f64>,
    },
}

/// What a point of a stream does.
enum Step {
    Skip,
    Baseline(Entry),
    /// An increment, and whether its stream is noisy.
    Count(Entry, Point, bool),
    Invalid(String),
}

/// What an entry costs besides its buckets: its slot in the map and in
/// the three orders, twice as a growing table may.
pub const ENTRY: usize = 2
    * (size_of::<(u128, Entry)>()
        + size_of::<(bool, i64, u128)>()
        + size_of::<(i64, u128)>()
        + size_of::<(i64, i64, u128)>());

impl Default for Streams {
    fn default() -> Self {
        Self::new(BUDGET)
    }
}

impl Streams {
    /// A state that holds at most `budget` bytes.
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            bytes: 0,
            projects: HashMap::new(),
            expiry: BTreeSet::new(),
            sizes: BTreeSet::new(),
        }
    }

    /// A request of `project` refused before its body was read, at `now`:
    /// the next point of every stream written before it is a baseline.
    pub fn refused(&mut self, project: i64, now: i64) {
        let p = self.project(project, now);
        p.refused_at = p.refused_at.max(now);
    }

    /// Turns the cumulative drafts of one request of `project` into
    /// increments, hands every point to `push`, and writes the state only
    /// when `push` took them, so a refused push counts again on a retry.
    pub fn take<E>(
        &mut self,
        project: i64,
        drafts: Vec<Draft>,
        now: i64,
        push: impl FnOnce(Batch) -> Result<(), E>,
    ) -> Result<Taken, E> {
        self.expire(project, now);
        let mut taken = Taken::default();
        let mut staged: HashMap<u128, Entry> = HashMap::new();
        let mut points = Vec::with_capacity(drafts.len());
        let mut noisy = Vec::new();
        let p = &*self.project(project, now);
        for draft in drafts {
            let Some(c) = draft.cumulative else {
                points.push(draft.point);
                continue;
            };
            let held = staged.get(&c.id).or_else(|| p.entries.get(&c.id));
            match step(p, held, c, draft.point, now) {
                Step::Skip => taken.skipped += 1,
                Step::Baseline(entry) => {
                    taken.baselines += 1;
                    staged.insert(c.id, entry);
                }
                Step::Count(entry, point, loud) => {
                    staged.insert(c.id, entry);
                    if loud {
                        noisy.push(points.len());
                    }
                    points.push(point);
                }
                Step::Invalid(reason) => {
                    taken.invalid += 1;
                    taken.reason.get_or_insert(reason);
                }
            }
        }
        push(Batch { points, noisy })?;
        for (id, entry) in staged {
            self.put(project, id, entry);
        }
        self.bound(project, now);
        Ok(taken)
    }

    /// The bytes held, by all projects.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The streams `project` holds.
    pub fn len(&self, project: i64) -> usize {
        self.projects.get(&project).map_or(0, |p| p.entries.len())
    }

    /// The horizon of `project`, once it has one.
    pub fn horizon(&self, project: i64) -> Option<i64> {
        self.projects.get(&project).map(|p| p.horizon)
    }

    /// `project`'s state, made at its first metric request with its first
    /// horizon.
    fn project(&mut self, project: i64, now: i64) -> &mut Project {
        self.projects.entry(project).or_insert_with(|| Project {
            horizon: now.saturating_add(AHEAD),
            refused_at: i64::MIN,
            entries: HashMap::new(),
            victims: BTreeSet::new(),
            expiry: BTreeSet::new(),
            bytes: 0,
        })
    }

    /// Drops the entries of `project` that expired by `now`. Each record
    /// is taken off its order before its entry goes, so the loop ends even
    /// on a record whose entry is gone.
    fn expire(&mut self, project: i64, now: i64) {
        loop {
            let Some(p) = self.projects.get_mut(&project) else {
                return;
            };
            if p.expiry.first().is_none_or(|&(deadline, _)| deadline > now) {
                return;
            }
            let Some((_, id)) = p.expiry.pop_first() else {
                return;
            };
            self.forget(project, id);
        }
    }

    fn put(&mut self, project: i64, id: u128, entry: Entry) {
        let Some(p) = self.projects.get_mut(&project) else {
            return;
        };
        let before = p.bytes;
        let bytes = weight(&entry);
        if let Some(old) = p.entries.get(&id) {
            let old_bytes = weight(old);
            p.victims.remove(&victim(old, id));
            p.expiry.remove(&(deadline(old), id));
            self.expiry.remove(&(deadline(old), project, id));
            p.bytes -= old_bytes;
            self.bytes -= old_bytes;
        }
        p.victims.insert(victim(&entry, id));
        p.expiry.insert((deadline(&entry), id));
        self.expiry.insert((deadline(&entry), project, id));
        p.entries.insert(id, entry);
        p.bytes += bytes;
        self.bytes += bytes;
        let after = p.bytes;
        resize(&mut self.sizes, project, before, after);
    }

    /// Drops one entry and raises its project's horizon to its start.
    fn forget(&mut self, project: i64, id: u128) {
        let Some(p) = self.projects.get_mut(&project) else {
            return;
        };
        let Some(entry) = p.entries.remove(&id) else {
            return;
        };
        let bytes = weight(&entry);
        p.victims.remove(&victim(&entry, id));
        p.expiry.remove(&(deadline(&entry), id));
        self.expiry.remove(&(deadline(&entry), project, id));
        p.horizon = p.horizon.max(entry.start);
        p.bytes -= bytes;
        self.bytes -= bytes;
        shrink(&mut p.entries);
        let after = p.bytes;
        resize(&mut self.sizes, project, after + bytes, after);
    }

    /// Evicts `project`'s entries past its half of the budget. Past the
    /// whole budget it drops the entries of any project that expired by
    /// `now`, one at a time, and only then evicts those of the project
    /// that holds the most, found in the order of sizes. An expired
    /// record is taken off its order before its entry goes, so the loop
    /// always moves, and an entry is dropped at most once, so the cost
    /// stays that of the entries written.
    fn bound(&mut self, project: i64, now: i64) {
        let half = self.budget / 2;
        while self.projects.get(&project).is_some_and(|p| p.bytes > half) {
            if !self.evict(project) {
                break;
            }
        }
        while self.bytes > self.budget {
            if self.expiry.first().is_some_and(|&(d, _, _)| d <= now)
                && let Some((_, expired, id)) = self.expiry.pop_first()
            {
                self.forget(expired, id);
                continue;
            }
            let Some(&(_, Reverse(largest))) = self.sizes.last() else {
                return;
            };
            if !self.evict(largest) {
                return;
            }
        }
    }

    /// Drops `project`'s first victim, taken off its order first so a
    /// record whose entry is gone still moves the loop on.
    fn evict(&mut self, project: i64) -> bool {
        let first = self
            .projects
            .get_mut(&project)
            .and_then(|p| p.victims.pop_first());
        match first {
            Some((_, _, id)) => {
                self.forget(project, id);
                true
            }
            None => false,
        }
    }
}

/// What a cumulative point does against the entry `held` of its stream.
fn step(p: &Project, held: Option<&Entry>, c: Cumulative, point: Point, now: i64) -> Step {
    if c.start > point.at {
        return Step::Invalid("start time after the point's time".into());
    }
    let Some(last) = held else {
        return first(p, c, point, now);
    };
    if point.at <= last.at {
        return Step::Skip;
    }
    let interval = point.at - last.at;
    let Some(next) = total(&point.value) else {
        return Step::Invalid("a cumulative point holds a total".into());
    };
    let mut entry = Entry {
        start: c.start,
        at: point.at,
        last: next,
        seen_at: now,
        interval: Some(interval),
        resets: last.resets,
    };
    if last.seen_at < p.refused_at {
        return Step::Baseline(entry);
    }
    let Some(increment) = increment(&last.last, point.value) else {
        // A histogram whose bounds changed cannot be told apart.
        return Step::Baseline(entry);
    };
    let (increment, reset) = match increment {
        Ok(value) => value,
        Err(reason) => return Step::Invalid(reason),
    };
    let noisy = reset && noted(&mut entry.resets, point.at);
    let spread = interval > GAP
        && last
            .interval
            .is_some_and(|seen| interval.saturating_mul(2) > seen.saturating_mul(3));
    let span = spread.then(|| span(last.at, point.at)).flatten();
    Step::Count(
        entry,
        Point {
            value: increment,
            span,
            ..point
        },
        noisy,
    )
}

/// Notes a reset at `at` in `resets`, and whether it is one more than
/// [`RESETS`] within [`NOISY_WITHIN`].
fn noted(resets: &mut [i64; RESETS], at: i64) -> bool {
    let noisy = resets[0] > at.saturating_sub(NOISY_WITHIN);
    resets.rotate_left(1);
    resets[RESETS - 1] = at;
    noisy
}

/// A stream's first point: a baseline, or its whole value when its start
/// is after the project's horizon and its last refusal.
fn first(p: &Project, c: Cumulative, point: Point, now: i64) -> Step {
    let Some(last) = total(&point.value) else {
        return Step::Invalid("a cumulative point holds a total".into());
    };
    let entry = Entry {
        start: c.start,
        at: point.at,
        last,
        seen_at: now,
        interval: None,
        resets: [i64::MIN; RESETS],
    };
    if c.start == 0 || c.start == point.at || c.start <= p.horizon || c.start <= p.refused_at {
        return Step::Baseline(entry);
    }
    let span = (point.at - c.start > GAP)
        .then(|| span(c.start, point.at))
        .flatten();
    Step::Count(entry, Point { span, ..point }, false)
}

/// The last value a point leaves in its entry.
fn total(value: &Value) -> Option<Last> {
    match value {
        Value::Count(v) => Some(Last::Sum(*v)),
        Value::Buckets(b) => Some(Last::Hist {
            bounds: b.bounds().id(),
            count: b.count(),
            counts: b.counts().into(),
            sum: b.sum(),
        }),
        _ => None,
    }
}

/// The increment from `last` to `value`: their difference when nothing
/// fell, else the whole value, counted from a reset, and whether it was
/// one. `None` for a histogram whose bounds are not the last's.
fn increment(last: &Last, value: Value) -> Option<Result<(Value, bool), String>> {
    match (last, value) {
        (Last::Sum(last), Value::Count(v)) => Some(if v < *last {
            Ok((Value::Count(v), true))
        } else {
            let d = v - last;
            if d.is_finite() {
                Ok((Value::Count(d), false))
            } else {
                Err(format!("the increment from {last} to {v} is not finite"))
            }
        }),
        (
            Last::Hist {
                bounds,
                count,
                counts,
                sum,
            },
            Value::Buckets(b),
        ) => {
            if *bounds != b.bounds().id() || counts.len() != b.counts().len() {
                return None;
            }
            let reset = b.count() < *count || b.counts().iter().zip(counts).any(|(n, l)| n < l);
            if reset {
                return Some(Ok((Value::Buckets(b), true)));
            }
            let diff = b.counts().iter().zip(counts).map(|(n, l)| n - l).collect();
            let sum = match (b.sum(), sum) {
                (Some(s), Some(l)) => Some(s - l),
                _ => None,
            };
            Some(
                Value::buckets(b.bounds().clone(), diff, b.count() - count, sum, None, None)
                    .map(|v| (v, false))
                    .map_err(|e| e.0),
            )
        }
        _ => None,
    }
}

/// The minutes an increment from `from` to `to` covers: the one after
/// `from`'s to `to`'s, at most [`SPREAD`] of them, unix seconds. `None`
/// for one minute.
fn span(from: i64, to: i64) -> Option<(i64, i64)> {
    let last = to.div_euclid(MINUTE);
    let first = (from.div_euclid(MINUTE) + 1).max(last - (SPREAD - 1));
    (first < last).then_some((first * 60, last * 60))
}

fn victim(entry: &Entry, id: u128) -> (bool, i64, u128) {
    (entry.interval.is_some(), entry.seen_at, id)
}

/// When an entry expires: an hour after a first point, else three
/// intervals, from an hour to a day.
fn deadline(entry: &Entry) -> i64 {
    let ttl = entry.interval.map_or(HOUR_NS, |i| {
        i.saturating_mul(3).clamp(HOUR_NS, 24 * HOUR_NS)
    });
    entry.seen_at.saturating_add(ttl)
}

/// Moves `project` in the order of sizes from `before` bytes to `after`.
/// A project that holds nothing is not in it.
pub(super) fn resize(
    sizes: &mut BTreeSet<(usize, Reverse<i64>)>,
    project: i64,
    before: usize,
    after: usize,
) {
    if before > 0 {
        sizes.remove(&(before, Reverse(project)));
    }
    if after > 0 {
        sizes.insert((after, Reverse(project)));
    }
}

/// Gives back the room of a table once it is a quarter full, keeping it
/// half full, so a project that held many entries and forgot them does
/// not keep their table unpriced, and entries coming and going at one
/// size never rebuild it each time.
pub(super) fn shrink<K: std::hash::Hash + Eq, V>(table: &mut HashMap<K, V>) {
    if table.len() * 4 < table.capacity() {
        table.shrink_to(table.len() * 2);
    }
}

fn weight(entry: &Entry) -> usize {
    let buckets = match &entry.last {
        Last::Sum(_) => 0,
        Last::Hist { counts, .. } => counts.len(),
    };
    ENTRY + size_of::<u64>() * buckets
}

#[path = "cumulative_saved.rs"]
pub mod saved;

#[cfg(test)]
#[path = "cumulative_tests.rs"]
mod tests;
