//! The duration histogram of a span stats group: log-scale buckets of 1%
//! relative error, so percentiles merge across segments and days in
//! bounded memory. Bucket 0 holds durations under 1 µs, zero included;
//! bucket `i` from 1 to 1,371 holds `[1 µs · 1.02^(i-1), 1 µs · 1.02^i)`,
//! up to about 7.2 days; the last bucket holds what is longer. See "Span
//! stats" under "Traces" in docs/design.md.

use std::sync::LazyLock;

/// Buckets of a histogram.
pub(super) const BUCKETS: usize = 1_373;

/// The lowest duration of the log-scale buckets: 1 µs.
const LOW: u64 = 1_000;

/// The ratio of a bucket's top edge to its bottom one.
const BASE: f64 = 1.02;

/// The bottom edge of bucket `i + 1`, in nanoseconds, for each `i` below
/// [`BUCKETS`] - 1: the last edge is where the last bucket starts.
/// Multiplied up once, so every build places a duration alike.
static EDGES: LazyLock<Vec<u64>> = LazyLock::new(|| {
    let mut edge = 1_000.0_f64;
    (0..BUCKETS - 1)
        .map(|_| {
            // Edges stay below 2^53 nanoseconds, where f64 is exact.
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a positive edge below 7 days fits u64"
            )]
            let e = edge.ceil() as u64;
            edge *= BASE;
            e
        })
        .collect()
});

/// The bucket of `duration`.
pub(super) fn bucket(duration: u64) -> usize {
    let edges = &*EDGES;
    if duration < LOW {
        return 0;
    }
    // A guess from the logarithm, put right against the edges, as a
    // float's rounding may place a duration on an edge one bucket off.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a guess, checked against the edges below"
    )]
    let guess = ((duration as f64 / LOW as f64).ln() / BASE.ln()) as usize;
    let mut i = guess.min(edges.len() - 1);
    while i > 0 && edges[i] > duration {
        i -= 1;
    }
    while i + 1 < edges.len() && edges[i + 1] <= duration {
        i += 1;
    }
    i + 1
}

/// The durations of one group: counts per bucket and the least and the
/// most seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Histogram {
    counts: Box<[u32; BUCKETS]>,
    min: u64,
    max: u64,
}

impl Histogram {
    pub(super) fn new() -> Self {
        Self {
            counts: Box::new([0; BUCKETS]),
            min: u64::MAX,
            max: 0,
        }
    }

    /// Counts a span of `duration`.
    pub(super) fn add(&mut self, duration: u64) {
        let c = &mut self.counts[bucket(duration)];
        *c = c.saturating_add(1);
        self.min = self.min.min(duration);
        self.max = self.max.max(duration);
    }

    /// The spans counted.
    pub(super) fn len(&self) -> u64 {
        self.counts.iter().map(|c| u64::from(*c)).sum()
    }

    /// The longest span counted, 0 for none.
    pub(super) fn max(&self) -> u64 {
        self.max
    }

    /// The `p`th percentile, `p` from 1 to 100, by nearest rank: the
    /// duration of the bucket that holds span `ceil(p · n / 100)` of the
    /// `n` counted, shortest first. A bucket's duration is the geometric
    /// middle of its edges, at most 1% from any duration in it, held
    /// within the least and the most seen; the last bucket's is the most
    /// seen. 0 for no span.
    pub(super) fn percentile(&self, p: u64) -> u64 {
        let n = self.len();
        if n == 0 {
            return 0;
        }
        let rank = (p.clamp(1, 100) * n).div_ceil(100).max(1);
        let mut below = 0;
        for (i, c) in self.counts.iter().enumerate() {
            below += u64::from(*c);
            if below >= rank {
                return self.value(i);
            }
        }
        self.max
    }

    /// The duration that stands for bucket `i`.
    fn value(&self, i: usize) -> u64 {
        let middle = match i {
            0 => LOW / 2,
            i if i == BUCKETS - 1 => self.max,
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "edges and durations below 7 days are exact in f64"
            )]
            i => (EDGES[i - 1] as f64 * BASE.sqrt()).round() as u64,
        };
        middle.clamp(self.min.min(self.max), self.max)
    }
}

#[cfg(test)]
#[path = "query_hist_tests.rs"]
mod tests;
