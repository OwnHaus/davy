//! A metric row: what the writer folds a series' points of one minute or
//! hour into, and how two rows of one series, time and bounds id merge.
//! See "Rows, not points" under "Metrics" in docs/design.md.

use super::{Exemplar, Kind, Point, Value, hist};
use std::cmp::Ordering;

/// The OTLP streams a gauge row counts as its writers, at most.
pub const MAX_WRITERS: usize = 16;
const MINUTE_SECS: i64 = 60;
const NS_PER_MS: i64 = 1_000_000;

/// One row of one series, minute or hour, and bounds id. Which fields a
/// stored row carries depends on its kind: a counter its `sum`, a gauge
/// every field but the buckets, a histogram `count`, `sum`, `min`, `max`
/// and its buckets.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub kind: Kind,
    pub count: u64,
    /// `None` for a histogram when any of its points had no sum.
    pub sum: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// `None` after a staleness marker, or before any reading.
    pub last: Option<f64>,
    /// Unix milliseconds `last` was read at.
    pub last_at: Option<i64>,
    /// The writers a stored row counted.
    pub writers: u64,
    /// The streams of this row in memory, at most [`MAX_WRITERS`].
    streams: Vec<u64>,
    /// Sparse, by increasing index, each count above 0.
    pub buckets: Vec<(u32, u64)>,
    pub exemplar: Option<Picked>,
}

/// A row's exemplar, with the time its point was taken at, unix
/// nanoseconds, which picks the latest of a counter's or a gauge's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Picked {
    pub at: i64,
    pub exemplar: Exemplar,
}

impl Row {
    /// An empty row of `kind`, the start of a fold.
    pub fn empty(kind: Kind) -> Self {
        Self {
            kind,
            count: 0,
            sum: Some(0.0),
            min: None,
            max: None,
            last: None,
            last_at: None,
            writers: 0,
            streams: Vec::new(),
            buckets: Vec::new(),
            exemplar: None,
        }
    }

    /// The writers the row counts: those stored, or the streams in
    /// memory when more.
    pub fn writers(&self) -> u64 {
        self.writers.max(self.streams.len() as u64)
    }

    /// The row as a read finds it once written: its streams counted into
    /// `writers`, so rows folded into an hour take the most writers of a
    /// minute, whether they come from memory or from disk.
    #[must_use]
    pub fn as_stored(&self) -> Self {
        Self {
            writers: self.writers(),
            streams: Vec::new(),
            ..self.clone()
        }
    }

    /// The heap and the size the row holds in memory.
    pub fn weight(&self) -> usize {
        size_of::<Self>()
            + self.buckets.capacity() * size_of::<(u32, u64)>()
            + self.streams.capacity() * size_of::<u64>()
    }

    /// Adds `other`, a row of the same series, time and bounds id, in any
    /// order with the same result.
    pub fn merge(&mut self, other: &Self) {
        self.count = self.count.saturating_add(other.count);
        self.sum = match (self.sum, other.sum) {
            (Some(a), Some(b)) => Some(a + b),
            _ => None,
        };
        self.min = extreme(self.min, other.min, f64::min);
        self.max = extreme(self.max, other.max, f64::max);
        if last_key(other).cmp(&last_key(self)) == Ordering::Greater {
            self.last = other.last;
            self.last_at = other.last_at;
        }
        self.writers = self.writers.max(other.writers);
        for s in &other.streams {
            if self.streams.len() < MAX_WRITERS && !self.streams.contains(s) {
                self.streams.push(*s);
            }
        }
        self.buckets = add_buckets(&self.buckets, &other.buckets);
        self.exemplar = pick(self.kind, self.exemplar, other.exemplar);
    }
}

/// What a point adds to each minute it covers: one share at its minute,
/// or, for a spread increment, one for each minute of its span, unix
/// seconds. Counts and buckets are split as integers, the remainder going
/// to the latest minutes; the exemplar goes to the last.
pub fn shares(point: &Point) -> Vec<(i64, Row)> {
    let whole = of(point);
    let Some((first, last)) = point.span.filter(|(f, l)| l > f) else {
        let minute = point.at.div_euclid(1_000_000_000 * MINUTE_SECS) * MINUTE_SECS;
        return vec![(minute, whole)];
    };
    let n = u64::try_from((last - first) / MINUTE_SECS + 1).unwrap_or(1);
    let mut out = Vec::new();
    for (k, minute) in (0..n).zip((first..=last).step_by(60)) {
        let mut row = Row::empty(whole.kind);
        let latest = k + 1 == n;
        row.sum = whole.sum.map(|s| split_f64(s, n, latest));
        row.buckets = whole
            .buckets
            .iter()
            .map(|&(i, c)| (i, split_u64(c, n, k)))
            .filter(|&(_, c)| c > 0)
            .collect();
        row.count = if whole.buckets.is_empty() {
            split_u64(whole.count, n, k)
        } else {
            row.buckets.iter().map(|(_, c)| c).sum()
        };
        if latest {
            row.exemplar = whole.exemplar;
        }
        out.push((minute, row));
    }
    out
}

/// A point's row, whole.
fn of(point: &Point) -> Row {
    let kind = point.series.kind();
    let mut row = Row::empty(kind);
    let ms = point.at.div_euclid(NS_PER_MS);
    match &point.value {
        Value::Count(v) => row.sum = Some(*v),
        Value::Gauge(v) => {
            (row.count, row.sum, row.min, row.max) = (1, Some(*v), Some(*v), Some(*v));
            (row.last, row.last_at) = (Some(*v), Some(ms));
            row.streams.extend(point.stream);
        }
        Value::Stale => {
            row.last_at = Some(ms);
            row.streams.extend(point.stream);
        }
        Value::Measure(v) => {
            (row.count, row.sum, row.min, row.max) = (1, Some(*v), Some(*v), Some(*v));
            row.buckets = vec![(hist::log_bucket(*v), 1)];
        }
        Value::Buckets(b) => {
            (row.count, row.sum, row.min, row.max) = (b.count(), b.sum(), b.min(), b.max());
            row.buckets = hist::sparse(b.counts());
        }
    }
    row.exemplar = point.exemplar.map(|exemplar| Picked {
        at: point.at,
        exemplar,
    });
    row
}

/// The `k`th of `n` integer shares of `c`, the remainder going one each
/// to the latest shares.
fn split_u64(c: u64, n: u64, k: u64) -> u64 {
    c / n + u64::from(k >= n - c % n)
}

/// One of `n` shares of `v`; the latest takes what rounding left.
fn split_f64(v: f64, n: u64, latest: bool) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "n is at most the 60 minutes of a spread"
    )]
    let n = n as f64;
    let share = v / n;
    if latest { v - share * (n - 1.0) } else { share }
}

fn extreme(a: Option<f64>, b: Option<f64>, f: fn(f64, f64) -> f64) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(f(a, b)),
        (a, b) => a.or(b),
    }
}

/// The order of `last`: the later `last_at`, then an empty `last`, then
/// the larger value.
fn last_key(row: &Row) -> (Option<i64>, bool, Total) {
    (
        row.last_at,
        row.last_at.is_some() && row.last.is_none(),
        Total(row.last.unwrap_or(f64::NEG_INFINITY)),
    )
}

/// An `f64` ordered by `total_cmp`.
#[derive(PartialEq)]
struct Total(f64);

impl Eq for Total {}

impl PartialOrd for Total {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Total {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// The sum of two sparse bucket lists.
pub fn add_buckets(left: &[(u32, u64)], right: &[(u32, u64)]) -> Vec<(u32, u64)> {
    if right.is_empty() {
        return left.to_vec();
    }
    let mut out = Vec::with_capacity(left.len().max(right.len()));
    let (mut li, mut ri) = (0, 0);
    loop {
        match (left.get(li), right.get(ri)) {
            (Some(l), Some(r)) if l.0 == r.0 => {
                out.push((l.0, l.1.saturating_add(r.1)));
                (li, ri) = (li + 1, ri + 1);
            }
            (Some(l), Some(r)) if l.0 < r.0 => {
                out.push(*l);
                li += 1;
            }
            (Some(l), None) => {
                out.push(*l);
                li += 1;
            }
            (_, Some(r)) => {
                out.push(*r);
                ri += 1;
            }
            (None, None) => return out,
        }
    }
}

/// The exemplar a row keeps: the largest value of a histogram's, the
/// latest of a counter's or a gauge's, then the larger value, then the
/// larger trace id, so any order picks the same.
pub fn pick(kind: Kind, a: Option<Picked>, b: Option<Picked>) -> Option<Picked> {
    let (Some(a), Some(b)) = (a, b) else {
        return a.or(b);
    };
    let key = |p: &Picked| {
        let value = Total(p.exemplar.value());
        let at = if kind == Kind::Histogram { 0 } else { p.at };
        (at, value, p.exemplar.trace_id(), p.exemplar.span_id())
    };
    Some(if key(&b) > key(&a) { b } else { a })
}

/// An exemplar as the `exemplar` field stores it: the trace id, the span
/// id when there is one, and the value's bits, little endian.
pub fn encode_exemplar(e: &Exemplar) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(&e.trace_id());
    if let Some(span) = e.span_id() {
        out.extend_from_slice(&span);
    }
    out.extend_from_slice(&e.value().to_le_bytes());
    out
}

/// The exemplar [`encode_exemplar`] stored, `None` for bytes it did not
/// write.
pub fn decode_exemplar(bytes: &[u8]) -> Option<Exemplar> {
    let (ids, value) = bytes.split_at_checked(bytes.len().checked_sub(8)?)?;
    let value = f64::from_le_bytes(value.try_into().ok()?);
    let trace: [u8; 16] = ids.get(..16)?.try_into().ok()?;
    let span = match ids.len() {
        16 => None,
        24 => Some(ids[16..].try_into().ok()?),
        _ => return None,
    };
    Exemplar::new(trace, span, value)
}

#[cfg(test)]
#[path = "row_tests.rs"]
mod tests;
