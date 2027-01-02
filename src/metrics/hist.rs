//! Histograms of metric rows: Davy's log buckets for Sentry
//! distributions, the sparse encoding every histogram row stores, and
//! percentiles over rows merged as intervals, so rows with different
//! bounds merge without a common grid. See "Histograms" under "Metrics"
//! in docs/design.md.

use crate::logs::store::cold::format::{Reader, put_varint};
use anyhow::{Result, bail, ensure};
use std::sync::LazyLock;

#[path = "hist_merge.rs"]
mod merge;
pub use merge::{Bound, Merge, PIECES, Quantile};

/// The ratio of a log bucket's top edge to its bottom one.
const BASE: f64 = 1.02;
/// The smallest magnitude with a log bucket; below it is the zero bucket.
pub const LOW: f64 = 1e-9;
/// Log buckets a sign, from [`LOW`] to about 1.01e18.
const SIDE: u32 = 3_140;
/// The index of the zero bucket, `(-LOW, LOW)`. Indexes run in the order
/// of values: the negative overflow bucket is 0, the negative log
/// buckets 1 to 3,140, the zero bucket, the positive log buckets 3,142
/// to 6,281, and the positive overflow bucket 6,282.
pub const ZERO: u32 = SIDE + 1;
/// Log buckets in all: 3,142 a sign, the zero bucket shared.
pub const LOG_BUCKETS: u32 = 2 * SIDE + 3;

/// The bottom edges of the positive log buckets and the bottom of the
/// overflow bucket after them. Multiplied up once, so every build places
/// a value alike.
static EDGES: LazyLock<Vec<f64>> = LazyLock::new(|| {
    let mut edge = LOW;
    (0..=SIDE)
        .map(|_| {
            let e = edge;
            edge *= BASE;
            e
        })
        .collect()
});

/// The log bucket of a finite `value`.
pub fn log_bucket(value: f64) -> u32 {
    let m = value.abs();
    let edges = &*EDGES;
    if m < LOW {
        return ZERO;
    }
    let side = if m >= edges[SIDE as usize] {
        SIDE
    } else {
        magnitude(m, edges)
    };
    if value > 0.0 {
        ZERO + 1 + side
    } else {
        ZERO - 1 - side
    }
}

/// The bucket `i` of `m`, with `edges[i] <= m < edges[i + 1]`, from a
/// guess by the logarithm put right against the edges, as a float's
/// rounding may place a value on an edge one bucket off.
fn magnitude(m: f64, edges: &[f64]) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a guess between 0 and SIDE, checked against the edges below"
    )]
    let guess = ((m / LOW).ln() / BASE.ln()).clamp(0.0, f64::from(SIDE - 1)) as u32;
    let mut i = guess as usize;
    while i > 0 && edges[i] > m {
        i -= 1;
    }
    while i + 1 < SIDE as usize && edges[i + 1] <= m {
        i += 1;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "i is below SIDE, which fits u32"
    )]
    let i = i as u32;
    i
}

/// The interval of log bucket `index`, low and high edge. The overflow
/// buckets are open at their far end.
pub fn log_interval(index: u32) -> Option<(f64, f64)> {
    let edges = &*EDGES;
    let edge = |i: u32| edges[i as usize];
    Some(match index {
        ZERO => (-LOW, LOW),
        0 => (f64::NEG_INFINITY, -edge(SIDE)),
        i if i < ZERO => {
            let side = ZERO - 1 - i;
            (-edge(side + 1), -edge(side))
        }
        i if i < LOG_BUCKETS - 1 => {
            let side = i - ZERO - 1;
            (edge(side), edge(side + 1))
        }
        i if i == LOG_BUCKETS - 1 => (edge(SIDE), f64::INFINITY),
        _ => return None,
    })
}

/// The buckets of a histogram row: which bounds their indexes count
/// against.
#[derive(Debug, Clone, Copy)]
pub enum Grid<'a> {
    /// Davy's log buckets, bounds id 0.
    Log,
    /// Explicit bounds: bucket 0 is `(-inf, b0]`, bucket `i` is
    /// `(b[i-1], b[i]]`, and the last is `(b[n-1], +inf)`.
    Explicit(&'a [f64]),
}

impl Grid<'_> {
    /// The interval of bucket `index`, or `None` past the last.
    pub fn interval(self, index: u32) -> Option<(f64, f64)> {
        match self {
            Grid::Log => log_interval(index),
            Grid::Explicit(bounds) => {
                let i = index as usize;
                if i > bounds.len() {
                    return None;
                }
                let lo = if i == 0 {
                    f64::NEG_INFINITY
                } else {
                    bounds[i - 1]
                };
                let hi = bounds.get(i).copied().unwrap_or(f64::INFINITY);
                Some((lo, hi))
            }
        }
    }
}

/// The buckets of dense `counts` with a count, as pairs of index and
/// count.
pub fn sparse(counts: &[u64]) -> Vec<(u32, u64)> {
    counts
        .iter()
        .zip(0u32..)
        .filter(|(c, _)| **c > 0)
        .map(|(c, i)| (i, *c))
        .collect()
}

/// `buckets` in their stored form: for each bucket with a count, its
/// index as a varint, the first as it is and each later one as its
/// distance from the one before, then its count as a varint. Refused,
/// leaving `out` as it was, unless indexes increase and counts are above
/// 0, as [`sparse`] gives them, so what is written always decodes.
pub fn encode(buckets: &[(u32, u64)], out: &mut Vec<u8>) -> Result<()> {
    let start = out.len();
    let mut last: Option<u32> = None;
    for &(index, count) in buckets {
        let step = match last {
            None => index,
            Some(last) if index > last => index - last,
            Some(last) => {
                out.truncate(start);
                bail!("bucket index {index} after {last}");
            }
        };
        if count == 0 {
            out.truncate(start);
            bail!("bucket {index} with a count of 0");
        }
        put_varint(out, u64::from(step));
        put_varint(out, count);
        last = Some(index);
    }
    Ok(())
}

/// The buckets [`encode`] wrote, refused when an index does not increase,
/// passes `u32`, or a count is 0.
pub fn decode(bytes: &[u8]) -> Result<Vec<(u32, u64)>> {
    let mut reader = Reader::new(bytes);
    let mut buckets: Vec<(u32, u64)> = Vec::new();
    while reader.left() > 0 {
        let step = reader.varint()?;
        let index = match buckets.last() {
            None => step,
            Some(&(last, _)) => {
                ensure!(step > 0, "bucket index {last} repeated");
                let Some(index) = u64::from(last).checked_add(step) else {
                    bail!("bucket index {last} plus {step} past u32");
                };
                index
            }
        };
        let Ok(index) = u32::try_from(index) else {
            bail!("bucket index {index} past u32");
        };
        let count = reader.varint()?;
        ensure!(count > 0, "bucket {index} with a count of 0");
        buckets.push((index, count));
    }
    Ok(buckets)
}

#[cfg(test)]
#[path = "hist_tests.rs"]
mod tests;
