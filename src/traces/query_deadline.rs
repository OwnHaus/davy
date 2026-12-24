//! The deadline of a hot read: a query's budget, looked at once per batch
//! of the documents a day index matches, so a read of millions of them
//! stops close to it. See "Queries" under "Traces" in docs/design.md.

use anyhow::Result;
use std::time::{Duration, Instant};
use tantivy::{
    COLLECT_BLOCK_BUFFER_LEN, DocId, DocSet as _, SegmentReader, TERMINATED, query::Weight,
};

/// When a query's budget runs out, for the hot reads it cuts.
#[derive(Clone, Copy, Debug)]
pub(super) struct Deadline(Instant);

impl Deadline {
    /// `budget` from `began`; a budget too large to add is a day.
    pub(super) fn new(began: Instant, budget: Duration) -> Self {
        let day = Duration::from_hours(24);
        Self(began.checked_add(budget).unwrap_or(began + day))
    }

    /// Whether it passed.
    pub(super) fn passed(self) -> bool {
        checks_spent() || Instant::now() >= self.0
    }
}

/// Calls `f` with each live document of `seg` that `weight` matches, until
/// `deadline` passes, looked at before the scorer is built, which may
/// read up to its first match, and after each [`COLLECT_BLOCK_BUFFER_LEN`]
/// of them when more are left. Whether it read them all.
pub(super) fn each(
    seg: &SegmentReader,
    weight: &dyn Weight,
    deadline: Deadline,
    mut f: impl FnMut(DocId) -> Result<()>,
) -> Result<bool> {
    if deadline.passed() {
        return Ok(false);
    }
    let alive = seg.alive_bitset();
    let mut docs = weight.scorer(seg, 1.0)?;
    let mut buffer = [0; COLLECT_BLOCK_BUFFER_LEN];
    while docs.doc() != TERMINATED {
        let n = docs.fill_buffer(&mut buffer);
        for &doc in &buffer[..n] {
            if alive.is_none_or(|a| a.is_alive(doc)) {
                f(doc)?;
            }
        }
        if docs.doc() != TERMINATED && deadline.passed() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
thread_local! {
    /// How many more looks at a deadline on this thread find it ahead,
    /// for a test that cuts a hot read after a set number of batches.
    static CHECKS_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Holds [`CHECKS_LEFT`] for as long as it lives.
#[cfg(test)]
pub(super) struct ChecksLeft(());

/// Lets `n` looks at a deadline find it ahead, then every one passed.
#[cfg(test)]
pub(super) fn checks_left(n: usize) -> ChecksLeft {
    CHECKS_LEFT.set(Some(n));
    ChecksLeft(())
}

#[cfg(test)]
impl Drop for ChecksLeft {
    fn drop(&mut self) {
        CHECKS_LEFT.set(None);
    }
}

/// Whether a test's [`CHECKS_LEFT`] ran out; never outside tests.
fn checks_spent() -> bool {
    #[cfg(test)]
    if let Some(left) = CHECKS_LEFT.get() {
        CHECKS_LEFT.set(Some(left.saturating_sub(1)));
        return left == 0;
    }
    false
}
