//! The keep rate ("Quotas, spike and keep rate" in `docs/design.md`): a
//! project may keep a share of its traces, decided by trace id so that
//! every project and every service keeps the same traces, whole.

use super::{AttrValue, Batch, SAMPLE_RATE, n64};

/// Set on a span kept at a keep rate below 1: the rate, so the rate a
/// span was kept at is the SDK's times Davy's.
pub const KEEP: &str = "davy.keep";

/// The rate a span was kept at: the SDK's sample rate ([`SAMPLE_RATE`]),
/// 1 without one, times [`KEEP`], 1 without it. `get` gives an attribute
/// as a number. A value outside (0, 1], which ingest never stores, counts
/// as none. Counts are never scaled by it; span stats give its lowest and
/// highest ("Span stats" under "Traces" in `docs/design.md`).
pub fn kept_at(get: impl Fn(&str) -> Option<f64>) -> f64 {
    let rate = |k| get(k).filter(|r| *r > 0.0 && *r <= 1.0).unwrap_or(1.0);
    // Two tiny rates could round to 0, which is no rate.
    (rate(SAMPLE_RATE) * rate(KEEP)).max(f64::MIN_POSITIVE)
}

/// One in a million, the step of a keep rate.
pub const MILLION: u32 = 1_000_000;

/// The share of traces a project keeps, in millionths, below the whole:
/// a rate of 1 keeps every span, as no rate does, and is stored as none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keep(u32);

impl Keep {
    /// The rate of `millionths`, or `None` for every trace.
    pub fn of(millionths: u32) -> Option<Self> {
        (millionths < MILLION).then_some(Self(millionths))
    }

    /// The rate of a number from 0 to 1, rounded to a millionth, or `None`
    /// for 1, every trace. Errs for a number outside 0 to 1, and for one
    /// that rounds to the other end: over 0 to 0, which would turn traces
    /// off, or below 1 to 1, which would keep every trace. `-0` is not a
    /// rate.
    pub fn parse(s: &str) -> Result<Option<Self>, String> {
        let bad = || format!("expected a number from 0 to 1, such as 0.1, got {s:?}");
        let rate = (s.parse::<f64>().ok())
            .filter(|r| (0.0..=1.0).contains(r) && r.is_sign_positive())
            .ok_or_else(bad)?;
        let millionths = millionths(rate);
        if rate > 0.0 && millionths == 0 {
            return Err(format!("{s} keeps less than one trace in a million"));
        }
        if rate < 1.0 && millionths == MILLION {
            return Err(format!(
                "{s} drops less than one trace in a million; give 1 to keep every trace"
            ));
        }
        Ok(Self::of(millionths))
    }

    /// The rate of the column `traces_keep`, `None` for `NULL` or 1.
    pub fn of_column(rate: Option<f64>) -> Option<Self> {
        rate.filter(|r| (0.0..=1.0).contains(r))
            .and_then(|r| Self::of(millionths(r)))
    }

    /// Whether traces are off: a rate of 0 keeps none.
    pub fn off(self) -> bool {
        self.0 == 0
    }

    /// The rate as the number `davy.keep` and `traces_keep` store.
    pub fn rate(self) -> f64 {
        f64::from(self.0) / f64::from(MILLION)
    }

    /// Whether the trace of `trace_id` is kept: its low 56 bits, which W3C
    /// trace ids fill at random, are below the rate's share of 2^56. So a
    /// lower rate keeps a subset of what a higher one keeps.
    pub fn keeps(self, trace_id: &[u8; 16]) -> bool {
        low56(trace_id) < self.threshold()
    }

    fn threshold(self) -> u64 {
        let share = (u128::from(self.0) << 56) / u128::from(MILLION);
        u64::try_from(share).unwrap_or(u64::MAX)
    }
}

/// A rate from 0 to 1 in millionths, rounded.
fn millionths(rate: f64) -> u32 {
    let n = (rate.clamp(0.0, 1.0) * f64::from(MILLION)).round();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0 through a million, a whole number"
    )]
    let n = n as u32;
    n
}

/// The low 56 bits of a trace id, read big-endian as its hex is written.
pub fn low56(trace_id: &[u8; 16]) -> u64 {
    let mut low = [0; 8];
    low[1..].copy_from_slice(&trace_id[9..]);
    u64::from_be_bytes(low)
}

impl Batch {
    /// Drops the spans of the traces `keep` does not keep, as
    /// `davy_sampled`, and marks those it keeps with [`KEEP`], past the
    /// limits as Davy's other marks are. Every span of a trace goes the
    /// same way. [`Batch::heap`] then counts the marks, which the caller
    /// pays for.
    pub fn sample(&mut self, keep: Keep) {
        let before = self.spans.len();
        let mut roots = 0;
        self.spans.retain(|s| {
            let kept = keep.keeps(&s.trace_id);
            roots += u64::from(!kept && s.is_transaction());
            kept
        });
        let dropped = before - self.spans.len();
        self.sampled += n64(dropped);
        self.roots.sampled += roots;
        for span in &mut self.spans {
            span.attributes.retain(|(k, _)| k != KEEP);
            span.attributes.reserve_exact(1);
            span.attributes
                .push((KEEP.to_owned(), AttrValue::Float(keep.rate())));
        }
        if dropped > 0 {
            self.spans.shrink_to_fit();
        }
        self.recount();
    }
}

#[cfg(test)]
#[path = "keep_tests.rs"]
mod tests;
