//! Deletes the metrics each project keeps no longer, as
//! `src/traces/retention.rs` deletes spans, by the same [`Policy`] and
//! [`Cut`]: a day past the retention of every project goes whole, an
//! older day loses the documents of each project whose retention it
//! outlived, and a day older than [`MINUTE_DAYS`] loses its minute rows
//! and minute marks. A merge takes them off the disk. See "Retention,
//! cold tier, backup and removal" under "Metrics" in docs/design.md.
//!
//! Only days before the writer's window are cut: no point lands in them
//! again and every hour of them is built, so a cut never races a write
//! and no hour is built from minutes the cut took. The settings are read
//! at the start of each pass and again under [`MetricLock`] right before
//! each day is deleted from, which the SQLite writer holds while it saves
//! a change of `metrics_days`.
//!
//! The marks of what was cut go to `metric_days` through [`LogDays`], as
//! the trace writer's go to `trace_days`, and a pass that went over every
//! day and failed on none vouches for a removed project with
//! [`Mark::Pass`], which sets `removed_projects.metrics_cut`.

use super::{
    days,
    minutes::BEHIND,
    read::MINUTE_DAYS,
    store::{self, Doc, WRITER_HEAP},
};
use crate::{
    logs::store::{
        day_dirs,
        log_days::{LogDays, Mark},
        retention::{Cut, Policy},
    },
    retention::MetricLock,
    self_report,
    time::{DAY_NS, day_of},
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tantivy::{
    Index, IndexWriter, ReloadPolicy, Term,
    collector::Count,
    indexer::NoMergePolicy,
    query::{BooleanQuery, Occur, Query, TermQuery},
    schema::IndexRecordOption,
};

/// The directory in the metric directory `root` that
/// [`crate::retention::MetricLock`] locks across processes, as
/// [`crate::traces::store::lock_dir`] is the trace writer's. A dot keeps
/// it out of the days and of backups.
pub fn lock_dir(root: &Path) -> PathBuf {
    root.join(".retention")
}

type Read = Box<dyn FnMut() -> Result<HashMap<u64, u32>> + Send>;

/// What one day is cut by: the projects, and whether its minute rows go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DayCut {
    pub(crate) projects: Cut,
    pub(crate) minutes: bool,
}

impl DayCut {
    /// Whether it takes nothing.
    fn is_empty(&self) -> bool {
        !self.minutes && matches!(&self.projects, Cut::Only(gone) if gone.is_empty())
    }

    /// Whether it takes the whole day.
    fn whole(&self) -> bool {
        matches!(&self.projects, Cut::AllBut(kept) if kept.is_empty())
    }
}

/// The metric writer's retention: the days each project keeps and what
/// the passes so far deleted.
pub struct Retention {
    policy: Policy,
    read: Read,
    lock: MetricLock,
    /// Days younger than this stay hot. `None` keeps every day hot.
    pub hot_days: Option<u32>,
    /// Where the marks of what was cut wait for the usage flush.
    marks: LogDays,
    /// The cut each day was last swept with. No day before the window is
    /// written again, so it holds until the settings change.
    swept: HashMap<Date, DayCut>,
    /// Whether the metric directory was listed for [`Mark::Absent`].
    listed: bool,
    /// The marks of days cut hot or cold that wait for the other tier of
    /// the same day to be cut too: a day is marked cut only once neither
    /// holds what went.
    waiting: Vec<(Date, Mark)>,
    /// The cold tier.
    pub(super) cold: turn::Cold,
}

impl Retention {
    /// Metrics kept `days` unless `read` returns a setting of the
    /// project's own, by project id, which changes only while `lock` is
    /// held.
    pub fn new(
        days: u32,
        read: impl FnMut() -> Result<HashMap<u64, u32>> + Send + 'static,
        lock: MetricLock,
    ) -> Self {
        Self {
            policy: Policy::new(days, HashMap::new()),
            read: Box::new(read),
            lock,
            hot_days: None,
            marks: LogDays::default(),
            swept: HashMap::new(),
            listed: false,
            waiting: Vec::new(),
            cold: turn::Cold::default(),
        }
    }

    /// Turns closed days older than `hot_days` cold, none when `None`.
    #[must_use]
    pub fn with_hot_days(mut self, hot_days: Option<u32>) -> Self {
        self.hot_days = hot_days;
        self
    }

    /// The marks of what the passes cut, for the usage flush.
    pub fn marks(&self) -> LogDays {
        self.marks.clone()
    }

    fn refresh(&mut self) -> Result<()> {
        let projects = (self.read)().context("reading the retention settings")?;
        self.policy = self.policy.with_projects(projects);
        Ok(())
    }

    /// What retention takes from `day` at `now`, unix nanoseconds, by the
    /// settings it read last. Project 0, the server's markers, stays while
    /// any project keeps the day.
    pub fn cut(&self, day: Date, now: i64) -> DayCut {
        let projects = match self.policy.cut(day, now) {
            Cut::AllBut(kept) if !kept.is_empty() => {
                Cut::AllBut(kept.into_iter().chain([0]).collect())
            }
            cut => cut,
        };
        let minutes = day < day_of(now - DAY_NS * MINUTE_DAYS);
        DayCut { projects, minutes }
    }

    /// Deletes what expired at `now` from the metric directory `root`,
    /// hot and cold, for at most about `budget` beyond the first hot day
    /// it deletes from; the rest waits for the next pass. A day that fails
    /// is reported and skipped, and so is a day turning cold. Settings
    /// that cannot be read stop the pass before it deletes anything.
    pub fn pass(&mut self, root: &Path, now: i64, budget: Duration) -> Result<bool> {
        let deadline = Instant::now().checked_add(budget);
        self.refresh()?;
        day_dirs::empty_trash(root, report_trash);
        day_dirs::empty_trash(&super::cold::minutes_root(root), report_trash);
        let found = days::on_disk(root)?;
        let cold = super::cold::read::days(root)?;
        if !self.listed {
            self.listed = true;
            let present: BTreeSet<Date> = found.iter().chain(&cold).copied().collect();
            // As for logs: a directory that holds no day marks nothing,
            // since a restore that brought SQLite back first looks the same.
            if !present.is_empty() {
                self.marks.mark(Mark::Absent(present));
            }
        }
        self.swept.retain(|day, _| found.contains(day));
        let first = window_first(now);
        let mut failed = BTreeSet::new();
        for day in found.into_iter().filter(|d| *d < first) {
            if self.cold.busy(day) {
                failed.insert(day);
                continue;
            }
            match self.sweep_day(root, day, now) {
                Ok(Ok(true)) if deadline.is_some_and(|d| Instant::now() >= d) => {
                    // The cold days are not cut yet: their marks wait.
                    self.release(|day| failed.contains(&day) || cold.contains(&day));
                    return Ok(false);
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    failed.insert(day);
                    report(day, &e);
                }
                Err(e) => return Err(e),
            }
        }
        self.cold_pass(root, now, &mut failed)?;
        self.release(|day| failed.contains(&day));
        Ok(failed.is_empty())
    }

    /// Holds `mark` of `day` back until the other tier of the day is cut
    /// too, once: a day tried again each pass, as one whose compaction
    /// keeps failing, adds none again.
    fn wait(&mut self, day: Date, mark: Mark) {
        let mark = (day, mark);
        if !self.waiting.contains(&mark) {
            self.waiting.push(mark);
        }
    }

    /// Marks the days waiting that `hold` does not hold back.
    fn release(&mut self, hold: impl Fn(Date) -> bool) {
        for (day, mark) in std::mem::take(&mut self.waiting) {
            if hold(day) {
                self.waiting.push((day, mark));
            } else {
                self.marks.mark(mark);
            }
        }
    }

    /// Vouches that each project removed before the day a clean pass at
    /// `now` vouches for has no metric left, hot and cold.
    pub fn vouch(&self, now: i64) {
        if self.policy.removes() {
            self.marks.mark(Mark::Pass(vouched(now)));
        }
    }

    /// Deletes what expired at `now` from `day`. Returns whether it wrote
    /// to the disk. The outer error is settings that cannot be read, which
    /// stops the pass; the inner one is this day's.
    fn sweep_day(&mut self, root: &Path, day: Date, now: i64) -> Result<Result<bool>> {
        let cut = match self.cut_on(root, day, now) {
            Ok(cut) => cut,
            Err(e) => return Ok(Err(e)),
        };
        if !self.needs(day, &cut) {
            return Ok(Ok(false));
        }
        let lock = self.lock.clone();
        let held = lock
            .hold_all()
            .context("taking the metric retention lock")?;
        self.refresh()?;
        let cut = match self.cut_on(root, day, now) {
            Ok(cut) => cut,
            Err(e) => return Ok(Err(e)),
        };
        if !self.needs(day, &cut) {
            return Ok(Ok(false));
        }
        let deleted = if cut.whole() {
            trash(root, day).map(|()| true)
        } else {
            delete(root, day, &cut)
        };
        // Under the lock and with the cut it deleted by, as for spans. A
        // cut of minutes alone is no project's.
        let projects = self.policy.cut(day, now);
        if deleted.is_ok() && !matches!(&projects, Cut::Only(gone) if gone.is_empty()) {
            self.wait(day, Mark::of(day, &projects));
        }
        drop(held);
        let wrote = match deleted {
            Err(e) => return Ok(Err(e)),
            Ok(wrote) => wrote,
        };
        if !cut.whole() {
            if let Err(e) = compact(root, day) {
                return Ok(Err(e));
            }
            self.swept.insert(day, cut);
        }
        Ok(Ok(wrote))
    }

    /// [`Retention::cut`] of `day` in `root`, whose minutes stay while a
    /// segment of it has not ended: its hours may not all be built, as
    /// after a crash of an older release.
    fn cut_on(&self, root: &Path, day: Date, now: i64) -> Result<DayCut> {
        let mut cut = self.cut(day, now);
        if cut.minutes && store::segments(root, day)?.iter().any(|(_, ended)| !ended) {
            cut.minutes = false;
        }
        Ok(cut)
    }

    /// Whether `cut` would delete from `day` what was not deleted before.
    fn needs(&self, day: Date, cut: &DayCut) -> bool {
        !cut.is_empty() && self.swept.get(&day) != Some(cut)
    }
}

/// The first day of the writer's window at `now`: no day before it is
/// written again.
pub fn window_first(now: i64) -> Date {
    day_of(now - BEHIND * 1_000_000_000)
}

/// The documents `cut` takes, by the fields of a segment: the projects'
/// documents but the bounds, which belong to no project, and the minute
/// rows and marks when the minutes go.
fn query(cut: &DayCut) -> Box<dyn Query> {
    let f = store::schema().1;
    let term = |field, v: u64| -> Box<dyn Query> {
        Box::new(TermQuery::new(
            Term::from_field_u64(field, v),
            IndexRecordOption::Basic,
        ))
    };
    let projects: Box<dyn Query> = Box::new(BooleanQuery::new(vec![
        (Occur::Must, cut.projects.query(f.project)),
        (Occur::MustNot, term(f.doc, Doc::Bounds.code())),
    ]));
    let mut any = vec![(Occur::Should, projects)];
    if cut.minutes {
        for doc in [Doc::Minute, Doc::Mark] {
            any.push((Occur::Should, term(f.doc, doc.code())));
        }
    }
    Box::new(BooleanQuery::new(any))
}

/// Marks what `cut` takes from each segment of `day` deleted and commits
/// that. Whether it found any.
fn delete(root: &Path, day: Date, cut: &DayCut) -> Result<bool> {
    let query = query(cut);
    let mut wrote = false;
    for (number, _) in store::segments(root, day)? {
        let index = Index::open_in_dir(store::segment_dir(root, day, number))?;
        let reader: tantivy::IndexReader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        if reader.searcher().search(&*query, &Count)? == 0 {
            continue;
        }
        let mut writer: IndexWriter = index.writer_with_num_threads(1, WRITER_HEAP)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        writer.delete_query(query.box_clone())?;
        writer.commit()?;
        wrote = true;
    }
    Ok(wrote)
}

/// Rewrites the segments of `day` whose index holds deleted documents,
/// so they leave the disk, and deletes the day when no document is left.
fn compact(root: &Path, day: Date) -> Result<()> {
    let mut left = 0;
    for (number, _) in store::segments(root, day)? {
        let index = Index::open_in_dir(store::segment_dir(root, day, number))?;
        let deleted: Vec<_> = index
            .searchable_segment_metas()?
            .iter()
            .filter(|m| m.has_deletes())
            .map(tantivy::index::SegmentMeta::id)
            .collect();
        if !deleted.is_empty() {
            let mut writer: IndexWriter = index.writer_with_num_threads(1, WRITER_HEAP)?;
            writer.set_merge_policy(Box::new(NoMergePolicy));
            writer.merge(&deleted).wait()?;
            writer.wait_merging_threads()?;
        }
        let reader: tantivy::IndexReader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        left += reader.searcher().num_docs();
    }
    if left == 0 {
        trash(root, day)?;
    }
    Ok(())
}

/// Deletes the whole of `day`: renamed into `.trash` first, so a read sees
/// all of it or none.
fn trash(root: &Path, day: Date) -> Result<()> {
    let target = day_dirs::to_trash(root, day)?;
    std::fs::remove_dir_all(&target)?;
    Ok(())
}

/// The day a clean pass at `now` vouches for: a project removed before it
/// has no metric left. A point of the project may land up to
/// [`BEHIND`] back, into a day of the window, which the pass does not
/// cut, so that is the day before the window's first.
fn vouched(now: i64) -> Date {
    let first = window_first(now);
    first.yesterday().unwrap_or(first)
}

fn report(day: Date, e: &anyhow::Error) {
    self_report::warn(
        "metric writer",
        format_args!("retention of {day}, skipped until the next pass: {e:#}"),
    );
}

fn report_trash(e: &anyhow::Error) {
    self_report::warn("metric writer", format_args!("emptying the trash: {e:#}"));
}

#[path = "cold_retention.rs"]
mod cold_cut;
#[path = "cold_turn.rs"]
pub mod turn;

#[cfg(test)]
#[path = "retention_tests.rs"]
mod tests;
