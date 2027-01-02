//! What the rows of one group and step, or of one group's range, add up
//! to in a `metric_stats` read: sums, counts, extremes and merged
//! buckets. See "Queries" under "Metrics" in docs/design.md.

use super::Agg;
use crate::metrics::{
    Kind,
    hist::{Bound, Grid, Merge},
    row::Row,
};

/// A value with its bound, `None` for a gap.
pub type Value = Option<(f64, Bound)>;

/// What the rows of one group and step, or of one group's range, add up to.
#[derive(Debug, Default)]
pub struct Acc {
    rows: u64,
    count: u64,
    sum: f64,
    /// Rows without a sum: a histogram's with a point without one. Its
    /// sum and average are then unknown, as an hour row's are.
    unsummed: u64,
    /// The values of the rows with a sum.
    sum_count: u64,
    min: Option<f64>,
    max: Option<f64>,
    pub merge: Option<Box<Merge>>,
}

impl Acc {
    /// Adds `row`, its buckets on `grid`, `None` when its bounds did not
    /// read, so it counts as a row without buckets; its buckets are
    /// merged when `merge` says so. The pieces it added.
    pub fn add(&mut self, row: &Row, grid: Option<Grid<'_>>, merge: bool) -> usize {
        self.rows += 1;
        self.count = self.count.saturating_add(row.count);
        match row.sum {
            Some(sum) => {
                self.sum += sum;
                self.sum_count = self.sum_count.saturating_add(row.count);
            }
            None => self.unsummed += 1,
        }
        self.min = extreme(self.min, row.min, f64::min);
        self.max = extreme(self.max, row.max, f64::max);
        if !merge || row.count == 0 {
            return 0;
        }
        let merge = self.merge.get_or_insert_with(Box::default);
        let Some(grid) = grid else {
            merge.add_no_buckets();
            return 0;
        };
        let before = merge.pieces();
        if merge
            .add(grid, row.count, &row.buckets, row.min, row.max)
            .is_err()
        {
            merge.add_no_buckets();
        }
        merge.pieces().saturating_sub(before)
    }

    /// Adds `other`'s counts, all but its merge.
    fn absorb_counts(&mut self, other: &Self) {
        self.rows += other.rows;
        self.count = self.count.saturating_add(other.count);
        self.sum += other.sum;
        self.unsummed += other.unsummed;
        self.sum_count = self.sum_count.saturating_add(other.sum_count);
        self.min = extreme(self.min, other.min, f64::min);
        self.max = extreme(self.max, other.max, f64::max);
    }

    /// Adds `other`; the pieces the two merges shared, which the read no
    /// longer holds twice.
    pub fn absorb(&mut self, other: Self) -> usize {
        self.absorb_counts(&other);
        match (&mut self.merge, other.merge) {
            (Some(a), Some(b)) => {
                let both = a.pieces().saturating_add(b.pieces());
                a.absorb(&b);
                both.saturating_sub(a.pieces())
            }
            (a @ None, b) => {
                *a = b;
                0
            }
            (Some(_), None) => 0,
        }
    }

    /// The rows of `steps` as one.
    pub fn of_steps<'a>(steps: impl Iterator<Item = &'a Self>) -> Self {
        let mut all = Self::default();
        for a in steps {
            all.absorb_counts(a);
            if let Some(m) = &a.merge {
                all.merge.get_or_insert_with(Box::default).absorb(m);
            }
        }
        all
    }

    /// The value of `agg` of `kind` over `secs` seconds, `None` without
    /// a row that gives it.
    pub fn value(&self, agg: Agg, kind: Kind, secs: i64) -> Value {
        #[expect(clippy::cast_precision_loss, reason = "counts and seconds as a value")]
        let (count, secs, sum_count) = (self.count as f64, secs as f64, self.sum_count as f64);
        let exact = |v: f64| Some((v, Bound::Exact));
        let any = self.rows > 0;
        let summed = any && self.unsummed == 0;
        match (agg, kind) {
            (Agg::Sum, Kind::Counter) if any => exact(self.sum),
            (Agg::Sum, _) if summed => exact(self.sum),
            (Agg::Rate, Kind::Counter) if any => exact(self.sum / secs),
            (Agg::Rate, _) if any => exact(count / secs),
            (Agg::Count, _) if any => exact(count),
            (Agg::Avg, _) if summed && self.sum_count > 0 => exact(self.sum / sum_count),
            (Agg::Min, _) => self.min.map(|v| (v, Bound::Exact)),
            (Agg::Max, _) => self.max.map(|v| (v, Bound::Exact)),
            _ => {
                let q = self.merge.as_ref()?.percentile(agg.quantile()?)?;
                Some((q.value, q.bound))
            }
        }
    }
}

fn extreme(a: Option<f64>, b: Option<f64>, f: fn(f64, f64) -> f64) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(f(a, b)),
        (a, b) => a.or(b),
    }
}
