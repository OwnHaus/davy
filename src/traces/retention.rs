//! Deletes the spans each project keeps no longer, as `src/logs/retention.rs`
//! deletes logs, by the same [`Policy`] and [`Cut`]: a day past the
//! retention of every project goes whole, a younger day loses the spans of
//! each project whose retention it outlived, and a merge takes them off the
//! disk. A day left with no span goes too.
//!
//! The settings are read at the start of each pass and again right before
//! each day is deleted from, under [`TraceLock`]: the SQLite writer holds
//! it while it saves a change of `traces_days`, and the CLI holds the lock
//! on the trace directory it also takes. The log writer's lock is not
//! taken, so a cut of spans never holds up a change of logs or errors.
//!
//! A pass that went over every day and failed on none marks it, so a
//! project being removed is forgotten once its spans are gone too (see
//! "Removing a project" in docs/design.md). A span may end up to
//! [`super::super::MAX_AHEAD`] past when it arrived, so with spans taken
//! the mark vouches only for the days before yesterday.

use super::{State, WRITER_HEAP};
use crate::{
    logs::store::{
        cold::{cold_days, layout},
        day_dirs::{self, Entry, Stray, real_dir},
        log_days::Mark,
        parse_day,
        retention::{Cut, Policy},
    },
    retention::TraceLock,
    self_report,
    time::day_of,
};
use anyhow::{Context as _, Result};
use jiff::civil::Date;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    time::{Duration, Instant},
};
use tantivy::{
    Index, IndexReader, IndexWriter, ReloadPolicy, collector::Count, index::SegmentId,
    indexer::NoMergePolicy,
};

type Read = Box<dyn FnMut() -> Result<HashMap<u64, u32>> + Send>;

/// The trace writer's retention: the days each project keeps and what the
/// passes so far deleted.
pub struct Retention {
    policy: Policy,
    read: Read,
    pub(super) lock: TraceLock,
    /// Whether the writer takes spans, so one may still land today or
    /// tomorrow. Only then do days turn cold.
    pub(super) ingest: bool,
    /// Days younger than this stay hot. `None` keeps every day hot.
    pub(super) hot_days: Option<u32>,
    /// The cut each day was last swept with, until a span is written to it.
    swept: HashMap<Date, Cut>,
    /// The cut each day was last marked with by this server.
    marked: HashMap<Date, Cut>,
    /// The strays a pass has reported, so each is reported once.
    strays: HashSet<String>,
    /// Whether the trace directory was listed for [`Mark::Absent`].
    listed: bool,
}

/// What deleting from one day left to do.
enum Deleted {
    Nothing,
    Day,
    Marked {
        index: Index,
        writer: Box<IndexWriter>,
        reader: IndexReader,
    },
}

impl Retention {
    /// Spans kept `days` unless `read` returns a setting of the project's
    /// own, by project id, which changes only while `lock` is held.
    pub fn new(
        days: u32,
        read: impl FnMut() -> Result<HashMap<u64, u32>> + Send + 'static,
        lock: TraceLock,
    ) -> Self {
        Self {
            policy: Policy::new(days, HashMap::new()),
            read: Box::new(read),
            lock,
            ingest: true,
            hot_days: None,
            swept: HashMap::new(),
            marked: HashMap::new(),
            strays: HashSet::new(),
            listed: false,
        }
    }

    /// Turns days older than `hot_days` cold, none when it is `None`,
    /// when the writer takes spans. See "Cold span files" in
    /// docs/design.md.
    #[must_use]
    pub fn with_hot_days(mut self, hot_days: Option<u32>) -> Self {
        self.hot_days = hot_days;
        self
    }

    pub(super) fn refresh(&mut self) -> Result<()> {
        let projects = (self.read)().context("reading the retention settings")?;
        self.policy = self.policy.with_projects(projects);
        Ok(())
    }

    /// Deletes what expired at `now`, for at most about `budget` beyond the
    /// first day it deletes from; the rest waits for the next pass. A day
    /// that fails is reported and skipped. Settings that cannot be read
    /// stop the pass before it deletes anything. A trace directory that is
    /// not there holds no day.
    pub(super) fn pass(&mut self, state: &mut State, now: i64, budget: Duration) -> Result<()> {
        let deadline = Instant::now().checked_add(budget);
        self.refresh()?;
        for day in state.written.drain() {
            self.swept.remove(&day);
        }
        let root = state.root.clone();
        day_dirs::empty_trash(&root, report_trash);
        // A symlink is not a day, so a deletion never leaves the root.
        let entries: Vec<_> = match std::fs::read_dir(&root) {
            Ok(entries) => entries.map(|e| e.map(|e| day_dirs::entry(&e))).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let mut clean = entries.iter().all(Result::is_ok);
        let mut found = self.list(state, entries);
        found.sort_unstable();
        self.swept.retain(|day, _| found.contains(day));
        self.marked.retain(|day, _| found.contains(day));
        let ahead = found.last().is_some_and(|d| *d >= day_of(now));
        clean &= state.cold_retention(self, now)?;
        for day in found {
            match self.sweep_day(state, day, now)? {
                Ok(wrote) => {
                    if wrote && deadline.is_some_and(|d| Instant::now() >= d) {
                        return Ok(());
                    }
                }
                Err(e) => {
                    clean = false;
                    report(day, &e);
                }
            }
        }
        if clean && self.policy.removes() {
            state.days.mark(Mark::Pass(self.vouched(now, ahead)));
        }
        Ok(())
    }

    /// The day a clean pass at `now` marks: a project removed before it
    /// has no span left. A 0-day cut takes the days before today, and a
    /// span that arrived before the removal may end up to a day later, so
    /// with spans taken, or a day of today or later on the disk, that is
    /// yesterday. Without either, no span can be on today or later, and a
    /// pass vouches for today as the log writer's does.
    fn vouched(&self, now: i64, ahead: bool) -> Date {
        let today = day_of(now);
        if self.ingest || ahead {
            today.yesterday().unwrap_or(today)
        } else {
            today
        }
    }

    /// The days in the listing `entries` of the root. Reports what is not
    /// a day, and marks the counts of a day the listing lacks once.
    fn list(
        &mut self,
        state: &State,
        entries: impl IntoIterator<Item = std::io::Result<Entry>>,
    ) -> Vec<Date> {
        let (mut found, mut strays) = (Vec::new(), HashSet::new());
        let (mut present, mut unread) = (BTreeSet::new(), false);
        for entry in entries {
            match entry {
                Ok(Entry::Day(day)) => found.push(day),
                Ok(Entry::Stray(stray)) => {
                    if self.strays.insert(stray.name.clone()) {
                        report_stray(&state.root, &stray);
                    }
                    present.extend(parse_day(&stray.name));
                    strays.insert(stray.name);
                }
                Ok(Entry::Other) => {}
                Err(e) => {
                    unread = true;
                    report_entry(&e.into());
                }
            }
        }
        // A cold day keeps its spans in the cold directory.
        match cold_days(&state.root) {
            Ok(days) => present.extend(days),
            Err(e) => {
                unread = true;
                report_entry(&e);
            }
        }
        // As for logs: a directory that holds no day marks nothing, since
        // a restore that brought SQLite back first looks the same.
        present.extend(found.iter().copied());
        if !unread && !self.listed {
            self.listed = true;
            if !present.is_empty() {
                state.days.mark(Mark::Absent(present));
            }
        }
        self.strays.retain(|name| strays.contains(name));
        found
    }

    /// What retention deletes from `day` at `now`, by the settings it
    /// read last.
    pub(super) fn cut(&self, day: Date, now: i64) -> Cut {
        self.policy.cut(day, now)
    }

    /// The cut `day` was last swept with, until a span is written to it.
    pub(super) fn swept(&self, day: Date) -> Option<&Cut> {
        self.swept.get(&day)
    }

    /// Whether `cut` would delete from `day` what was not deleted before.
    pub(super) fn needs(&self, day: Date, cut: &Cut) -> bool {
        match cut {
            Cut::Only(gone) if gone.is_empty() => false,
            _ => self.swept.get(&day) != Some(cut),
        }
    }

    /// Deletes what expired at `now` from `day`. Returns whether it wrote
    /// to the disk. The outer error is settings that cannot be read, which
    /// stops the pass; the inner one is this day's.
    fn sweep_day(&mut self, state: &mut State, day: Date, now: i64) -> Result<Result<bool>> {
        if !self.needs(day, &self.policy.cut(day, now)) {
            return Ok(Ok(false));
        }
        // An index has one writer at a time.
        if let Err(e) = state.close(day) {
            return Ok(Err(e));
        }
        let lock = self.lock.clone();
        let held = lock.hold_all().context("taking the trace retention lock")?;
        self.refresh()?;
        let cut = self.policy.cut(day, now);
        if !self.needs(day, &cut) {
            return Ok(Ok(false));
        }
        let deleted = self.delete(state, day, &cut);
        // Under the lock and with the cut it deleted by, as for logs.
        match &deleted {
            Ok(Deleted::Nothing) if self.marked.get(&day) == Some(&cut) => {}
            Ok(Deleted::Nothing | Deleted::Marked { .. }) => {
                state.days.mark(Mark::of(day, &cut));
                self.marked.insert(day, cut.clone());
            }
            Ok(Deleted::Day) | Err(_) => {}
        }
        // The deletion is committed, so a change saved from here on comes
        // after it.
        drop(held);
        let wrote = match deleted {
            Err(e) => return Ok(Err(e)),
            Ok(Deleted::Day) => return Ok(Ok(true)),
            Ok(Deleted::Nothing) => false,
            Ok(Deleted::Marked {
                index,
                writer,
                reader,
            }) => match self.compact(state, day, &cut, &index, *writer, &reader) {
                Err(e) => return Ok(Err(e)),
                Ok(false) => return Ok(Ok(true)),
                Ok(true) => true,
            },
        };
        self.swept.insert(day, cut);
        Ok(Ok(wrote))
    }

    /// Marks what `cut` takes from `day` deleted and commits that, or
    /// deletes the whole day when `cut` keeps nothing. A day with nothing
    /// left to mark that still holds deleted spans is handed on to merge.
    fn delete(&mut self, state: &mut State, day: Date, cut: &Cut) -> Result<Deleted> {
        // A hot day a failure left half cold goes, unmarked: its spans are
        // in a segment, which the cold pass cuts.
        if state.unseal(day)? {
            return Ok(Deleted::Day);
        }
        if matches!(cut, Cut::AllBut(kept) if kept.is_empty()) {
            self.trash(state, day, cut)?;
            return Ok(Deleted::Day);
        }
        let dir = state.root.join(day.to_string());
        // The pass saw a real directory, but it may have been swapped since.
        anyhow::ensure!(real_dir(&dir)?, "{} is gone", dir.display());
        // Opened without the schema check ingest makes, so days of any
        // release are cut: a later schema change must keep the name and
        // type of the `project` field, or old days stop being cut.
        let index = Index::open_in_dir(&dir)?;
        let reader: IndexReader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let query = cut.query(state.fields.project);
        let marked = reader.searcher().search(&*query, &Count)? > 0;
        let metas = index.searchable_segment_metas()?;
        if !marked && !metas.iter().any(tantivy::index::SegmentMeta::has_deletes) {
            return Ok(Deleted::Nothing);
        }
        let mut writer: IndexWriter = index.writer_with_num_threads(1, WRITER_HEAP)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        if marked {
            writer.delete_query(query)?;
            writer.commit()?;
        }
        Ok(Deleted::Marked {
            index,
            writer: Box::new(writer),
            reader,
        })
    }

    /// Rewrites the segments of `day` that hold deleted spans, so they
    /// leave the disk, and deletes the day when nothing is left. Returns
    /// whether the day is kept.
    fn compact(
        &mut self,
        state: &mut State,
        day: Date,
        cut: &Cut,
        index: &Index,
        mut writer: IndexWriter,
        reader: &IndexReader,
    ) -> Result<bool> {
        let deleted: Vec<SegmentId> = index
            .searchable_segment_metas()?
            .iter()
            .filter(|m| m.has_deletes())
            .map(tantivy::index::SegmentMeta::id)
            .collect();
        if !deleted.is_empty() {
            writer.merge(&deleted).wait()?;
        }
        writer.wait_merging_threads()?;
        reader.reload()?;
        if reader.searcher().num_docs() > 0 {
            return Ok(true);
        }
        self.trash(state, day, cut).map(|()| false)
    }

    /// Deletes the whole of hot `day`: renamed into `.trash` first, so a
    /// read sees all of it or none, and its counts marked gone. When
    /// segments hold more of the day, only what the cut took is gone, and
    /// marked once; a day whose segments cannot be listed is taken to have
    /// some.
    fn trash(&mut self, state: &mut State, day: Date, cut: &Cut) -> Result<()> {
        state.close(day)?;
        self.swept.remove(&day);
        let target = day_dirs::to_trash(&state.root, day)?;
        let cold = !layout::segments(&state.root, day).is_ok_and(|s| s.is_empty());
        if !cold {
            state.days.mark(Mark::AllBut(day, Vec::new()));
        } else if self.marked.get(&day) != Some(cut) {
            state.days.mark(Mark::of(day, cut));
            self.marked.insert(day, cut.clone());
        }
        std::fs::remove_dir_all(&target)?;
        Ok(())
    }
}

fn report(day: Date, e: &anyhow::Error) {
    self_report::warn(
        "trace writer",
        format_args!("retention of {day}, skipped until the next pass: {e:#}"),
    );
}

/// Reports `stray` with its path quoted and escaped, so a name with a
/// newline or a terminal escape cannot forge a line of the log.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the escaping of Debug is the point"
)]
fn report_stray(root: &std::path::Path, stray: &Stray) {
    self_report::warn(
        "trace writer",
        format_args!(
            "{:?} {}, so it is not read, written or deleted until it is moved away",
            root.join(&stray.name),
            stray.why
        ),
    );
}

fn report_entry(e: &anyhow::Error) {
    self_report::warn(
        "trace writer",
        format_args!("retention skipped an entry it cannot read: {e:#}"),
    );
}

fn report_trash(e: &anyhow::Error) {
    self_report::warn("trace writer", format_args!("emptying the trash: {e:#}"));
}

#[cfg(test)]
#[path = "retention_tests.rs"]
mod tests;
