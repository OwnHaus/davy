//! Retention of cold span days, as `src/logs/cold_retention.rs` cuts cold
//! log days: a project's spans go with its file, a day older than every
//! retention goes whole, and each day is cut under the trace retention
//! lock with the settings read under it.

use super::{
    super::{Retention, State},
    turn::report,
};
use crate::logs::store::{
    cold::{Kind, layout, turn::remove_dir},
    day_dirs,
    log_days::Mark,
    retention::Cut,
};
use anyhow::{Context, Result};
use jiff::civil::Date;

/// What a cut left of a day.
enum Left {
    /// Cold files.
    Files,
    /// No cold file, but a hot directory.
    Hot,
    /// Nothing: the day is gone, and marked so.
    Nothing,
}

impl State {
    /// Deletes what expired at `now` from the cold days. A day that fails
    /// is reported and skipped. Settings that cannot be read stop the
    /// pass. Whether no day that needed a cut was skipped.
    pub(in crate::traces::store) fn cold_retention(
        &mut self,
        retention: &mut Retention,
        now: i64,
    ) -> Result<bool> {
        let days = layout::days(&self.root)?;
        self.cold.swept.retain(|day, _| days.contains(day));
        let (mut cut_any, mut clean) = (false, true);
        for day in days {
            if !self.cold_needs(day, &retention.cut(day, now)) {
                continue;
            }
            if self.cold.busy(day) {
                clean = false;
                continue;
            }
            let lock = retention.lock.clone();
            let held = lock.hold_all().context("taking the trace retention lock")?;
            retention.refresh()?;
            let cut = retention.cut(day, now);
            if !self.cold_needs(day, &cut) {
                continue;
            }
            let left = self.cut_cold(day, &cut);
            cut_any |= left.is_ok();
            match left {
                Ok(Left::Files) => {
                    self.days.mark(Mark::of(day, &cut));
                    self.cold.swept.insert(day, cut);
                }
                Ok(Left::Hot) => self.days.mark(Mark::of(day, &cut)),
                Ok(Left::Nothing) => {}
                Err(e) => {
                    clean = false;
                    report(day, &e);
                }
            }
            drop(held);
        }
        // The objects of what was cut go now, not at the uploader's next
        // minute.
        if cut_any {
            self.nudge();
        }
        Ok(clean)
    }

    /// Whether `cut` would delete from the segments of `day` what was not
    /// deleted before.
    fn cold_needs(&self, day: Date, cut: &Cut) -> bool {
        match cut {
            Cut::Only(gone) if gone.is_empty() => false,
            _ => self.cold.swept.get(&day) != Some(cut),
        }
    }

    /// Deletes what `cut` takes from the segments of `day`, and the day
    /// when no file is left.
    fn cut_cold(&mut self, day: Date, cut: &Cut) -> Result<Left> {
        let dir = layout::day_dir(&self.root, day);
        let mut left = 0;
        if !matches!(cut, Cut::AllBut(kept) if kept.is_empty()) {
            for seq in layout::segments(&self.root, day)? {
                let seg = layout::segment_dir(&self.root, day, seq);
                let (gone, kept): (Vec<_>, Vec<_>) = layout::files(Kind::Spans, &seg)?
                    .into_iter()
                    .partition(|(project, _)| cut.takes(*project));
                left += kept.len();
                let projects: Vec<u64> = gone.iter().map(|(p, _)| *p).collect();
                self.tombstones(day, seq, &projects)?;
                // Both of a file a crash left local and remote go.
                for project in projects {
                    layout::remove_file(&layout::file(Kind::Spans, &seg, project))?;
                    layout::remove_file(&layout::stub(Kind::Spans, &seg, project))?;
                }
                layout::sync_dir(&seg)?;
            }
        }
        if left > 0 {
            return Ok(Left::Files);
        }
        self.tombstone_day(day)?;
        let target = day_dirs::dir_to_trash(&self.root, &dir, day)?;
        self.cold.swept.remove(&day);
        // Reads no longer see the day's segments. A hot directory that late
        // spans made keeps its rows, and the hot pass cuts it; anything in
        // its place counts as one.
        let hot = std::fs::symlink_metadata(self.root.join(day.to_string()));
        let left = if matches!(&hot, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            self.days.mark(Mark::AllBut(day, Vec::new()));
            Left::Nothing
        } else {
            Left::Hot
        };
        remove_dir(&target)?;
        Ok(left)
    }
}

#[cfg(test)]
#[path = "cold_retention_tests.rs"]
mod tests;
