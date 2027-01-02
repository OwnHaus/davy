//! Percentiles over merged histogram rows. Every row reads as intervals
//! with a count each, its buckets' intervals clamped to the row's min and
//! max where it has them. The merged distribution is linear within each
//! interval, and a percentile is where it crosses the rank. An open end
//! without a min or a max is a mass at its finite edge, and an answer it
//! may lie beyond says "at least" or "at most". See "Histograms" under "Metrics" in
//! docs/design.md.

use super::Grid;
use anyhow::{Result, bail};
use std::{cmp::Ordering, collections::HashMap, hash::RandomState};

/// What a percentile's value says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// The value, interpolated within its interval.
    Exact,
    /// At least the value: a mass at an open upper end, a highest
    /// interval without a max, is counted at or below it, and its values
    /// may lie above.
    AtLeast,
    /// At most the value: a mass at an open lower end, a lowest interval
    /// without a min, lies at or above it, and its values may lie below.
    AtMost,
    /// Both at once: open ends on each side leave the value unbounded
    /// either way, so it is only where the known buckets put it.
    Unbounded,
}

impl Bound {
    fn of(at_least: bool, at_most: bool) -> Self {
        match (at_least, at_most) {
            (false, false) => Self::Exact,
            (true, false) => Self::AtLeast,
            (false, true) => Self::AtMost,
            (true, true) => Self::Unbounded,
        }
    }
}

/// A percentile of merged rows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quantile {
    pub value: f64,
    pub bound: Bound,
}

/// A spread narrower than this, relative to its magnitude, is a mass at
/// its low end: its density would be too large to sum with others. So a
/// row clamped to a narrow spread just under its max may answer up to
/// this share of its magnitude below the max.
const POINT: f64 = 1e-9;

/// A spread whose half width is under this is a mass at its low end
/// whatever its magnitude: a count over a narrower one could be past the
/// largest double, as a count of 1 over half of 1e-310 is.
const FLOOR: f64 = 1e-200;

/// The distinct pieces a [`Merge`] holds unless given another budget.
/// Each costs about 131 bytes between its map entry and the sweep's
/// spread, close and tree leaves, so this is at most about 390 MB.
pub const PIECES: usize = 3_000_000;

#[derive(Debug, Clone, Copy)]
enum Piece {
    /// A count spread evenly over `[lo, hi]`, `lo < hi`, both finite.
    Spread { lo: f64, hi: f64, count: f64 },
    /// A count at one value.
    Mass { at: f64, count: f64, bound: Bound },
}

/// Histogram rows merged, of one series or many, with any bounds. Equal
/// pieces are kept once with their counts summed: rows on one grid share
/// their inner buckets, and only the buckets clamped to a row's own min
/// or max stay apart. The maps hash with SipHash keyed at random for
/// each merge, so rows cannot be made to collide without the key.
#[derive(Debug)]
pub struct Merge {
    /// Spreads by the bits of their low and high end.
    spreads: HashMap<(u64, u64), f64, RandomState>,
    /// Masses by the bits of their value and [`order`] of their bound.
    masses: HashMap<(u64, u8), f64, RandomState>,
    total: u64,
    explicit: bool,
    no_buckets: u64,
    budget: usize,
    over_budget: u64,
}

impl Default for Merge {
    fn default() -> Self {
        Self::with_budget(PIECES)
    }
}

impl Merge {
    pub fn new() -> Self {
        Self::default()
    }

    /// A merge that holds at most `pieces` distinct pieces: a row that
    /// could take it past them is refused and counted in
    /// [`Merge::over_budget`].
    pub fn with_budget(pieces: usize) -> Self {
        Self {
            spreads: HashMap::default(),
            masses: HashMap::default(),
            total: 0,
            explicit: false,
            no_buckets: 0,
            budget: pieces,
            over_budget: 0,
        }
    }

    /// Adds a row of `count` values with its `buckets`, counted against
    /// `grid`, and the row's `min` and `max` when it has them; a min or a
    /// max that is not finite is none. A row of no values adds nothing. A
    /// row without buckets, or whose one bucket is open at both ends with
    /// neither, is counted in [`Merge::no_buckets`]. Refused, adding
    /// nothing, when an index is past the grid or the buckets do not add
    /// up to `count`. A row whose buckets could take the merge past its
    /// budget of pieces adds nothing and is counted in
    /// [`Merge::over_budget`], so a read can say it is partial.
    pub fn add(
        &mut self,
        grid: Grid<'_>,
        count: u64,
        buckets: &[(u32, u64)],
        min: Option<f64>,
        max: Option<f64>,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        debug_assert!(
            match grid {
                Grid::Explicit(b) => b.windows(2).all(|w| w[0] < w[1]),
                Grid::Log => true,
            },
            "explicit bounds increase, as Bounds::new makes them"
        );
        let min = min.filter(|m| m.is_finite());
        let max = max.filter(|m| m.is_finite());
        let mut total = 0u64;
        let mut open = false;
        let mut any = false;
        for &(index, n) in buckets {
            let Some((lo, hi)) = grid.interval(index) else {
                bail!("bucket {index} is past the row's bounds");
            };
            match piece(lo, hi, float(n), min, max) {
                _ if n == 0 => {}
                Some(_) => any = true,
                None => open = true,
            }
            let Some(sum) = total.checked_add(n) else {
                bail!("bucket counts past u64");
            };
            total = sum;
        }
        if !buckets.is_empty() && total != count {
            bail!("bucket counts add up to {total}, not the row's count {count}");
        }
        if open || !any {
            self.no_buckets += 1;
            return Ok(());
        }
        if self.pieces().saturating_add(buckets.len()) > self.budget {
            self.over_budget += 1;
            return Ok(());
        }
        self.explicit |= matches!(grid, Grid::Explicit(_));
        self.total = self.total.saturating_add(total);
        for &(index, n) in buckets {
            let Some((lo, hi)) = grid.interval(index).filter(|_| n > 0) else {
                continue;
            };
            match piece(lo, hi, float(n), min, max) {
                Some(Piece::Spread { lo, hi, count }) => {
                    *self.spreads.entry((bits(lo), bits(hi))).or_default() += count;
                }
                Some(Piece::Mass { at, count, bound }) => {
                    *self.masses.entry((bits(at), order(bound))).or_default() += count;
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Adds every row `other` holds, as if each had been added here, so
    /// the merges of a read's groups add up to the merge of their rows.
    /// Refused as a whole and counted in [`Merge::over_budget`], with the
    /// rows `other` refused, when its pieces could take this one past its
    /// budget.
    pub fn absorb(&mut self, other: &Self) {
        self.no_buckets += other.no_buckets;
        self.over_budget += other.over_budget;
        if self.pieces().saturating_add(other.pieces()) > self.budget {
            self.over_budget += 1;
            return;
        }
        self.explicit |= other.explicit;
        self.total = self.total.saturating_add(other.total);
        for (k, v) in &other.spreads {
            *self.spreads.entry(*k).or_default() += v;
        }
        for (k, v) in &other.masses {
            *self.masses.entry(*k).or_default() += v;
        }
    }

    /// Counts a row without buckets: it answers `count`, `sum` and `avg`
    /// but no percentile.
    pub fn add_no_buckets(&mut self) {
        self.no_buckets += 1;
    }

    /// The values counted in buckets.
    pub fn count(&self) -> u64 {
        self.total
    }

    /// Whether any row had explicit buckets, so a percentile is as coarse
    /// as they are.
    pub fn explicit(&self) -> bool {
        self.explicit
    }

    /// Rows that had no buckets to read a percentile from.
    pub fn no_buckets(&self) -> u64 {
        self.no_buckets
    }

    /// Rows refused as they could take the merge past its budget of
    /// pieces; a percentile reads the rows before them only.
    pub fn over_budget(&self) -> u64 {
        self.over_budget
    }

    /// The distinct pieces held.
    pub fn pieces(&self) -> usize {
        self.spreads.len() + self.masses.len()
    }

    /// The percentile `q`, from 0 exclusive to 1, or `None` without a
    /// value counted in buckets. See [`Merge::percentiles`].
    pub fn percentile(&self, q: f64) -> Option<Quantile> {
        self.percentiles(&[q])[0]
    }

    /// The percentiles `qs`, each from 0 exclusive to 1, in one sweep, or
    /// `None` for one out of range or without a value counted in buckets.
    /// The sweep holds the density of every open spread in a sum tree
    /// whose sums are added afresh from their leaves when a spread opens
    /// or closes, so a small density is never lost against a large one
    /// added and taken away before it. An answer at or past a mass "at
    /// least" is [`Bound::AtLeast`], one with a mass "at most" still
    /// ahead [`Bound::AtMost`], and one with both [`Bound::Unbounded`].
    /// The 100th percentile is the highest value.
    pub fn percentiles(&self, qs: &[f64]) -> Vec<Option<Quantile>> {
        self.sweep(qs).0
    }

    /// [`Merge::percentiles`] and the steps the sweep took, events and
    /// sums, which grow as the pieces times their logarithm.
    fn sweep(&self, qs: &[f64]) -> (Vec<Option<Quantile>>, u64) {
        let mut answers = vec![None; qs.len()];
        if self.total == 0 {
            return (answers, 0);
        }
        let mut sweep = Sweep::new(self);
        let top = sweep.top();
        let total = float(self.total);
        let mut ranks: Vec<(f64, usize)> = Vec::with_capacity(qs.len());
        for (i, &q) in qs.iter().enumerate() {
            if q.total_cmp(&1.0).is_eq() {
                answers[i] = Some(top);
            } else if q > 0.0 && q < 1.0 {
                ranks.push((q * total, i));
            }
        }
        ranks.sort_by(|a, b| a.0.total_cmp(&b.0));
        sweep.run(&ranks, &mut answers);
        // The sums of shares can fall a rounding short of the total, so a
        // rank near it may be left uncrossed: it is the highest value.
        for &(_, i) in &ranks {
            answers[i].get_or_insert(top);
        }
        (answers, sweep.steps)
    }
}

/// The bits of `x` with -0 as 0, so equal values are one key.
fn bits(x: f64) -> u64 {
    (x + 0.0).to_bits()
}

/// `x` as a key that sorts as [`f64::total_cmp`] does.
fn sorting(x: f64) -> u64 {
    let bits = x.to_bits();
    if bits >> 63 == 1 {
        !bits
    } else {
        bits | 1 << 63
    }
}

/// Where a mass with `bound` goes among others at its value: one "at
/// most" it first and one "at least" it last.
fn order(bound: Bound) -> u8 {
    match bound {
        Bound::AtMost => 0,
        Bound::Exact | Bound::Unbounded => 1,
        Bound::AtLeast => 2,
    }
}

fn bound(order: u8) -> Bound {
    match order {
        0 => Bound::AtMost,
        2 => Bound::AtLeast,
        _ => Bound::Exact,
    }
}

/// The pieces as a sweep by value: spreads by their low end, which is
/// also their slot in the tree, their closes by their high end, and
/// masses by value and [`order`].
struct Sweep {
    /// Low end, high end and density, the count over half the width.
    spreads: Vec<(f64, f64, f64)>,
    closes: Vec<(f64, usize)>,
    masses: Vec<(f64, f64, Bound)>,
    tree: Tree,
    steps: u64,
}

impl Sweep {
    fn new(merge: &Merge) -> Self {
        let mut spreads: Vec<(f64, f64, f64)> = merge
            .spreads
            .iter()
            .map(|(&(lo, hi), &count)| {
                let (lo, hi) = (f64::from_bits(lo), f64::from_bits(hi));
                let density = count / (hi * 0.5 - lo * 0.5);
                debug_assert!(
                    density.is_finite() && density > 0.0,
                    "{count} over [{lo}, {hi}]"
                );
                (lo, hi, density)
            })
            .collect();
        // By both ends, which are distinct for each spread, so the slots
        // and with them the sums do not hang on the hash's order.
        spreads.sort_unstable_by_key(|s| (sorting(s.0), sorting(s.1)));
        let mut closes: Vec<(f64, usize)> = spreads
            .iter()
            .enumerate()
            .map(|(slot, s)| (s.1, slot))
            .collect();
        closes.sort_unstable_by_key(|c| (sorting(c.0), c.1));
        let mut masses: Vec<(f64, f64, Bound)> = merge
            .masses
            .iter()
            .map(|(&(at, order), &count)| (f64::from_bits(at), count, bound(order)))
            .collect();
        masses.sort_unstable_by_key(|m| (sorting(m.0), order(m.2)));
        let tree = Tree::new(spreads.len());
        Self {
            spreads,
            closes,
            masses,
            tree,
            steps: 0,
        }
    }

    /// The highest value: at least when any mass is "at least", at most
    /// when a mass "at most" lies at it.
    fn top(&self) -> Quantile {
        let spread = self.closes.last().map_or(f64::NEG_INFINITY, |c| c.0);
        let mass = self.masses.last().map_or(f64::NEG_INFINITY, |m| m.0);
        let value = spread.max(mass);
        let at_least = self.masses.iter().any(|m| m.2 == Bound::AtLeast);
        let at_most = self
            .masses
            .iter()
            .any(|m| m.2 == Bound::AtMost && m.0.total_cmp(&value).is_eq());
        Quantile {
            value,
            bound: Bound::of(at_least, at_most),
        }
    }

    /// The next value where something starts or ends, past the cursors.
    fn next(&self, at: (usize, usize, usize)) -> Option<f64> {
        let open = self.spreads.get(at.0).map(|s| s.0);
        let close = self.closes.get(at.1).map(|c| c.0);
        let mass = self.masses.get(at.2).map(|m| m.0);
        [open, close, mass]
            .into_iter()
            .flatten()
            .min_by(f64::total_cmp)
    }

    /// Answers `ranks`, sorted, into `answers` by their index.
    fn run(&mut self, ranks: &[(f64, usize)], answers: &mut [Option<Quantile>]) {
        let mut cursor = (0, 0, 0);
        let mut k = 0;
        let mut seen = 0.0;
        let mut at_least = false;
        let mut at_most_ahead = self.masses.iter().filter(|m| m.2 == Bound::AtMost).count();
        let mut at = f64::NEG_INFINITY;
        let mut dirty = Vec::new();
        while k < ranks.len() {
            let Some(next) = self.next(cursor) else {
                break;
            };
            self.steps += 1;
            let density = self.tree.total();
            let gain = if density > 0.0 {
                density * (next * 0.5 - at * 0.5)
            } else {
                0.0
            };
            if gain > 0.0 {
                while let Some(&(rank, i)) = ranks.get(k).filter(|r| seen + gain >= r.0) {
                    let t = ((rank - seen) / gain).clamp(0.0, 1.0);
                    answers[i] = Some(Quantile {
                        value: (at * (1.0 - t) + next * t).clamp(at, next),
                        bound: Bound::of(at_least, at_most_ahead > 0),
                    });
                    k += 1;
                }
                seen += gain;
            }
            at = next;
            while let Some(&(_, count, bound)) = self
                .masses
                .get(cursor.2)
                .filter(|m| m.0.total_cmp(&at).is_eq())
            {
                cursor.2 += 1;
                self.steps += 1;
                at_most_ahead -= usize::from(bound == Bound::AtMost);
                at_least |= bound == Bound::AtLeast;
                seen += count;
                let at_most = at_most_ahead > 0 || bound == Bound::AtMost;
                while let Some(&(_, i)) = ranks.get(k).filter(|r| seen >= r.0) {
                    answers[i] = Some(Quantile {
                        value: at,
                        bound: Bound::of(at_least, at_most),
                    });
                    k += 1;
                }
            }
            self.turn(at, &mut cursor, &mut dirty);
        }
    }

    /// Opens and closes the spreads that start and end at `at`, then sums
    /// the tree afresh above them.
    fn turn(&mut self, at: f64, cursor: &mut (usize, usize, usize), dirty: &mut Vec<usize>) {
        while let Some(&(_, _, density)) = self
            .spreads
            .get(cursor.0)
            .filter(|s| s.0.total_cmp(&at).is_eq())
        {
            self.tree.set(cursor.0, density);
            dirty.push(cursor.0);
            cursor.0 += 1;
        }
        while let Some(&(_, slot)) = self
            .closes
            .get(cursor.1)
            .filter(|c| c.0.total_cmp(&at).is_eq())
        {
            self.tree.set(slot, 0.0);
            dirty.push(slot);
            cursor.1 += 1;
        }
        self.steps += dirty.len() as u64;
        #[expect(
            clippy::stable_sort_primitive,
            reason = "two ascending runs, which a stable sort merges in one pass"
        )]
        dirty.sort();
        self.steps += self.tree.sum(dirty);
    }
}

/// A binary tree of sums over a power of two of leaves, at least two,
/// each node the sum of its two children. A sum is only ever added anew
/// from its children, never adjusted by a difference.
struct Tree {
    sums: Vec<f64>,
    leaves: usize,
}

impl Tree {
    fn new(n: usize) -> Self {
        let leaves = n.next_power_of_two().max(2);
        Self {
            sums: vec![0.0; 2 * leaves],
            leaves,
        }
    }

    fn total(&self) -> f64 {
        self.sums[1]
    }

    fn set(&mut self, slot: usize, value: f64) {
        self.sums[self.leaves + slot] = value;
    }

    /// Sums afresh every node above the leaves `slots`, ascending, one
    /// level at a time, each node once; clears `slots` and returns the
    /// nodes summed.
    fn sum(&mut self, slots: &mut Vec<usize>) -> u64 {
        let mut summed = 0;
        for slot in slots.iter_mut() {
            *slot = usize::midpoint(*slot, self.leaves);
        }
        slots.dedup();
        while !slots.is_empty() {
            for &node in slots.iter() {
                self.sums[node] = self.sums[2 * node] + self.sums[2 * node + 1];
            }
            summed += slots.len() as u64;
            if slots[0] == 1 {
                break;
            }
            for node in slots.iter_mut() {
                *node /= 2;
            }
            slots.dedup();
        }
        slots.clear();
        summed
    }
}

/// The piece of a bucket `[lo, hi]` with `count`, clamped to the row's
/// `min` and `max`. A bucket outside them is a mass at the nearer one;
/// an open end without them a mass at the finite edge; a spread narrower
/// than [`POINT`] of its magnitude or with a half width under [`FLOOR`] a
/// mass at its low end, so a spread's density is always finite.
/// `None` for a bucket open at both ends.
fn piece(lo: f64, hi: f64, count: f64, min: Option<f64>, max: Option<f64>) -> Option<Piece> {
    let low = min.map_or(lo, |m| lo.max(m));
    let high = max.map_or(hi, |m| hi.min(m));
    let mass = |at, bound| Some(Piece::Mass { at, count, bound });
    match (low.is_finite(), high.is_finite(), low.partial_cmp(&high)) {
        (_, _, Some(Ordering::Greater)) if hi < low => mass(low, Bound::Exact),
        (_, _, Some(Ordering::Greater)) => mass(high, Bound::Exact),
        (true, true, Some(Ordering::Less)) if wide(low, high, count) => Some(Piece::Spread {
            lo: low,
            hi: high,
            count,
        }),
        (true, true, _) => mass(low, Bound::Exact),
        (false, true, _) => mass(high, Bound::AtMost),
        (true, false, _) => mass(low, Bound::AtLeast),
        (false, false, _) => None,
    }
}

/// Whether `[low, high]`, finite and increasing, is wide enough to
/// spread `count` over: wider than [`POINT`] of its magnitude and than
/// [`FLOOR`], with a finite density. Under the floor a count up to
/// 2^64 over the half width is at most about 2e219, so the check after it
/// only guards the arithmetic.
fn wide(low: f64, high: f64, count: f64) -> bool {
    let half = high * 0.5 - low * 0.5;
    half > POINT * 0.5 * low.abs().max(high.abs()) && half >= FLOOR && (count / half).is_finite()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a count past 2^53 loses only its low bits in a percentile"
)]
fn float(n: u64) -> f64 {
    n as f64
}

#[cfg(test)]
#[path = "hist_merge_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "hist_merge_edge_tests.rs"]
mod edge_tests;
