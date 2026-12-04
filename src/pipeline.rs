//! What a writer thread hands a Tantivy `IndexWriter`, for the log and trace
//! writers alike: the weight of what may still wait in its channel, and the
//! order a batch's rows are taken in.

use jiff::civil::Date;
use std::collections::{BTreeMap, VecDeque};

/// Documents Tantivy 0.27's `IndexWriter` holds in its channel at most
/// (`PIPELINE_MAX_SIZE_IN_DOCS`, which it does not let a caller set).
pub(crate) const DOCS: usize = 10_000;

/// The weights of the last [`DOCS`] documents handed to a writer since its
/// last commit: those that may still wait in Tantivy's channel before its
/// indexing thread, whatever they weigh. A commit is the one call that
/// waits for that channel to empty, so a writer commits once the weight
/// waiting in its open days reaches a cap of its own.
#[derive(Default)]
pub(crate) struct Pipeline {
    weights: VecDeque<usize>,
    heap: usize,
}

impl Pipeline {
    pub(crate) fn push(&mut self, weight: usize) {
        self.weights.push_back(weight);
        self.heap += weight;
        if self.weights.len() > DOCS
            && let Some(old) = self.weights.pop_front()
        {
            self.heap -= old;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.weights.clear();
        self.heap = 0;
    }

    pub(crate) fn heap(&self) -> usize {
        self.heap
    }
}

/// `rows` grouped by the day `day` gives each: the days `open` says are
/// open first, then the others, each set oldest first, and the rows of a
/// day in the order given. A writer keeps a few days open and closes one,
/// with a commit and a wait for its merges, to open another, so a batch
/// taken in the order it came could close and reopen a day per row. Taken
/// by day, a batch opens each of its days at most once.
pub(crate) fn by_day<T>(
    rows: Vec<T>,
    day: impl Fn(&T) -> Date,
    open: impl Fn(Date) -> bool,
) -> Vec<(Date, Vec<T>)> {
    let mut days: BTreeMap<(bool, Date), Vec<T>> = BTreeMap::new();
    for row in rows {
        let d = day(&row);
        days.entry((!open(d), d)).or_default().push(row);
    }
    days.into_iter().map(|((_, d), rows)| (d, rows)).collect()
}

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
