//! Folding the rows of a `metric_stats` read into its groups' steps and
//! totals: sums, counts, extremes and merged buckets as they come, and
//! `last` from each series' latest fresh reading once every row is in.
//! A group holds only the steps it has rows in, and its buckets' merge
//! only once a row brings some. The rows of the day being read are kept
//! apart, so a day the budget cuts is left out whole, and the steps
//! before the cut are left out too. Groups past the limit add into
//! `other`. See "Queries" under "Metrics" in docs/design.md.

use super::{Agg, Group, GroupKey, NARROW, Pick, Plan, Reading, Stats};
use crate::metrics::{
    Kind,
    hist::{Bound, Grid, PIECES},
    read::{HOUR, Matched, refuse},
    row::{Picked, Row, pick},
};
use acc::{Acc, Value};
use anyhow::Result;
use std::{cmp::Ordering, collections::HashMap, mem};

#[path = "stats_acc.rs"]
mod acc;

/// The pieces of buckets a read's percentiles hold: those of the days
/// kept and of the day being read, each merge's own, so a row counts in
/// its step's merge and its total's alike. A day kept gives back what
/// its merges share with the older ones, a day left out all of its own.
#[derive(Debug)]
struct Pieces {
    /// Whether the read merges buckets: a percentile's.
    on: bool,
    /// The most it may hold: [`PIECES`] but in a test.
    limit: usize,
    main: usize,
    day: usize,
}

/// A series' latest reading as `last` orders them: the later `last_at`,
/// then a staleness marker, then the larger value.
#[derive(Debug, Clone, Copy)]
struct Latest {
    /// Unix milliseconds.
    at: i64,
    /// `None` for a staleness marker.
    value: Option<f64>,
}

impl Latest {
    fn key(self) -> (i64, bool, u64) {
        let v = self.value.unwrap_or(f64::NEG_INFINITY);
        let bits = v.to_bits() ^ (((v.to_bits() >> 63) * u64::MAX) | (1 << 63));
        (self.at, self.value.is_none(), bits)
    }

    fn later(a: Option<Self>, b: Self) -> Self {
        match a {
            Some(a) if a.key() >= b.key() => a,
            _ => b,
        }
    }
}

/// A series' latest reading of a slot, with what the read makes of it.
#[derive(Debug, Clone, Copy)]
struct Seen {
    pick: Pick,
    latest: Latest,
}

/// One group as the read folds it: only the steps it has rows in.
#[derive(Debug, Default)]
struct Cells {
    total: Acc,
    steps: HashMap<u32, Acc>,
    /// `last` by step, the readings of its series added.
    last: HashMap<u32, f64>,
    /// The exemplar picked by step, so a cut can leave out a step's own.
    exemplars: HashMap<u32, Picked>,
}

impl Cells {
    /// Adds `other`; the pieces their merges shared.
    fn absorb(&mut self, other: Self, kind: Kind) -> usize {
        let mut shared = self.total.absorb(other.total);
        for (slot, acc) in other.steps {
            shared += self.steps.entry(slot).or_default().absorb(acc);
        }
        for (slot, v) in other.last {
            *self.last.entry(slot).or_default() += v;
        }
        for (slot, p) in other.exemplars {
            self.pick(kind, slot, Some(p));
        }
        shared
    }

    /// Keeps `p` as the exemplar of `slot` when it is picked over the one
    /// there.
    fn pick(&mut self, kind: Kind, slot: u32, p: Option<Picked>) {
        if let Some(p) = pick(kind, self.exemplars.get(&slot).copied(), p) {
            self.exemplars.insert(slot, p);
        }
    }

    /// The exemplar picked over the steps kept.
    fn exemplar(&self, kind: Kind) -> Option<Picked> {
        (self.exemplars.values()).fold(None, |a, p| pick(kind, a, Some(*p)))
    }
}

/// The rows of a read, or of the day being read.
#[derive(Debug, Default)]
struct Layer {
    groups: HashMap<u32, Cells>,
    /// For `last`: each series' latest reading by slot, -1 before `from`.
    latest: HashMap<(u32, i64), Seen>,
    /// By step and gauge series: its minute rows with more than one
    /// writer, and its minute rows, in the last hour of the range.
    writers: HashMap<(u32, u32), (u64, u64)>,
    /// By step: the most writers of a minute row in the last hour.
    most_writers: HashMap<u32, u64>,
    /// By step: the rows folded, and the overflow series' rows.
    counts: HashMap<u32, (u64, u64)>,
}

impl Layer {
    /// Adds `other`; the pieces their merges shared.
    fn absorb(&mut self, other: Self, kind: Kind) -> usize {
        let mut shared = 0;
        for (g, cells) in other.groups {
            shared += self.groups.entry(g).or_default().absorb(cells, kind);
        }
        for (key, seen) in other.latest {
            let best = self.latest.get(&key).map(|s| s.latest);
            let latest = Latest::later(best, seen.latest);
            self.latest.insert(key, Seen { latest, ..seen });
        }
        for (key, (multi, rows)) in other.writers {
            let w = self.writers.entry(key).or_default();
            (w.0, w.1) = (w.0 + multi, w.1 + rows);
        }
        for (slot, most) in other.most_writers {
            let m = self.most_writers.entry(slot).or_default();
            *m = (*m).max(most);
        }
        for (slot, (rows, overflow)) in other.counts {
            let c = self.counts.entry(slot).or_default();
            (c.0, c.1) = (c.0 + rows, c.1 + overflow);
        }
        shared
    }
}

/// A read's rows, folded.
pub struct Fold {
    agg: Agg,
    kind: Kind,
    from: i64,
    to: i64,
    /// The width of a step, the whole range for `none`.
    width: i64,
    /// The steps, 1 for `none`, 0 for a range without a closed step.
    slots: i64,
    whole: bool,
    /// Where the minute rows that say `shared` and `writers` begin.
    shared_from: i64,
    main: Layer,
    day: Layer,
    pieces: Pieces,
    /// The first step kept: those before it a cut left half read. For
    /// `none` 1 when a cut left nothing whole.
    kept: u32,
    /// Where the answer is whole from: `from` but after a cut.
    kept_at: i64,
    /// Overflow series that only carry a `last` reading in.
    carried: u64,
    /// The accumulators made, a test's measure of the memory a read takes.
    pub made: usize,
}

impl Fold {
    pub fn new(agg: Agg, kind: Kind, plan: &Plan) -> Self {
        let span = plan.to.saturating_sub(plan.from).max(0);
        let width = plan.step.unwrap_or(span).max(1);
        Self {
            agg,
            kind,
            from: plan.from,
            to: plan.to,
            width,
            slots: span / width,
            whole: plan.step.is_none(),
            shared_from: plan.to.saturating_sub(HOUR).max(plan.from),
            main: Layer::default(),
            day: Layer::default(),
            pieces: Pieces {
                on: agg.quantile().is_some(),
                limit: PIECES,
                main: 0,
                day: 0,
            },
            kept: 0,
            kept_at: plan.from,
            carried: 0,
            made: 0,
        }
    }

    /// The fold with a budget of `limit` pieces, for a test.
    #[cfg(test)]
    pub fn with_pieces(mut self, limit: usize) -> Self {
        self.pieces.limit = limit;
        self
    }

    /// The pieces the read holds, for a test.
    #[cfg(test)]
    pub fn pieces(&self) -> usize {
        self.pieces.main + self.pieces.day
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Where the minute rows that say `shared` and `writers` begin.
    pub fn shared_from(&self) -> i64 {
        self.shared_from
    }

    /// Adds a row of global series `series`, its buckets on `grid`; a
    /// `minute` row counts its writers. Refused with "narrow it" when the
    /// row's buckets could take the read past its pieces.
    pub fn add(
        &mut self,
        series: u32,
        p: Pick,
        m: &Matched,
        grid: Option<Grid<'_>>,
        minute: bool,
    ) -> Result<()> {
        let slot = (m.at - self.from).div_euclid(self.width);
        if self.agg == Agg::Last
            && let Some(at) = m.row.last_at
        {
            let read = Latest {
                at,
                value: m.row.last,
            };
            let key = (series, slot.max(-1));
            let best = self.day.latest.get(&key).map(|s| s.latest);
            let latest = Latest::later(best, read);
            self.day.latest.insert(key, Seen { pick: p, latest });
        }
        let (true, Ok(slot)) = ((self.from..self.to).contains(&m.at), u32::try_from(slot)) else {
            return Ok(());
        };
        self.day.counts.entry(slot).or_default().1 += u64::from(p.overflow);
        let Some(g) = p.group else { return Ok(()) };
        if minute {
            self.writer(series, &m.row, m.at);
        }
        let merge = self.pieces.on && grid.is_some() && m.row.count > 0;
        let accs = if self.whole { 1 } else { 2 };
        let cost = if merge { m.row.buckets.len() * accs } else { 0 };
        let pieces = &mut self.pieces;
        if pieces.main + pieces.day + cost > pieces.limit {
            return refuse(format!(
                "a percentile past {} pieces of buckets: {NARROW}",
                pieces.limit
            ));
        }
        let Self { day, made, .. } = self;
        day.counts.entry(slot).or_default().0 += 1;
        let cells = day.groups.entry(g).or_insert_with(|| {
            *made += 1;
            Cells::default()
        });
        cells.pick(self.kind, slot, m.row.exemplar);
        if self.agg == Agg::Last {
            return Ok(());
        }
        let on = pieces.on;
        if !self.whole {
            let acc = cells.steps.entry(slot).or_insert_with(|| {
                *made += 1;
                Acc::default()
            });
            pieces.day += acc.add(&m.row, grid, on);
        }
        pieces.day += cells.total.add(&m.row, grid, on);
        Ok(())
    }

    /// Counts a gauge's minute row at `at` towards `shared` and `writers`
    /// when it is in the last hour of the range.
    pub fn writer(&mut self, series: u32, row: &Row, at: i64) {
        if self.kind != Kind::Gauge || !(self.shared_from..self.to).contains(&at) {
            return;
        }
        let Ok(slot) = u32::try_from((at - self.from).div_euclid(self.width)) else {
            return;
        };
        let w = self.day.writers.entry((slot, series)).or_default();
        w.0 += u64::from(row.writers > 1);
        w.1 += 1;
        let most = self.day.most_writers.entry(slot).or_default();
        *most = (*most).max(row.writers);
    }

    /// Keeps the day read whole.
    pub fn commit_day(&mut self) {
        let day = mem::take(&mut self.day);
        let shared = self.main.absorb(day, self.kind);
        let p = &mut self.pieces;
        p.main = (p.main + p.day).saturating_sub(shared);
        p.day = 0;
    }

    /// Leaves out the day the budget cut, and gives back its pieces.
    pub fn drop_day(&mut self) {
        self.day = Layer::default();
        self.pieces.day = 0;
    }

    /// Keeps the answer whole from `at`, where a cut leaves it: a step's
    /// start for a stepped read, whose steps before it the cut left half
    /// read. `none` keeps its rows, all after the cut day, and divides a
    /// rate by the seconds from `at`; at `to` it keeps nothing.
    pub fn keep_from(&mut self, at: i64) {
        if at <= self.from {
            return;
        }
        let kept = if self.whole {
            i64::from(at >= self.to)
        } else {
            (at - self.from) / self.width
        };
        self.kept = u32::try_from(kept).unwrap_or(u32::MAX);
        self.kept_at = if self.whole {
            at.min(self.to)
        } else {
            (self.from.saturating_add(kept.saturating_mul(self.width))).min(self.to)
        };
    }

    /// Leaves out of the groups the steps before [`Fold::kept`], with
    /// their exemplars, and their totals then of the steps left.
    fn keep(&mut self) {
        if self.kept == 0 {
            return;
        }
        let kept = self.kept;
        let last = self.agg == Agg::Last;
        for c in self.main.groups.values_mut() {
            c.steps.retain(|slot, _| *slot >= kept);
            c.exemplars.retain(|slot, _| *slot >= kept);
            if !last {
                c.total = Acc::of_steps(c.steps.values());
            }
        }
    }

    /// Each group's `last` by slot: each series counts at a slot's end
    /// with its latest reading at or before it, when that is no
    /// staleness marker and was read within [`super::FRESH`] of the end.
    /// An overflow series that only carries a reading in counts once in
    /// `overflow`.
    fn lasts(&mut self) {
        let mut all: Vec<_> = self.main.latest.drain().collect();
        all.sort_unstable_by_key(|(key, _)| *key);
        let kept = i64::from(self.kept);
        for run in all.chunk_by(|a, b| a.0.0 == b.0.0) {
            let pick = run[0].1.pick;
            let inside = run.iter().any(|((_, slot), _)| *slot >= kept);
            let (mut carry, mut k, mut slot) = (None, 0, run[0].0.1.max(0));
            let mut counted = false;
            while slot < self.slots {
                while k < run.len() && run[k].0.1 <= slot {
                    carry = Some(Latest::later(carry, run[k].1.latest));
                    k += 1;
                }
                let end = self.from + (slot + 1) * self.width;
                let fresh = carry.filter(|c| c.at >= (end - super::FRESH) * 1_000);
                match fresh.and_then(|c| c.value) {
                    Some(_) if slot < kept => slot += 1,
                    Some(v) => {
                        counted = true;
                        if let (Some(g), Ok(at)) = (pick.group, u32::try_from(slot)) {
                            let made = &mut self.made;
                            let cells = self.main.groups.entry(g).or_insert_with(|| {
                                *made += 1;
                                Cells::default()
                            });
                            *cells.last.entry(at).or_default() += v;
                        }
                        slot += 1;
                    }
                    None if k < run.len() => slot = run[k].0.1.max(slot + 1),
                    None => break,
                }
            }
            self.carried += u64::from(pick.overflow && counted && !inside);
        }
    }

    /// A group's total, `None` for a gap: of the last step for `last`.
    fn total(&self, c: &Cells) -> Value {
        if self.agg == Agg::Last {
            let last = u32::try_from(self.slots - 1).ok()?;
            return c.last.get(&last).map(|v| (*v, Bound::Exact));
        }
        c.total.value(self.agg, self.kind, self.to - self.kept_at)
    }

    /// A group's values by step, in order.
    fn values(&self, c: &Cells) -> Vec<Reading> {
        if self.whole {
            return Vec::new();
        }
        let mut out: Vec<(u32, (f64, Bound))> = if self.agg == Agg::Last {
            (c.last.iter())
                .map(|(s, v)| (*s, (*v, Bound::Exact)))
                .collect()
        } else {
            (c.steps.iter())
                .filter_map(|(s, a)| Some((*s, a.value(self.agg, self.kind, self.width)?)))
                .collect()
        };
        out.sort_unstable_by_key(|(s, _)| *s);
        (out.into_iter())
            .map(|(s, (value, bound))| Reading {
                at: self.from + i64::from(s) * self.width,
                value,
                bound,
            })
            .collect()
    }

    /// Whether a group without a total has a value: a group with
    /// neither is left out.
    fn any_value(&self, c: &Cells) -> bool {
        match self.agg {
            Agg::Last => !c.last.is_empty(),
            _ => (c.steps.values()).any(|a| a.value(self.agg, self.kind, self.width).is_some()),
        }
    }

    /// The answer: groups with a value by total, largest first, past
    /// `limit` added into `other`, with the read's counts. The caller
    /// fills in the name, the metric and the cut.
    pub fn answer(mut self, keys: &[GroupKey], limit: usize) -> Stats {
        self.commit_day();
        self.keep();
        if self.agg == Agg::Last {
            self.lasts();
        }
        let groups = mem::take(&mut self.main.groups);
        let mut stats = self.stats(groups.values());
        let mut list: Vec<(u32, Cells, Value)> = (groups.into_iter())
            .filter_map(|(g, c)| {
                let total = self.total(&c);
                (total.is_some() || self.any_value(&c)).then_some((g, c, total))
            })
            .collect();
        let key = |g: u32| &keys[g as usize];
        list.sort_by(|a, b| by_total(a.2, b.2).then_with(|| key(a.0).cmp(key(b.0))));
        let rest = list.split_off(list.len().min(limit));
        let other = (!rest.is_empty()).then(|| {
            let mut other = Cells::default();
            for (_, c, _) in rest {
                other.absorb(c, self.kind);
            }
            other
        });
        let mut bounds = Vec::new();
        for (g, c, total) in &list {
            stats
                .groups
                .push(self.group(key(*g).clone(), c, *total, &mut bounds));
        }
        if let Some(other) = &other {
            let total = self.total(other);
            stats.other = Some(self.group(Vec::new(), other, total, &mut bounds));
        }
        let with = |b: Bound| {
            if bounds.contains(&b) {
                vec![self.agg]
            } else {
                Vec::new()
            }
        };
        (stats.at_least, stats.at_most, stats.unbounded) = (
            with(Bound::AtLeast),
            with(Bound::AtMost),
            with(Bound::Unbounded),
        );
        stats
    }

    fn group(&self, key: GroupKey, c: &Cells, total: Value, bounds: &mut Vec<Bound>) -> Group {
        let values = self.values(c);
        bounds.extend(values.iter().map(|r| r.bound));
        bounds.extend(total.map(|t| t.1));
        Group {
            key,
            total: total.map(|(value, bound)| Reading {
                at: self.from,
                value,
                bound,
            }),
            values,
            exemplar: c.exemplar(self.kind).map(|p| p.exemplar),
        }
    }

    /// The answer's counts, from every group read, with a value or not.
    fn stats<'a>(&self, all: impl Iterator<Item = &'a Cells>) -> Stats {
        let (mut explicit, mut counted, mut no_buckets, mut over) = (false, false, 0, 0);
        for c in all {
            if let Some(m) = &c.total.merge {
                explicit |= m.explicit();
                counted |= m.count() > 0;
                no_buckets += m.no_buckets();
                over += m.over_budget();
            }
            let steps = c.steps.values().filter_map(|a| a.merge.as_ref());
            over += steps.map(|m| m.over_budget()).sum::<u64>();
        }
        let main = &self.main;
        let kept = |slot: &u32| *slot >= self.kept;
        let mut writers: HashMap<u32, (u64, u64)> = HashMap::new();
        for (&(_, series), &(multi, rows)) in main.writers.iter().filter(|(k, _)| kept(&k.0)) {
            let w = writers.entry(series).or_default();
            (w.0, w.1) = (w.0 + multi, w.1 + rows);
        }
        let shared = writers.values().any(|&(multi, rows)| 2 * multi > rows);
        let most = main.most_writers.iter().filter(|(s, _)| kept(s));
        let most_writers = most.map(|(_, w)| *w).max().unwrap_or(0);
        let (mut rows, mut overflow) = (0, self.carried);
        for (_, c) in main.counts.iter().filter(|(slot, _)| **slot >= self.kept) {
            (rows, overflow) = (rows + c.0, overflow + c.1);
        }
        Stats {
            name: String::new(),
            kind: Some(self.kind),
            unit: String::new(),
            agg: self.agg,
            from: self.from,
            to: self.to,
            step: (!self.whole).then_some(self.width),
            groups: Vec::new(),
            other: None,
            series: 0,
            rows,
            partial: over > 0,
            unscanned_to: None,
            overflow,
            shared,
            writers: most_writers,
            from_buckets: match (explicit, counted) {
                (true, _) => Some("explicit"),
                (false, true) => Some("log"),
                _ => None,
            },
            no_buckets,
            skipped: 0,
            at_least: Vec::new(),
            at_most: Vec::new(),
            unbounded: Vec::new(),
        }
    }
}

/// Larger totals first, groups without one last.
fn by_total(a: Value, b: Value) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => b.0.total_cmp(&a.0),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[cfg(test)]
#[path = "stats_fold_tests.rs"]
mod tests;
