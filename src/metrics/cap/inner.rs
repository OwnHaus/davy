//! The book under its lock: each project's metrics and series of today
//! and yesterday, and the sketches a warning names the widest attribute
//! key from. A batch's changes are staged here and undone unless the
//! queue takes the batch; see [`super::Staged`].

use super::{Capped, Caps, DEFAULT_SERIES, Day, NAMES, Verdict, Warning, Why};
use crate::{
    metrics::{Point, SeriesKey, series},
    self_report,
};
use jiff::civil::Date;
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

/// The id and the check of a series, see [`series::ident`].
pub(super) type Ident = (u128, u64);
/// A metric, as [`SeriesKey::metric`] gives it: its kind, name and unit.
pub(super) type Metric = Box<[u8]>;

/// What a series costs the book: its id and check, 32 bytes with their
/// alignment, and the set's control byte and spare slots at its usual
/// load. A set that just grew holds more, see "Memory" under "The cap"
/// in docs/design.md.
pub(super) const SERIES_BYTES: usize = 48;
/// The slots under which a set of yesterday's is not shrunk.
const TRIM_FLOOR: usize = 64;
/// What a metric costs the book beyond its bytes.
pub(super) const NAME_BYTES: usize = 48;
/// What a metric's sketch, and each attribute key in it, costs the book
/// beyond its bytes.
pub(super) const SKETCH_BYTES: usize = 48;
/// The attribute keys a metric's sketch counts values of: as many as a
/// series holds.
pub(super) const SKETCH_KEYS: usize = 32;
/// The bytes the sketches of one project may take.
pub(super) const SKETCH_BUDGET: usize = 512 << 10;

/// What a point's verdict needs, worked out before the book's lock is
/// taken: its series' id and check, its metric, and the sketch bit of
/// each attribute's value.
pub(super) struct Prepared {
    pub(super) ident: Ident,
    pub(super) metric: Metric,
    pub(super) bits: Vec<u8>,
}

/// The series or the metrics of one project.
pub(super) struct Side<T> {
    /// Yesterday's not seen today: a full book evicts these first.
    pub(super) yesterday: HashSet<T>,
    pub(super) today: HashSet<T>,
    /// Today's that are yesterday's.
    pub(super) from_yesterday: u32,
}

impl<T> Default for Side<T> {
    fn default() -> Self {
        Self {
            yesterday: HashSet::new(),
            today: HashSet::new(),
            from_yesterday: 0,
        }
    }
}

impl<T: Hash + Eq> Side<T> {
    /// Yesterday's the book still holds, seen today or not: the reserve
    /// is drawn from it. An eviction lowers it, so no reserve is kept for
    /// what the book no longer knows.
    pub(super) fn was(&self) -> u32 {
        let left = u32::try_from(self.yesterday.len()).unwrap_or(u32::MAX);
        self.from_yesterday.saturating_add(left)
    }

    /// Whether one more fits under `cap`: one of yesterday's while
    /// today's are under it, a new one only while the reserve kept for
    /// yesterday's, `min(cap / 2, yesterday's)`, less those of
    /// yesterday's that came, stays free. Read from the cap in force, so
    /// a cap changed during the day counts from then on.
    fn fits(&self, old: bool, cap: u32) -> bool {
        let total = u32::try_from(self.today.len()).unwrap_or(u32::MAX);
        if old {
            return total < cap;
        }
        let reserve = (cap / 2).min(self.was());
        total.saturating_add(reserve.saturating_sub(self.from_yesterday)) < cap
    }

    /// Puts `item` in today's, moving it from yesterday's when it is one
    /// of them. Returns whether it was.
    fn enter(&mut self, item: T) -> bool {
        let old = self.yesterday.remove(&item);
        if old {
            self.from_yesterday = self.from_yesterday.saturating_add(1);
            self.trim();
        }
        self.today.insert(item);
        old
    }

    /// Gives back the memory of yesterday's set once it holds less than
    /// a quarter of its slots, so what moved to today's or was evicted
    /// is not held twice.
    fn trim(&mut self) {
        let slots = self.yesterday.capacity();
        if slots > TRIM_FLOOR && self.yesterday.len() < slots / 4 {
            self.yesterday.shrink_to_fit();
        }
    }

    /// Undoes [`Side::enter`].
    fn leave(&mut self, item: &T, old: bool) {
        if let Some(item) = self.today.take(item)
            && old
        {
            self.yesterday.insert(item);
            self.from_yesterday = self.from_yesterday.saturating_sub(1);
        }
    }

    /// Today becomes yesterday when `next` says the day follows it, and
    /// an empty yesterday else.
    fn roll(&mut self, next: bool) {
        self.yesterday = if next {
            std::mem::take(&mut self.today)
        } else {
            HashSet::new()
        };
        self.today = HashSet::new();
        self.from_yesterday = 0;
    }

    /// Drops yesterday's until `over` bytes are freed, each costing
    /// `cost`, which lowers [`Side::was`] by as many. Returns the bytes
    /// freed.
    fn shed(&mut self, over: usize, cost: impl Fn(&T) -> usize) -> usize {
        let mut freed = 0;
        self.yesterday.retain(|item| {
            if freed >= over {
                return true;
            }
            freed += cost(item);
            false
        });
        self.trim();
        freed
    }

    pub(super) fn is_empty(&self) -> bool {
        self.yesterday.is_empty() && self.today.is_empty()
    }
}

fn name_cost(metric: &[u8]) -> usize {
    NAME_BYTES + metric.len()
}

/// The book of one project.
#[derive(Default)]
pub(super) struct Project {
    pub(super) names: Side<Metric>,
    pub(super) series: Side<Ident>,
    /// Per metric of today, its attribute keys and a 128-bit sketch of
    /// their values, to name the key with the most. A sketch saturates:
    /// past some hundred values every key looks alike, so it is a hint.
    pub(super) sketches: HashMap<Metric, Vec<(Box<str>, u128)>>,
    /// The bytes of `sketches`, at most [`SKETCH_BUDGET`].
    pub(super) sketch_bytes: usize,
    /// Whether today's warning was written. The sketches go with it.
    pub(super) warned: bool,
    /// The series and metrics of today last counted in the book's days.
    pub(super) counted: (u64, u64),
}

impl Project {
    pub(super) fn bytes(&self) -> usize {
        let names: usize = (self.names.today.iter().map(|m| name_cost(m))).sum();
        let series = self.series.today.len() * SERIES_BYTES;
        names + series + self.sketch_bytes + self.spare()
    }

    /// The bytes of yesterday's not seen today.
    fn spare(&self) -> usize {
        let names: usize = (self.names.yesterday.iter().map(|m| name_cost(m))).sum();
        names + self.series.yesterday.len() * SERIES_BYTES
    }

    /// What `sketches` cost.
    pub(super) fn sketch_cost(&self) -> usize {
        (self.sketches.iter())
            .map(|(m, keys)| {
                let keys: usize = keys.iter().map(|(k, _)| SKETCH_BYTES + k.len()).sum();
                SKETCH_BYTES + m.len() + keys
            })
            .sum()
    }

    /// The attribute key of `metric` with the most values today, the
    /// first seen of equals.
    fn widest(&self, metric: &[u8]) -> Option<String> {
        let keys = self.sketches.get(metric)?;
        let mut best: Option<&(Box<str>, u128)> = None;
        for k in keys {
            if best.is_none_or(|b| k.1.count_ones() > b.1.count_ones()) {
                best = Some(k);
            }
        }
        best.map(|(k, _)| k.to_string())
    }
}

/// A change [`Inner::judge`] made, undone when the queue refuses the
/// batch: a metric or a series put in today's, and whether it was
/// yesterday's.
enum Undo {
    Name(Metric, bool),
    Series(Ident, bool),
}

/// What a batch staged: the changes to undo, the sketches to add, the
/// first fold's reason and metric, and the points folded and refused.
#[derive(Default)]
pub(super) struct Pending {
    undo: Vec<Undo>,
    sketch: HashMap<Metric, Vec<(Box<str>, u128)>>,
    why: Option<(Why, Metric)>,
    pub(super) capped: Capped,
}

impl Pending {
    /// Counts the value of each attribute of `key` in the sketch of its
    /// metric; a point with no bits adds no sketch.
    fn observe(&mut self, prep: &Prepared, key: &SeriesKey) {
        if prep.bits.is_empty() {
            return;
        }
        let keys = self.sketch.entry(prep.metric.clone()).or_default();
        for ((k, _), bit) in key.attrs().as_slice().iter().zip(&prep.bits) {
            let bit = 1u128 << bit;
            if let Some((_, bits)) = keys.iter_mut().find(|(have, _)| **have == **k) {
                *bits |= bit;
            } else if keys.len() < SKETCH_KEYS {
                keys.push((k.as_str().into(), bit));
            }
        }
    }

    /// Whether nothing is left to undo.
    pub(super) fn settled(&self) -> bool {
        self.undo.is_empty()
    }
}

pub(super) struct Inner {
    pub(super) day: Option<Date>,
    pub(super) projects: HashMap<i64, Project>,
    pub(super) bytes: usize,
    /// The bytes of yesterday's not seen today, of every project: what a
    /// full book may evict.
    pub(super) spare: usize,
    pub(super) limit: usize,
    pub(super) caps: Caps,
    pub(super) warnings: Vec<Warning>,
    pub(super) days: HashMap<(Date, i64), Day>,
}

impl Inner {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            day: None,
            projects: HashMap::new(),
            bytes: 0,
            spare: 0,
            limit,
            caps: Caps::default(),
            warnings: Vec::new(),
            days: HashMap::new(),
        }
    }

    /// The cap of `project`: its own, else the server's, else
    /// [`DEFAULT_SERIES`]. The store and the flag keep each within
    /// [`super::MIN_SERIES`] and [`super::MAX_SERIES`]; tests go lower.
    pub(super) fn cap(&self, project: i64) -> u32 {
        let caps = &self.caps;
        (caps.projects.get(&project).copied())
            .or(caps.default)
            .unwrap_or(DEFAULT_SERIES)
    }

    /// Moves the book to `day`: today becomes yesterday on the next day,
    /// and both go after a longer gap. A day just before the book's
    /// changes nothing: a clock that steps back within a day keeps
    /// today's. One further back is taken as the clock set right after it
    /// ran ahead, so the book starts that day as after a gap, and says
    /// so, rather than keep the cap of a day that has not come.
    pub(super) fn roll(&mut self, day: Date) {
        let next = match self.day {
            Some(d) if day == d => return,
            Some(d) if day < d => {
                if d.yesterday().is_ok_and(|y| y == day) {
                    return;
                }
                self_report::warn(
                    "metrics",
                    format_args!(
                        "the clock went back to {day} from the series book's {d}: the book starts {day} empty"
                    ),
                );
                false
            }
            Some(d) => d.tomorrow().is_ok_and(|t| t == day),
            None => false,
        };
        self.day = Some(day);
        for p in self.projects.values_mut() {
            p.names.roll(next);
            p.series.roll(next);
            p.sketches = HashMap::new();
            p.sketch_bytes = 0;
            p.warned = false;
            p.counted = (0, 0);
        }
        self.projects
            .retain(|_, p| !p.names.is_empty() || !p.series.is_empty());
        self.tally();
    }

    /// Adds up the bytes and the spare bytes of every project.
    pub(super) fn tally(&mut self) {
        self.bytes = self.projects.values().map(Project::bytes).sum();
        self.spare = self.projects.values().map(Project::spare).sum();
    }

    /// The verdicts on the points of a batch of `project`, in their
    /// order. The points of yesterday's series are judged first, then the
    /// metrics of yesterday the others name, then the rest, so what
    /// yesterday's take is judged while the book is within its bytes: a
    /// full book lets them through, and a new series that took the room
    /// of yesterday's not seen today never leaves the book more than its
    /// bytes over once they are evicted.
    pub(super) fn judge_all(
        &mut self,
        project: i64,
        points: &[Point],
        prepared: &[Prepared],
        pending: &mut Pending,
    ) -> Vec<Verdict> {
        let (old, names): (Vec<usize>, Vec<usize>) = match self.projects.get(&project) {
            Some(p) => (
                (0..prepared.len())
                    .filter(|i| p.series.yesterday.contains(&prepared[*i].ident))
                    .collect(),
                (0..prepared.len())
                    .filter(|i| p.names.yesterday.contains(&prepared[*i].metric))
                    .collect(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let mut verdicts = vec![None; points.len()];
        for i in old {
            verdicts[i] = Some(self.judge(project, &points[i].series, &prepared[i], pending));
        }
        for i in names {
            self.name(project, &prepared[i].metric, pending);
        }
        (verdicts.into_iter().zip(points.iter().zip(prepared)))
            .map(|(v, (point, prep))| {
                v.unwrap_or_else(|| self.judge(project, &point.series, prep, pending))
            })
            .collect()
    }

    /// What the cap does with a point of `key` in `project`, its changes
    /// staged in `pending`. A new metric past [`NAMES`], or one the book
    /// has no room for, is refused; a new series past the cap or the
    /// book's room folds. Room is [`room`]'s for yesterday's too, as what
    /// moves into today's can no longer be evicted; see
    /// [`Inner::judge_all`] for why yesterday's still find it.
    pub(super) fn judge(
        &mut self,
        project: i64,
        key: &SeriesKey,
        prep: &Prepared,
        pending: &mut Pending,
    ) -> Verdict {
        if !self.name(project, &prep.metric, pending) {
            return Verdict::Refuse;
        }
        let cap = self.cap(project);
        let Self {
            projects,
            bytes,
            spare,
            limit,
            ..
        } = self;
        let p = projects.entry(project).or_default();
        if p.series.today.contains(&prep.ident) {
            return Verdict::Keep;
        }
        if !p.warned {
            pending.observe(prep, key);
        }
        let old = p.series.yesterday.contains(&prep.ident);
        let why = if !p.series.fits(old, cap) {
            Why::Cap(cap)
        } else if !room(*bytes, *spare, *limit, SERIES_BYTES) {
            Why::Full
        } else {
            take(bytes, spare, old, SERIES_BYTES);
            p.series.enter(prep.ident);
            pending.undo.push(Undo::Series(prep.ident, old));
            return Verdict::Keep;
        };
        if !p.warned {
            pending
                .why
                .get_or_insert_with(|| (why, prep.metric.clone()));
        }
        Verdict::Fold
    }

    /// Puts `metric` in today's of `project` unless it is new past
    /// [`NAMES`] or finds no [`room`]. Returns whether it is in today's.
    pub(super) fn name(&mut self, project: i64, metric: &Metric, pending: &mut Pending) -> bool {
        let Self {
            projects,
            bytes,
            spare,
            limit,
            ..
        } = self;
        let p = projects.entry(project).or_default();
        if p.names.today.contains(metric) {
            return true;
        }
        let cost = name_cost(metric);
        let old = p.names.yesterday.contains(metric);
        if !p.names.fits(old, NAMES) || !room(*bytes, *spare, *limit, cost) {
            return false;
        }
        take(bytes, spare, old, cost);
        p.names.enter(metric.clone());
        pending.undo.push(Undo::Name(metric.clone(), old));
        true
    }

    /// Undoes what a batch of `project` staged, the last change first.
    pub(super) fn undo(&mut self, project: i64, pending: &mut Pending) {
        let Some(p) = self.projects.get_mut(&project) else {
            return;
        };
        for undo in std::mem::take(&mut pending.undo).into_iter().rev() {
            let (cost, old) = match undo {
                Undo::Name(metric, old) => {
                    p.names.leave(&metric, old);
                    (name_cost(&metric), old)
                }
                Undo::Series(ident, old) => {
                    p.series.leave(&ident, old);
                    (SERIES_BYTES, old)
                }
            };
            if old {
                self.spare += cost;
            } else {
                self.bytes -= cost;
            }
        }
    }

    /// Keeps what a batch of `project` staged: evicts yesterday's not
    /// seen today until the book is within its bytes again, adds the
    /// sketches that fit, writes the warning of a first fold, and counts
    /// the day.
    pub(super) fn commit(&mut self, project: i64, pending: Pending) -> Capped {
        let Pending {
            sketch,
            why,
            capped,
            ..
        } = pending;
        self.evict();
        debug_assert!(self.bytes <= self.limit, "{} {}", self.bytes, self.limit);
        if let Some(p) = self.projects.get_mut(&project)
            && !p.warned
        {
            self.bytes += add_sketches(p, sketch, self.limit.saturating_sub(self.bytes));
            if let Some((why, metric)) = why {
                self.warn(project, why, &metric);
            }
        }
        self.count(project, capped);
        capped
    }

    /// Drops yesterday's series not seen today, then such metrics, of any
    /// project, until the book is within its bytes.
    fn evict(&mut self) {
        for shed_names in [false, true] {
            for p in self.projects.values_mut() {
                let Some(over) = self.bytes.checked_sub(self.limit).filter(|o| *o > 0) else {
                    return;
                };
                let freed = if shed_names {
                    p.names.shed(over, |m| name_cost(m))
                } else {
                    p.series.shed(over, |_| SERIES_BYTES)
                };
                self.bytes -= freed;
                self.spare -= freed;
            }
        }
    }

    /// Writes the warning of the first fold of `project` today, naming
    /// the widest attribute key of `metric`, and drops the project's
    /// sketches: they served.
    fn warn(&mut self, project: i64, why: Why, metric: &[u8]) {
        let slug = self.caps.slugs.get(&project).cloned();
        let Some(p) = self.projects.get_mut(&project) else {
            return;
        };
        p.warned = true;
        let key = p.widest(metric);
        self.bytes -= p.sketch_bytes;
        p.sketches = HashMap::new();
        p.sketch_bytes = 0;
        self.warnings.push(Warning {
            project: slug.unwrap_or_else(|| project.to_string()),
            why,
            name: series::metric_name(metric).unwrap_or_default().to_owned(),
            key,
        });
    }

    /// Adds what a batch met to the counts of `project` on the book's
    /// day, with the series and metrics it keeps now, unless nothing
    /// changed since the last count.
    fn count(&mut self, project: i64, capped: Capped) {
        let (Some(day), Some(p)) = (self.day, self.projects.get_mut(&project)) else {
            return;
        };
        let now = (p.series.today.len() as u64, p.names.today.len() as u64);
        if now.0 <= p.counted.0 && now.1 <= p.counted.1 && capped == Capped::default() {
            return;
        }
        p.counted = (p.counted.0.max(now.0), p.counted.1.max(now.1));
        let d = self.days.entry((day, project)).or_default();
        d.series = d.series.max(now.0);
        d.names = d.names.max(now.1);
        d.overflow += capped.folded;
        d.refused += capped.refused;
    }

    /// A series of yesterday, `None` for an overflow series, which keeps
    /// only its metric. What does not fit the book's bytes is left out,
    /// and a series whose metric did not fit with it.
    pub(super) fn remember(&mut self, project: i64, metric: &[u8], ident: Option<Ident>) {
        let Self {
            projects,
            bytes,
            spare,
            limit,
            ..
        } = self;
        let cost = name_cost(metric);
        let known = projects
            .get(&project)
            .is_some_and(|p| p.names.yesterday.contains(metric));
        if !known && *bytes + cost > *limit {
            return;
        }
        let p = projects.entry(project).or_default();
        if !known {
            p.names.yesterday.insert(metric.into());
            *bytes += cost;
            *spare += cost;
        }
        if let Some(ident) = ident
            && *bytes + SERIES_BYTES <= *limit
            && p.series.yesterday.insert(ident)
        {
            *bytes += SERIES_BYTES;
            *spare += SERIES_BYTES;
        }
    }

    /// A series of today, kept whatever the cap says now: it was kept
    /// before the start. It takes room as a live one does, evicting
    /// yesterday's not seen today when the book is over its bytes; what
    /// finds no room is left out.
    pub(super) fn replay(&mut self, project: i64, metric: &[u8], ident: Option<Ident>) {
        self.replay_one(project, metric, ident);
        self.evict();
    }

    fn replay_one(&mut self, project: i64, metric: &[u8], ident: Option<Ident>) {
        let Self {
            projects,
            bytes,
            spare,
            limit,
            ..
        } = self;
        let p = projects.entry(project).or_default();
        if !p.names.today.contains(metric) {
            let cost = name_cost(metric);
            if !room(*bytes, *spare, *limit, cost) {
                return;
            }
            take(bytes, spare, p.names.yesterday.contains(metric), cost);
            p.names.enter(metric.into());
        }
        if let Some(ident) = ident
            && !p.series.today.contains(&ident)
            && room(*bytes, *spare, *limit, SERIES_BYTES)
        {
            take(
                bytes,
                spare,
                p.series.yesterday.contains(&ident),
                SERIES_BYTES,
            );
            p.series.enter(ident);
        }
    }
}

/// Whether the book has room for an entry of `cost` bytes into today's:
/// its bytes less the spare bytes a full book may evict stay within
/// `limit`. One rule for yesterday's and new ones, as one of yesterday's
/// moved into today's can no longer be evicted either, so a commit can
/// always evict the book back within its bytes, whatever the order.
fn room(bytes: usize, spare: usize, limit: usize, cost: usize) -> bool {
    bytes + cost <= limit + spare
}

/// Charges an entry of `cost` bytes into today's: one of yesterday's
/// leaves the spare bytes, a new one adds to the book's.
fn take(bytes: &mut usize, spare: &mut usize, old: bool, cost: usize) {
    if old {
        *spare -= cost;
    } else {
        *bytes += cost;
    }
}

/// Adds the sketches a batch counted to those of `p`, each new metric and
/// key while it fits both `room`, the bytes the book has left, and the
/// project's [`SKETCH_BUDGET`]. Returns the bytes added.
fn add_sketches(
    p: &mut Project,
    sketch: HashMap<Metric, Vec<(Box<str>, u128)>>,
    room: usize,
) -> usize {
    let mut added = 0;
    let fits = |p: &Project, added: usize, cost: usize| {
        added + cost <= room && p.sketch_bytes + cost <= SKETCH_BUDGET
    };
    for (metric, keys) in sketch {
        if !p.sketches.contains_key(&metric) {
            let cost = SKETCH_BYTES + metric.len();
            if !fits(p, added, cost) {
                continue;
            }
            p.sketches.insert(metric.clone(), Vec::new());
            p.sketch_bytes += cost;
            added += cost;
        }
        for (k, bits) in keys {
            let cost = SKETCH_BYTES + k.len();
            let fit = fits(p, added, cost);
            let Some(have) = p.sketches.get_mut(&metric) else {
                break;
            };
            if let Some((_, b)) = have.iter_mut().find(|(h, _)| *h == k) {
                *b |= bits;
            } else if have.len() < SKETCH_KEYS && fit {
                have.push((k, bits));
                p.sketch_bytes += cost;
                added += cost;
            }
        }
    }
    added
}
