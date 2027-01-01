//! The open minutes the writer gives up on: those the memory bound pushes
//! out while no open minute can be written, and those still unwritten
//! when they leave the window. See "A day that fails stops no other"
//! under "Metrics" in docs/design.md.

use super::{BEHIND, MINUTE, State};

impl State {
    /// Drops minute `at` unwritten: its bytes are given back, and each
    /// project with a row in it gets a refused request in it, marked once
    /// its day takes marks again while the minute is in the window. So the
    /// minute reads as a gap of each of its projects, never as their
    /// zeros.
    pub(super) fn drop_minute(&mut self, at: i64) {
        let Some(minute) = self.minutes.get(&at) else {
            return;
        };
        let rows = minute.rows.len();
        let projects = super::projects(&self.held, minute);
        (self.days).lose(projects.into_iter().map(|project| ((at, project), 1)));
        self.forget(at);
        crate::self_report::warn(
            "metric writer",
            format_args!("{rows} metric rows of the minute at {at} dropped unwritten"),
        );
    }

    /// Drops the open minutes that left the window by `now`, unix seconds,
    /// as their day kept failing: no point of theirs is taken any more.
    pub(super) fn expire(&mut self, now: i64) {
        let old: Vec<i64> = (self.minutes.range(..=now - MINUTE - BEHIND))
            .map(|(at, _)| *at)
            .collect();
        for at in old {
            self.drop_minute(at);
        }
    }
}
