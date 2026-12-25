use super::super::{log_bucket, log_interval};
use super::*;

fn q(value: f64, bound: Bound) -> Quantile {
    Quantile { value, bound }
}

fn near(got: Option<Quantile>, want: f64, bound: Bound) {
    let got = got.expect("a percentile");
    assert_eq!(got.bound, bound, "{got:?}");
    assert!(
        (got.value - want).abs() <= 1e-9 * want.abs().max(1.0),
        "{} is not {want}",
        got.value
    );
}

/// 1,000 values at 0.3, given as min 0.3 and max 0.1 + 0.2, and 100
/// spread over 0.1 to 4.9: the spread's small density is not lost
/// against the large one of the first row.
#[test]
fn a_narrow_row_does_not_swallow_a_wide_one() {
    let grid = Grid::Explicit(&[0.0, 5.0]);
    let mut merge = Merge::new();
    merge
        .add(grid, 1000, &[(1, 1000)], Some(0.3), Some(0.1 + 0.2))
        .expect("a");
    merge
        .add(grid, 100, &[(1, 100)], Some(0.1), Some(4.9))
        .expect("b");
    let below = 100.0 * 0.2 / 4.8;
    let at = |rank: f64| 0.3 + (rank - 1000.0 - below) * 4.8 / 100.0;
    near(merge.percentile(0.92), at(1012.0), Bound::Exact);
    near(merge.percentile(0.95), at(1045.0), Bound::Exact);
    assert!((merge.percentile(0.95).expect("p95").value - 2.26).abs() < 0.01);
    near(merge.percentile(0.99), at(1089.0), Bound::Exact);
    near(merge.percentile(1.0), 4.9, Bound::Exact);
    near(merge.percentile(0.5), 0.3, Bound::Exact);
}

/// A row of explicit buckets without min and max beside one with finer
/// bounds: past the first row's open top, every answer is a lower bound.
#[test]
fn an_answer_past_an_open_top_is_at_least() {
    let mut merge = Merge::new();
    merge
        .add(
            Grid::Explicit(&[0.0, 1000.0]),
            90,
            &[(1, 50), (2, 40)],
            None,
            None,
        )
        .expect("1");
    merge
        .add(
            Grid::Explicit(&[0.0, 1000.0, 5000.0]),
            10,
            &[(1, 5), (2, 5)],
            None,
            None,
        )
        .expect("2");
    assert_eq!(merge.percentile(0.97), Some(q(2600.0, Bound::AtLeast)));
    assert_eq!(merge.percentile(0.99), Some(q(4200.0, Bound::AtLeast)));
    near(merge.percentile(0.5), 50.0 / 55.0 * 1000.0, Bound::Exact);

    // 10 with min 150 and max 10,000 and 90 without, in (100, inf).
    let grid = Grid::Explicit(&[0.0, 10.0, 100.0]);
    let mut merge = Merge::new();
    merge
        .add(grid, 10, &[(3, 10)], Some(150.0), Some(10_000.0))
        .expect("min max");
    merge.add(grid, 90, &[(3, 90)], None, None).expect("open");
    assert_eq!(merge.percentile(0.95), Some(q(5075.0, Bound::AtLeast)));
    assert_eq!(merge.percentile(0.5), Some(q(100.0, Bound::AtLeast)));
}

/// 10 with min 0.001 and max 0.004 and 90 without, in (-inf, 0.005]:
/// before the open bottom, every answer is an upper bound.
#[test]
fn an_answer_before_an_open_bottom_is_at_most() {
    let grid = Grid::Explicit(&[0.005, 0.01]);
    let mut merge = Merge::new();
    merge
        .add(grid, 10, &[(0, 10)], Some(0.001), Some(0.004))
        .expect("min max");
    merge.add(grid, 90, &[(0, 90)], None, None).expect("open");
    near(merge.percentile(0.01), 0.0013, Bound::AtMost);
    assert_eq!(merge.percentile(0.5), Some(q(0.005, Bound::AtMost)));
}

/// An open top passed and an open bottom ahead: the answer may be off
/// either way.
#[test]
fn open_ends_on_both_sides_leave_an_answer_unbounded() {
    let mut merge = Merge::new();
    merge
        .add(Grid::Explicit(&[100.0]), 1, &[(0, 1)], None, None)
        .expect("bottom");
    merge
        .add(Grid::Explicit(&[0.0]), 1, &[(1, 1)], None, None)
        .expect("top");
    merge
        .add(Grid::Explicit(&[0.0, 100.0]), 2, &[(1, 2)], None, None)
        .expect("between");
    assert_eq!(merge.percentile(0.5), Some(q(50.0, Bound::Unbounded)));
    // The top: the bottom row's value is at most 100, but the open top's
    // may lie past it or below every other.
    assert_eq!(merge.percentile(1.0), Some(q(100.0, Bound::Unbounded)));
    // At the open top itself, with the open bottom still ahead.
    assert_eq!(merge.percentile(0.25), Some(q(0.0, Bound::Unbounded)));
}

#[test]
fn a_row_of_no_values_adds_nothing() {
    let mut merge = Merge::new();
    merge
        .add(Grid::Explicit(&[1.0]), 0, &[], None, None)
        .expect("empty");
    assert_eq!(merge.no_buckets(), 0);
    assert_eq!(merge.count(), 0);
    let err = merge
        .add(Grid::Explicit(&[1.0]), 5, &[(0, 2), (1, 2)], None, None)
        .expect_err("short");
    assert_eq!(
        err.to_string(),
        "bucket counts add up to 4, not the row's count 5"
    );
    assert_eq!(merge.no_buckets(), 0);
}

/// xorshift64*, seeded, so the property test runs the same rows each
/// time.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// In `[0, 1)`.
    #[expect(clippy::cast_precision_loss, reason = "53 bits of the draw")]
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    #[expect(clippy::cast_possible_truncation, reason = "below n")]
    fn below(&mut self, n: u64) -> usize {
        (self.next() % n) as usize
    }
}

/// A row as the test reads it: intervals with a count, already clamped.
struct Row {
    bounds: Vec<f64>,
    log: bool,
    buckets: Vec<(u32, u64)>,
    min: Option<f64>,
    max: Option<f64>,
}

const SCALES: [f64; 6] = [1e-6, 1e-3, 1.0, 1e3, 1e6, 1e9];

fn random_row(rng: &mut Rng) -> Row {
    let scale = SCALES[rng.below(6)];
    let lone = rng.below(4) == 0;
    let mut row = if rng.below(2) == 0 {
        let mut bounds = vec![scale * (1.0 + rng.unit())];
        for _ in 0..2 + rng.below(6) {
            let last = bounds[bounds.len() - 1];
            bounds.push(last + scale * (0.01 + 3.0 * rng.unit()));
        }
        let interior = u32::try_from(bounds.len() - 1).expect("few");
        let mut buckets = Vec::new();
        for i in 1..=interior {
            if rng.below(3) > 0 {
                buckets.push((i, 1 + rng.next() % 1_000));
            }
        }
        Row {
            bounds,
            log: false,
            buckets,
            min: None,
            max: None,
        }
    } else {
        let mut indexes: Vec<u32> = (0..=rng.below(8))
            .map(|_| log_bucket(scale * (1.0 + 9.0 * rng.unit())))
            .collect();
        indexes.sort_unstable();
        indexes.dedup();
        let buckets = indexes
            .into_iter()
            .map(|i| (i, 1 + rng.next() % 1_000))
            .collect();
        Row {
            bounds: vec![],
            log: true,
            buckets,
            min: None,
            max: None,
        }
    };
    if lone || row.buckets.is_empty() {
        let index = row.buckets.first().map_or(1, |b| b.0);
        row.buckets = vec![(index, 1 + rng.next() % 100_000)];
    }
    let grid = row.grid();
    let (first, first_hi) = grid.interval(row.buckets[0].0).expect("first");
    let (last_lo, last) = grid
        .interval(row.buckets[row.buckets.len() - 1].0)
        .expect("last");
    if lone {
        // Every value the same, min and max a float apart or equal.
        let v = first + (last - first) * rng.unit();
        row.min = Some(v);
        row.max = Some(f64::from_bits(v.to_bits() + rng.next() % 2));
    } else if rng.below(2) == 0 {
        let min = first + (first_hi - first) * rng.unit() * 0.5;
        row.min = Some(min);
        row.max = Some(last_lo.max(min) + (last - last_lo) * rng.unit());
    }
    row
}

impl Row {
    fn grid(&self) -> Grid<'_> {
        if self.log {
            Grid::Log
        } else {
            Grid::Explicit(&self.bounds)
        }
    }

    fn count(&self) -> u64 {
        self.buckets.iter().map(|b| b.1).sum()
    }

    /// The values at or below `x`, by the interval model, summed one
    /// bucket at a time with no sweep.
    fn cdf(&self, x: f64) -> f64 {
        self.cdf_with(x, Ends::AtEdge)
    }

    /// [`Row::cdf`] with the masses of open ends where `ends` puts them.
    fn cdf_with(&self, x: f64, ends: Ends) -> f64 {
        let grid = self.grid();
        let mut seen = 0.0;
        for &(index, count) in &self.buckets {
            let (lo, hi) = grid.interval(index).expect("interval");
            let lo = self.min.map_or(lo, |m| lo.max(m));
            let hi = self.max.map_or(hi, |m| hi.min(m));
            let share = if lo.is_infinite() {
                let at = if ends == Ends::Below { lo } else { hi };
                f64::from(u8::from(x >= at))
            } else if hi.is_infinite() {
                let at = if ends == Ends::Above { hi } else { lo };
                f64::from(u8::from(x >= at))
            } else if hi <= lo {
                f64::from(u8::from(x >= lo.min(hi)))
            } else {
                ((x - lo) / (hi - lo)).clamp(0.0, 1.0)
            };
            seen += float(count) * share;
        }
        seen
    }
}

/// Where a brute-force distribution puts the masses of open ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ends {
    /// At their finite edge, as the merge reads them.
    AtEdge,
    /// Open bottoms at -inf, open tops at their edge.
    Below,
    /// Open tops at +inf, open bottoms at their edge.
    Above,
}

/// Rows of bounds from 1e-6 to 1e9 apart, log and explicit, with and
/// without min and max, and lone values whose min and max are a float
/// apart: each merged percentile lies where the brute-force distribution
/// of the rows crosses its rank, within 0.1% of the count.
#[test]
fn merged_percentiles_cross_their_rank_over_mixed_scales() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for trial in 0..400 {
        let rows: Vec<Row> = (0..=rng.below(6)).map(|_| random_row(&mut rng)).collect();
        let mut merge = Merge::new();
        for row in &rows {
            merge
                .add(row.grid(), row.count(), &row.buckets, row.min, row.max)
                .expect("add");
        }
        let total = float(merge.count());
        let cdf = |x: f64| rows.iter().map(|r| r.cdf(x)).sum::<f64>();
        for p in [
            0.001, 0.01, 0.1, 0.25, 0.5, 0.75, 0.9, 0.95, 0.99, 0.999, 1.0,
        ] {
            let got = merge.percentile(p).expect("percentile");
            assert_eq!(got.bound, Bound::Exact, "trial {trial} p{p}");
            let rank = p * total;
            let eps = 1e-8 * got.value.abs();
            let below = cdf(got.value - eps);
            let above = cdf(got.value + eps);
            let tol = 1e-3 * total;
            assert!(
                below <= rank + tol && above >= rank - tol,
                "trial {trial} p{p}: {} has {below}..{above} below it, rank {rank}",
                got.value
            );
        }
    }
}

#[test]
fn log_rows_far_apart_keep_their_top() {
    // A row near 1e-6 and one near 1.2e9: p100 is the top one's max.
    let mut merge = Merge::new();
    let small = log_bucket(1.5e-6);
    merge
        .add(Grid::Log, 500, &[(small, 500)], None, None)
        .expect("small");
    let big = log_bucket(1.2e9);
    let (lo, _) = log_interval(big).expect("interval");
    merge
        .add(Grid::Log, 3, &[(big, 3)], Some(lo), Some(1.21e9))
        .expect("big");
    near(merge.percentile(1.0), 1.21e9, Bound::Exact);
}

/// A row of [`random_row`], and when explicit without min and max, with
/// its open bottom, its open top or both counted too.
fn open_row(rng: &mut Rng) -> Row {
    let mut row = random_row(rng);
    if row.log || row.min.is_some() {
        return row;
    }
    let top = u32::try_from(row.bounds.len()).expect("few");
    if rng.below(2) == 0 {
        row.buckets.insert(0, (0, 1 + rng.next() % 1_000));
    }
    if rng.below(2) == 0 {
        row.buckets.push((top, 1 + rng.next() % 1_000));
    }
    row
}

/// Whether `value` lies where `cdf` crosses `rank`, within 0.1% of
/// `total`.
fn crosses(cdf: impl Fn(f64) -> f64, value: f64, rank: f64, total: f64) -> bool {
    let eps = 1e-8 * value.abs();
    let tol = 1e-3 * total;
    cdf(value - eps) <= rank + tol && cdf(value + eps) >= rank - tol
}

/// Rows with open ends and no min or max among the rest: each answer
/// crosses its rank with the open masses at their edges, and stays where
/// its bound says it is sure. With every open top moved to +inf, an
/// answer not "at least" still crosses; with every open bottom moved to
/// -inf, one not "at most" still crosses; so an exact one crosses with
/// both moved.
#[test]
fn merged_percentiles_with_open_ends_hold_their_bounds() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut bounds = [0usize; 4];
    for trial in 0..400 {
        let rows: Vec<Row> = (0..=rng.below(6)).map(|_| open_row(&mut rng)).collect();
        let mut merge = Merge::new();
        for row in &rows {
            merge
                .add(row.grid(), row.count(), &row.buckets, row.min, row.max)
                .expect("add");
        }
        let total = float(merge.count());
        let rows = &rows;
        let cdf = |ends| move |x: f64| rows.iter().map(|r| r.cdf_with(x, ends)).sum::<f64>();
        let qs = [
            0.001, 0.01, 0.1, 0.25, 0.5, 0.75, 0.9, 0.95, 0.99, 0.999, 1.0,
        ];
        for (p, got) in qs.into_iter().zip(merge.percentiles(&qs)) {
            let got = got.expect("percentile");
            let rank = p * total;
            let v = got.value;
            let at_least = matches!(got.bound, Bound::AtLeast | Bound::Unbounded);
            let at_most = matches!(got.bound, Bound::AtMost | Bound::Unbounded);
            bounds[usize::from(at_least) + 2 * usize::from(at_most)] += 1;
            assert!(
                crosses(cdf(Ends::AtEdge), v, rank, total),
                "trial {trial} p{p}: {got:?}"
            );
            assert!(
                at_least || crosses(cdf(Ends::Above), v, rank, total),
                "trial {trial} p{p}: {got:?} moves with the open tops"
            );
            assert!(
                at_most || crosses(cdf(Ends::Below), v, rank, total),
                "trial {trial} p{p}: {got:?} moves with the open bottoms"
            );
        }
    }
    // Every bound was answered.
    assert!(bounds.iter().all(|&n| n >= 10), "{bounds:?}");
}

#[test]
fn a_min_or_max_that_is_not_finite_is_none() {
    let grid = Grid::Explicit(&[0.0, 10.0]);
    let mut merge = Merge::new();
    merge
        .add(
            grid,
            4,
            &[(1, 2), (2, 2)],
            Some(f64::NEG_INFINITY),
            Some(f64::INFINITY),
        )
        .expect("infinite");
    merge
        .add(grid, 4, &[(1, 2), (2, 2)], Some(f64::NAN), Some(f64::NAN))
        .expect("nan");
    assert_eq!(merge.percentile(1.0), Some(q(10.0, Bound::AtLeast)));
    assert_eq!(merge.percentile(0.25), Some(q(5.0, Bound::Exact)));
}

/// A bucket count past 2^53: p100 is the top of the bucket and no lower
/// than any percentile below it.
#[test]
fn the_top_percentile_is_the_highest_value() {
    let grid = Grid::Explicit(&[0.001, 0.002, 0.003_129, 0.004_604, 0.01]);
    let mut merge = Merge::new();
    let n = (1 << 60) - 1;
    merge.add(grid, n, &[(3, n)], None, None).expect("add");
    let top = merge.percentile(1.0).expect("p100");
    assert_eq!(top, q(0.004_604, Bound::Exact));
    for p in [1.0 - 1e-16, 1.0 - 1e-15, 0.999_999] {
        let got = merge.percentile(p).expect("below");
        assert!(got.value <= top.value, "p{p} {got:?}");
    }
}

/// Rows on one grid each with their own min and max, the shape that
/// keeps a first and a last bucket open per row: the sweep's steps grow
/// as the rows, not as their square, and p50, p95 and p99 come from one
/// sweep.
#[test]
fn the_sweep_grows_with_the_rows() {
    let bounds = [
        0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0,
        7500.0, 10000.0,
    ];
    let buckets: Vec<(u32, u64)> = (1..=12).map(|i| (i, 3)).collect();
    let steps = |rows: usize| {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut merge = Merge::new();
        for _ in 0..rows {
            let min = 5.0 * rng.unit();
            let max = 1000.0 + 1500.0 * rng.unit();
            merge
                .add(Grid::Explicit(&bounds), 36, &buckets, Some(min), Some(max))
                .expect("add");
        }
        let (answers, steps) = merge.sweep(&[0.5, 0.95, 0.99]);
        assert!(answers.iter().all(Option::is_some));
        steps
    };
    let small = steps(10_000);
    let large = steps(20_000);
    // Three pieces a row, each opened and closed: under 40 steps a row,
    // where a sweep over every open spread takes thousands.
    assert!(large < 40 * 20_000, "{large} steps for 20,000 rows");
    assert!(large < 3 * small, "{small} then {large} steps");
}
