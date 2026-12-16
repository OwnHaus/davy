//! The duration histogram of a span stats group: log-scale buckets of 1%
//! relative error, so percentiles merge across segments and days in
//! bounded memory. Bucket 0 holds durations under 1 µs, zero included;
//! bucket `i` from 1 to 1,371 holds `[1 µs · 1.02^(i-1), 1 µs · 1.02^i)`,
//! up to about 7.2 days; the last bucket holds what is longer. See "Span
//! stats" under "Traces" in docs/design.md.

use std::sync::LazyLock;

/// Buckets of a histogram.
pub const BUCKETS: usize = 1_373;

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

/// The bottom edge of bucket `i`, in nanoseconds: 0 for bucket 0, which
/// holds what is under 1 µs.
#[must_use]
pub fn bottom(i: usize) -> u64 {
    i.checked_sub(1)
        .map_or(0, |i| EDGES[i.min(EDGES.len() - 1)])
}

/// Buckets a histogram keeps in a short list before it takes them all.
const FEW: usize = 16;

/// Counts per bucket: a short list of the buckets seen, by bucket, while
/// there are at most [`FEW`], so a group seen a few times costs no 5.5 KB.
#[derive(Clone, Debug)]
enum Counts {
    Few(Vec<(u16, u32)>),
    All(Box<[u32; BUCKETS]>),
}

impl Counts {
    fn add(&mut self, i: usize) {
        let few = match self {
            Self::All(all) => {
                all[i] = all[i].saturating_add(1);
                return;
            }
            Self::Few(few) => few,
        };
        let b = u16::try_from(i).unwrap_or(u16::MAX);
        match few.binary_search_by_key(&b, |&(b, _)| b) {
            Ok(at) => few[at].1 = few[at].1.saturating_add(1),
            Err(at) if few.len() < FEW => few.insert(at, (b, 1)),
            Err(_) => {
                let mut all = Box::new([0; BUCKETS]);
                for &(b, c) in few.iter() {
                    all[usize::from(b)] = c;
                }
                all[i] = 1;
                *self = Self::All(all);
            }
        }
    }

    /// Each bucket that counts a span and its count, shortest first.
    fn each(&self) -> Box<dyn Iterator<Item = (usize, u32)> + '_> {
        match self {
            Self::Few(few) => Box::new(few.iter().map(|&(b, c)| (usize::from(b), c))),
            Self::All(all) => Box::new(all.iter().copied().enumerate().filter(|&(_, c)| c > 0)),
        }
    }
}

impl PartialEq for Counts {
    fn eq(&self, other: &Self) -> bool {
        self.each().eq(other.each())
    }
}

impl Eq for Counts {}

/// The durations of one group: counts per bucket and the least and the
/// most seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Histogram {
    counts: Counts,
    min: u64,
    max: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    #[must_use]
    pub fn new() -> Self {
        Self {
            counts: Counts::Few(Vec::new()),
            min: u64::MAX,
            max: 0,
        }
    }

    /// Counts a span of `duration`.
    pub fn add(&mut self, duration: u64) {
        self.counts.add(bucket(duration));
        self.min = self.min.min(duration);
        self.max = self.max.max(duration);
    }

    /// The spans counted.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.counts.each().map(|(_, c)| u64::from(c)).sum()
    }

    /// Whether no span was counted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.counts.each().next().is_none()
    }

    /// Each bucket that counts a span and its count, shortest first.
    pub fn buckets(&self) -> impl Iterator<Item = (usize, u64)> + '_ {
        self.counts.each().map(|(b, c)| (b, u64::from(c)))
    }

    /// The longest span counted, 0 for none.
    #[must_use]
    pub fn max(&self) -> u64 {
        self.max
    }

    /// The `p`th percentile, `p` from 1 to 100, by nearest rank: the
    /// duration of the bucket that holds span `ceil(p · n / 100)` of the
    /// `n` counted, shortest first. A bucket's duration is the geometric
    /// middle of its edges, at most 1% from any duration in it, held
    /// within the least and the most seen; the last bucket's is the most
    /// seen. 0 for no span.
    #[must_use]
    pub fn percentile(&self, p: u64) -> u64 {
        let n = self.len();
        if n == 0 {
            return 0;
        }
        let rank = (p.clamp(1, 100) * n).div_ceil(100).max(1);
        let mut below = 0;
        for (i, c) in self.counts.each() {
            below += u64::from(c);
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
