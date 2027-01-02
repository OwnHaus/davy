//! Retention of cold metric days, as `src/traces/cold_retention.rs` cuts
//! cold span days: a project's rows go with its files, the minute files
//! of a day older than [`MINUTE_DAYS`] go with their day in the minute
//! root, a day older than every retention goes whole, and each day is cut
//! under [`MetricLock`] with the settings read under it.
//!
//! [`MINUTE_DAYS`]: crate::metrics::read::MINUTE_DAYS
//! [`MetricLock`]: crate::retention::MetricLock

use super::{DayCut, Retention, turn::report, turn::roots};
use crate::logs::store::{
    cold::{
        Kind, layout,
        settle::{tombstone_day, tombstones},
        turn::remove_dir,
    },
    day_dirs,
    log_days::Mark,
    retention::Cut,
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use std::{collections::BTreeSet, path::Path};

impl Retention {
    /// Deletes what expired at `now` from the cold days of the metric
    /// directory `root`. A day that fails is reported and skipped, and so
    /// is a day turning cold: each goes into `failed`, and the marks of
    /// the day wait. Settings that cannot be read stop the pass.
    pub(super) fn cold_pass(
        &mut self,
        root: &Path,
        now: i64,
        failed: &mut BTreeSet<Date>,
    ) -> Result<()> {
        let days = super::super::cold::read::days(root)?;
        self.cold.swept.retain(|day, _| days.contains(day));
        let mut cut_any = false;
        for day in days {
            if !self.cold_needs(day, &self.cut(day, now)) {
                continue;
            }
            if self.cold.busy(day) {
                failed.insert(day);
                continue;
            }
            let lock = self.lock.clone();
            let held = lock
                .hold_all()
                .context("taking the metric retention lock")?;
            self.refresh()?;
            let cut = self.cut(day, now);
            if !self.cold_needs(day, &cut) {
                continue;
            }
            match self.cut_cold(root, day, &cut) {
                Ok(left) => {
                    cut_any = true;
                    let projects = self.policy.cut(day, now);
                    if !matches!(&projects, Cut::Only(gone) if gone.is_empty()) {
                        self.wait(day, Mark::of(day, &projects));
                    }
                    if left {
                        self.cold.swept.insert(day, cut);
                    } else {
                        self.cold.swept.remove(&day);
                    }
                }
                Err(e) => {
                    failed.insert(day);
                    report(day, &e);
                }
            }
            drop(held);
        }
        // The objects of what was cut go now, not at the uploaders' next
        // minute.
        if cut_any {
            self.cold.nudge();
        }
        Ok(())
    }

    /// Whether `cut` would delete from the cold files of `day` what was
    /// not deleted before.
    fn cold_needs(&self, day: Date, cut: &DayCut) -> bool {
        !cut.is_empty() && self.cold.swept.get(&day) != Some(cut)
    }

    /// Deletes what `cut` takes from the cold files of `day`: the minute
    /// day whole when its minutes go, and both days when no project's
    /// file is left. Whether any is left.
    fn cut_cold(&self, root: &Path, day: Date, cut: &DayCut) -> Result<bool> {
        let mut left = 0;
        for (dir, kind) in roots(root) {
            if !layout::day_dir(&dir, day).exists() {
                continue;
            }
            let whole = cut.whole() || (kind == Kind::MetricMinutes && cut.minutes);
            if whole {
                self.trash_cold(&dir, kind, day)?;
            } else {
                left += self.cut_files(&dir, kind, day, &cut.projects)?;
            }
        }
        if left == 0 {
            for (dir, kind) in roots(root) {
                if layout::day_dir(&dir, day).exists() {
                    self.trash_cold(&dir, kind, day)?;
                }
            }
        }
        Ok(left > 0)
    }

    /// Deletes the files of the projects `cut` takes from each segment of
    /// `day` in the cold root `dir`, with their stubs, tombstones first
    /// when the root has a store. How many files of a project are left.
    fn cut_files(&self, dir: &Path, kind: Kind, day: Date, cut: &Cut) -> Result<usize> {
        let mut left = 0;
        for seq in layout::segments(dir, day)? {
            let seg = layout::segment_dir(dir, day, seq);
            let (gone, kept): (Vec<_>, Vec<_>) = layout::files(kind, &seg)?
                .into_iter()
                .partition(|(project, _)| cut.takes(*project));
            // The server's marks, of project 0, keep no day on their own.
            left += kept.iter().filter(|(project, _)| *project != 0).count();
            let projects: Vec<u64> = (gone.iter().map(|(p, _)| *p))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if self.cold.stores(kind) {
                tombstones(dir, day, seq, &projects)?;
            }
            // Both of a file a crash left local and remote go.
            for project in projects {
                layout::remove_file(&layout::file(kind, &seg, project))?;
                layout::remove_file(&layout::stub(kind, &seg, project))?;
            }
            layout::sync_dir(&seg)?;
        }
        Ok(left)
    }

    /// Deletes `day` of the cold root `dir` whole: tombstones first when
    /// the root has a store, then renamed into `.trash` and removed.
    fn trash_cold(&self, dir: &Path, kind: Kind, day: Date) -> Result<()> {
        tombstone_day(dir, kind, day, self.cold.stores(kind))?;
        let target = day_dirs::dir_to_trash(dir, &layout::day_dir(dir, day), day)?;
        remove_dir(&target)
    }
}

#[cfg(test)]
#[path = "cold_retention_tests.rs"]
mod tests;
