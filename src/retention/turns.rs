//! Deleting in bounded rounds that take turns between classes.

use anyhow::Result;
use std::time::{Duration, Instant};

/// Deletes in rounds of one batch per class, until no class has a full
/// batch left or `budget` is spent. `batch(i)` deletes one batch of class
/// `i` and returns whether the batch was full, so more may wait. The first
/// round always runs, so no class gets less than one batch per call, and
/// the rounds take turns, so a class with a backlog cannot use up the
/// budget of the others.
pub fn turns(
    classes: usize,
    budget: Duration,
    mut batch: impl FnMut(usize) -> Result<bool>,
) -> Result<()> {
    let deadline = Instant::now().checked_add(budget);
    let mut more = vec![true; classes];
    loop {
        for (class, more) in more.iter_mut().enumerate() {
            if *more {
                *more = batch(class)?;
            }
        }
        if !more.contains(&true) || deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(());
        }
    }
}
