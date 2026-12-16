//! The distribution of a comparison: the cohorts' span histograms cut into
//! the same bins, so the bars of every cohort stand on the same edges. See
//! "Distribution" under "Comparing cohorts" in docs/design.md.

use crate::traces::store::query::{BUCKETS, Histogram, bottom};

/// The most bins of a distribution.
pub const MAX_BINS: usize = 24;

/// Bins shared by the cohorts of a comparison.
#[derive(Debug, PartialEq)]
pub struct Bins {
    /// One more than the bins, in milliseconds.
    pub edges_ms: Vec<f64>,
    /// Per cohort, in the order given, its spans per bin.
    pub counts: Vec<Vec<u64>>,
}

/// The bins of `cohorts`: the buckets from the lowest any cohort holds to
/// the highest, cut into at most [`MAX_BINS`] runs of whole buckets whose
/// lengths differ by one at most, so each bin's count is exact. Its edges
/// are bucket edges, the top one of the highest bucket included, so no
/// bin is zero wide. None when no cohort has a span.
pub fn of(cohorts: &[&Histogram]) -> Option<Bins> {
    let held = cohorts.iter().flat_map(|h| h.buckets().map(|(b, _)| b));
    let (low, high) = held.fold(None, |range, b| match range {
        None => Some((b, b)),
        Some((l, h)) => Some((b.min(l), b.max(h))),
    })?;
    let n = high - low + 1;
    let k = n.min(MAX_BINS);
    // Run j starts at bucket low + j * n / k: lengths n / k or one more.
    let starts: Vec<usize> = (0..k).map(|j| low + j * n / k).collect();
    let mut edges_ms: Vec<f64> = starts.iter().map(|&b| ms(bottom(b))).collect();
    // The last bucket has no top edge, so its bin ends at the longest
    // span, or a nanosecond past its bottom when that span lies on it.
    edges_ms.push(ms(if high + 1 < BUCKETS {
        bottom(high + 1)
    } else {
        let longest = cohorts.iter().map(|h| h.max()).max().unwrap_or(0);
        longest.max(bottom(starts[k - 1]) + 1)
    }));
    let counts = cohorts
        .iter()
        .map(|h| {
            let mut bins = vec![0; k];
            for (b, c) in h.buckets() {
                bins[starts.partition_point(|&s| s <= b) - 1] += c;
            }
            bins
        })
        .collect();
    Some(Bins { edges_ms, counts })
}

/// `ns` in milliseconds, not rounded: the edges of buckets under 50 µs lie
/// closer than the microsecond other durations are rounded to.
#[expect(
    clippy::cast_precision_loss,
    reason = "edges below 2^53 nanoseconds are exact in f64"
)]
fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

#[cfg(test)]
#[path = "bins_tests.rs"]
mod tests;
