//! A metric point as it lives from the parser to the writer. It is never
//! stored: the writer folds points into rows. See "Data shape" under
//! "Metrics" in docs/design.md.

use super::{
    limits::{self, Invalid},
    series::{AttrValue, HashKey, SeriesKey},
};
use std::sync::Arc;

/// One point of one series.
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub project_id: i64,
    pub series: SeriesKey,
    /// Unix nanoseconds, the point's time.
    pub at: i64,
    pub value: Value,
    pub exemplar: Option<Exemplar>,
    /// OTLP only: 64 bits of the stream identity, to count a gauge's
    /// writers.
    pub stream: Option<u64>,
    /// A spread increment: its first and last minute, unix seconds. The
    /// writer splits it into one share for each minute.
    pub span: Option<(i64, i64)>,
}

/// What a point carries, by kind.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// An increment.
    Count(f64),
    /// A reading.
    Gauge(f64),
    /// A gauge's `NO_RECORDED_VALUE` marker: the series stopped.
    Stale,
    /// One value of a distribution, for Davy's log buckets.
    Measure(f64),
    /// An explicit-bucket histogram, made by [`Value::buckets`]. Boxed, so
    /// every other point is a third of its size.
    Buckets(Box<Buckets>),
}

/// An explicit-bucket histogram's value. Its fields are private, so the
/// checks of [`Value::buckets`] always hold.
#[derive(Debug, Clone, PartialEq)]
pub struct Buckets {
    bounds: Bounds,
    counts: Vec<u64>,
    count: u64,
    sum: Option<f64>,
    min: Option<f64>,
    max: Option<f64>,
}

impl Buckets {
    pub fn bounds(&self) -> &Bounds {
        &self.bounds
    }

    /// Empty for a point without buckets, else one longer than the
    /// bounds and adding up to [`Buckets::count`].
    pub fn counts(&self) -> &[u64] {
        &self.counts
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn sum(&self) -> Option<f64> {
        self.sum
    }

    /// Finite, and at most [`Buckets::max`] when both are here.
    pub fn min(&self) -> Option<f64> {
        self.min
    }

    pub fn max(&self) -> Option<f64> {
        self.max
    }
}

impl Value {
    /// An explicit-bucket histogram value, refused when its counts do not
    /// fit its bounds or add up to its count, a sum, min or max is not
    /// finite, or the min is above the max.
    pub fn buckets(
        bounds: Bounds,
        counts: Vec<u64>,
        count: u64,
        sum: Option<f64>,
        min: Option<f64>,
        max: Option<f64>,
    ) -> Result<Self, Invalid> {
        if !counts.is_empty() && counts.len() != bounds.bounds.len() + 1 {
            return Err(Invalid(format!(
                "{} bucket counts for {} bounds, want {}",
                counts.len(),
                bounds.bounds.len(),
                bounds.bounds.len() + 1
            )));
        }
        let total = counts.iter().try_fold(0u64, |a, c| a.checked_add(*c));
        if !counts.is_empty() && total != Some(count) {
            return Err(Invalid(format!(
                "count {count} is not the sum of the bucket counts"
            )));
        }
        for v in [sum, min, max].into_iter().flatten() {
            limits::finite(v)?;
        }
        if let (Some(min), Some(max)) = (min, max)
            && min > max
        {
            return Err(Invalid(format!("min {min} is above max {max}")));
        }
        Ok(Self::Buckets(Box::new(Buckets {
            bounds,
            counts,
            count,
            sum,
            min,
            max,
        })))
    }
}

/// The heap `point` holds: the text of its series key and its buckets.
/// A bounds list is shared by the points that hold it, but each may have
/// made its own.
pub fn heap(point: &Point) -> usize {
    let buckets = match &point.value {
        Value::Buckets(b) => {
            size_of::<Buckets>() + size_of::<u64>() * (b.bounds().bounds().len() + b.counts().len())
        }
        _ => 0,
    };
    key_heap(&point.series) + buckets
}

/// The heap of a series key: its texts and its attributes' slots.
pub fn key_heap(key: &SeriesKey) -> usize {
    let attrs: usize = key
        .attrs()
        .as_slice()
        .iter()
        .map(|(k, v)| {
            k.len()
                + size_of::<(String, AttrValue)>()
                + match v {
                    AttrValue::Str(s) => s.len(),
                    _ => 0,
                }
        })
        .sum();
    key.name().len() + key.unit().len() + attrs
}

/// The explicit bounds of a histogram, as the sender gave them.
#[derive(Debug, Clone)]
pub struct Bounds {
    /// A keyed blake3 of the bounds, in memory only: the writer finds a
    /// set's dense id by it and compares the bounds on a hit.
    id: u128,
    /// At most 128, increasing, finite.
    bounds: Arc<[f64]>,
}

impl Bounds {
    /// `bounds` checked against the limits, with `-0` read as `0` so one
    /// set has one id.
    pub fn new(bounds: &[f64], key: &HashKey) -> Result<Self, Invalid> {
        let bounds: Arc<[f64]> = limits::bounds(bounds)?.iter().map(|b| b + 0.0).collect();
        let bytes: Vec<u8> = bounds.iter().flat_map(|b| b.to_le_bytes()).collect();
        Ok(Self {
            id: key.hash(&bytes),
            bounds,
        })
    }

    pub fn id(&self) -> u128 {
        self.id
    }

    pub fn bounds(&self) -> &[f64] {
        &self.bounds
    }
}

impl PartialEq for Bounds {
    fn eq(&self, other: &Self) -> bool {
        self.bounds.len() == other.bounds.len()
            && self
                .bounds
                .iter()
                .zip(other.bounds.iter())
                .all(|(a, b)| a.to_bits() == b.to_bits())
    }
}

/// The trace a row links to: one point of the minute that carried one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Exemplar {
    trace_id: [u8; 16],
    span_id: Option<[u8; 8]>,
    value: f64,
}

impl Exemplar {
    /// An exemplar, or `None` for a trace id of zeros or a value that is
    /// not finite. A span id of zeros is no span id.
    pub fn new(trace_id: [u8; 16], span_id: Option<[u8; 8]>, value: f64) -> Option<Self> {
        if trace_id == [0; 16] || !value.is_finite() {
            return None;
        }
        Some(Self {
            trace_id,
            span_id: span_id.filter(|s| *s != [0; 8]),
            value,
        })
    }

    /// Never all zeros.
    pub fn trace_id(&self) -> [u8; 16] {
        self.trace_id
    }

    /// Never all zeros.
    pub fn span_id(&self) -> Option<[u8; 8]> {
        self.span_id
    }

    /// Finite.
    pub fn value(&self) -> f64 {
        self.value
    }
}

#[cfg(test)]
#[path = "point_tests.rs"]
mod tests;
