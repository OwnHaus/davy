//! Reading cold days for a search, a count or a histogram.
//!
//! A day is read as its hot index, if it has one, and its segments, except
//! that a hot day sealed for a segment that exists is left out: that
//! segment holds the same logs. The segments are listed first and again
//! once the day is read. A day that turned cold in between, or lost a
//! segment to retention, makes the pass start over, as a day deleted while
//! it is read does: so no log is read twice or missed.
//!
//! Blocks are read newest first, as their headers order them, and a search
//! stops once no block left can hold a log newer than those it has. A scan
//! has a time budget. When it runs out, what was found is returned with
//! the part of the window not read, and a search drops what it found in
//! that part, so a page that follows misses nothing.
//!
//! A count takes a block whose rows all fall in one bucket and all match
//! from its header, after checking its checksum, so a corrupt block is
//! left out of a count as it is out of a search.
//!
//! A file in the object store is read through its stub, by range. The
//! store failing stops the pass as the budget does; an answer that fails
//! a check is a corrupt block. See "Reads" under "Object storage" in
//! docs/design.md.

use super::{
    super::{LogQuery, days, hit::Row},
    block::Block,
    file::ColdFile,
    format::Header,
    layout,
    query::Matcher,
    source::{self, Seg, Store, missing},
};
use crate::cold_store::Kind;
use anyhow::{Result, bail};
use jiff::civil::Date;
use serde::Serialize;
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// How long a search reads cold files at most, unless asked otherwise.
pub const BUDGET: Duration = Duration::from_secs(5);

/// What a pass read of the cold tier. Absent when it read no cold file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ColdScan {
    /// The first and last nanosecond of the window that lie in the cold
    /// days read.
    pub from_ns: i64,
    pub to_ns: i64,
    /// How long reading cold files took.
    pub took_ms: u64,
    /// Rows decompressed and checked.
    pub rows: u64,
    /// When the budget ran out: the part of the window from its start to
    /// here was not wholly read.
    pub unscanned_to_ns: Option<i64>,
    /// Files, blocks and their rows left out because a check failed. Each
    /// is reported as a warning.
    pub corrupt_files: u64,
    pub corrupt_blocks: u64,
    pub corrupt_rows: u64,
    /// Whether the object store failed or could not be reached, which
    /// stopped the pass at `unscanned_to_ns` as the budget would have.
    pub store_failed: bool,
}

/// Text a pass fails with when a day changed tier while it was read, so
/// that `retrying` runs it again.
pub(in crate::logs::store) const CHANGED: &str = "a day changed tier while it was read";

/// The days with logs from `since` to `until`, hot, cold or both, newest
/// first.
pub(in crate::logs::store) fn days(root: &Path, since: i64, until: i64) -> Result<Vec<Date>> {
    let mut all = days::current(root)?;
    all.extend(layout::days(root)?);
    all.sort_unstable_by(|a, b| b.cmp(a));
    all.dedup();
    let (first, last) = (crate::time::day_of(since), crate::time::day_of(until));
    all.retain(|d| (first..=last).contains(d));
    Ok(all)
}

/// What of one day a pass reads.
pub(in crate::logs::store) struct Parts {
    day: Date,
    /// Whether to read the hot index.
    pub(in crate::logs::store) hot: bool,
    /// The segments to read, as listed before the hot day was looked at.
    pub(in crate::logs::store) segments: Vec<u32>,
}

impl Parts {
    pub(in crate::logs::store) fn of(root: &Path, day: Date) -> Result<Self> {
        let segments = layout::segments(root, day)?;
        let seal = layout::seal(&root.join(day.to_string()))?;
        Ok(Self {
            day,
            hot: seal.is_none_or(|s| !segments.contains(&s)),
            segments,
        })
    }

    /// The directories of the segments to read, newest first.
    pub(in crate::logs::store) fn segment_dirs(&self, root: &Path) -> Vec<std::path::PathBuf> {
        let dirs = self.segments.iter().rev();
        dirs.map(|s| layout::segment_dir(root, self.day, *s))
            .collect()
    }

    /// Fails with [`CHANGED`] when the day's segments are not those read.
    pub(in crate::logs::store) fn unchanged(&self, root: &Path) -> Result<()> {
        if layout::segments(root, self.day)? != self.segments {
            bail!(CHANGED);
        }
        Ok(())
    }
}

/// One file of a day, open, with what matches in it.
struct Open {
    file: ColdFile<Seg>,
    path: std::path::PathBuf,
    project: u64,
    matcher: usize,
    /// Whether its object is gone, so its blocks are left out.
    gone: bool,
}

/// A block a pass may read: its file, its number and its header.
#[derive(Clone, Copy)]
struct Candidate {
    file: usize,
    block: usize,
    header: Header,
}

/// A cold pass over the days of one query.
pub(in crate::logs::store) struct Scan<'q> {
    q: &'q LogQuery,
    budget: Duration,
    started: Option<Instant>,
    /// When the budget started, if before the first cold file: a grouped
    /// count's one budget covers its hot days too.
    clock: Option<Instant>,
    /// One matcher for each kind of day: with or without `values` and
    /// `pattern`.
    matchers: Vec<((bool, bool), Matcher)>,
    info: ColdScan,
    /// The object store, looked up when a stub is first met.
    store: Option<Store>,
}

impl<'q> Scan<'q> {
    pub(in crate::logs::store) fn new(q: &'q LogQuery, budget: Duration) -> Self {
        Self {
            q,
            budget,
            started: None,
            clock: None,
            matchers: Vec::new(),
            info: ColdScan::default(),
            store: None,
        }
    }

    /// A pass whose budget started at `clock`, before it opened a file.
    pub(in crate::logs::store) fn with_clock(
        q: &'q LogQuery,
        budget: Duration,
        clock: Instant,
    ) -> Self {
        Self {
            clock: Some(clock),
            ..Self::new(q, budget)
        }
    }

    /// When the budget started.
    fn begun(&self) -> Option<Instant> {
        self.clock.or(self.started)
    }

    /// Whether the budget ran out.
    pub(in crate::logs::store) fn out_of_time(&self) -> bool {
        self.info.unscanned_to_ns.is_some()
    }

    /// Where the budget ran out: from the window's start to here, not all
    /// was read.
    pub(in crate::logs::store) fn unscanned_to(&self) -> Option<i64> {
        self.info.unscanned_to_ns
    }

    /// What the pass read, none if it opened no cold file.
    pub(in crate::logs::store) fn finish(mut self) -> Option<ColdScan> {
        let started = self.started?;
        self.info.took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(self.info)
    }

    /// The newest `need` logs of `parts`' segments that match, newest
    /// first, with their projects. Fewer when the budget runs out.
    pub(in crate::logs::store) fn top(
        &mut self,
        root: &Path,
        parts: &Parts,
        need: usize,
    ) -> Result<Vec<(u64, Row)>> {
        let mut found: Vec<(u64, Row)> = Vec::new();
        if need == 0 || parts.segments.is_empty() {
            return Ok(found);
        }
        let (mut files, mut candidates) = self.open(root, parts)?;
        candidates.sort_by_key(|c| std::cmp::Reverse(c.header.max_ts));
        for c in candidates {
            if found.len() >= need && c.header.max_ts < found[need - 1].1.ts {
                break;
            }
            let Some(rows) = self.read(&mut files, c)? else {
                break;
            };
            let project = files[c.file].project;
            found.extend(rows.into_iter().map(|r| (project, r)));
            found.sort_by_key(|f| std::cmp::Reverse(f.1.ts));
            found.truncate(need);
        }
        Ok(found)
    }

    /// Adds the logs of `parts`' segments that match to `counts`, in the
    /// buckets of `step` nanoseconds from `from`.
    pub(in crate::logs::store) fn count(
        &mut self,
        root: &Path,
        parts: &Parts,
        (from, step): (i64, i64),
        counts: &mut [u64],
    ) -> Result<()> {
        self.each(root, parts, &mut Buckets { from, step, counts })
    }

    /// Hands each block of `parts`' segments that may match to `sink`:
    /// from its header when every row matches and `sink` takes it whole,
    /// once its checksum holds, else as the rows that match.
    pub(super) fn each(&mut self, root: &Path, parts: &Parts, sink: &mut dyn Rows) -> Result<()> {
        if parts.segments.is_empty() {
            return Ok(());
        }
        let (mut files, mut candidates) = self.open(root, parts)?;
        candidates.sort_by_key(|c| std::cmp::Reverse(c.header.max_ts));
        for c in candidates {
            let (h, project) = (c.header, files[c.file].project);
            let matcher = &self.matchers[files[c.file].matcher].1;
            if matcher.counts_whole(&h) && sink.whole(project, &h) {
                if self.spent(c) {
                    break;
                }
                if files[c.file].gone {
                    continue;
                }
                match files[c.file].file.checked(c.block) {
                    Err(e) if self.failed(&mut files[c.file], c, &e)? => break,
                    Err(_) => {}
                    Ok(_) => sink.take_whole(project, &h),
                }
                continue;
            }
            match self.block(&mut files, c)? {
                Read::Stop => break,
                Read::Left => {}
                Read::Rows(block, rows) => {
                    if !sink.take(project, &block, &rows)? {
                        self.stop_at(c);
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Opens the files of `parts`' segments a query may match, and lists
    /// the blocks that may match.
    fn open(&mut self, root: &Path, parts: &Parts) -> Result<(Vec<Open>, Vec<Candidate>)> {
        if self.started.is_none() {
            self.started = Some(Instant::now());
            (self.info.from_ns, self.info.to_ns) = (i64::MAX, i64::MIN);
        }
        let (first, last) = window(parts.day, self.q);
        self.info.from_ns = self.info.from_ns.min(first);
        self.info.to_ns = self.info.to_ns.max(last);
        let mut files = Vec::new();
        let mut candidates = Vec::new();
        let started = self.begun().unwrap_or_else(Instant::now);
        // A budget too large to add means none: a day from now will do.
        let deadline = started
            .checked_add(self.budget)
            .unwrap_or_else(|| started + Duration::from_hours(24));
        for seq in &parts.segments {
            let dir = layout::segment_dir(root, parts.day, *seq);
            for (project, mut path) in layout::files(layout::Kind::Logs, &dir)? {
                if self.q.project.is_some_and(|p| p.cast_unsigned() != project) {
                    continue;
                }
                let store = || self.store_of(root);
                let opened = source::open(&mut path, (parts.day, *seq, project), store, deadline);
                let file = match opened.and_then(|f| f.belongs(parts.day, project).map(|()| f)) {
                    Ok(f) => f,
                    Err(e) if missing(&e) => return Err(e),
                    Err(e) => {
                        self.info.corrupt_files += 1;
                        corrupt(format_args!("{}: {e:#}", path.display()));
                        continue;
                    }
                };
                let matcher = self.matcher(file.footer.meta.values, file.footer.meta.pattern)?;
                let m = &self.matchers[matcher].1;
                for (block, e) in file.footer.blocks.iter().enumerate() {
                    let h = e.header;
                    if m.may_match(project, h.min_ts, h.max_ts, h.levels) {
                        let file = files.len();
                        candidates.push(Candidate {
                            file,
                            block,
                            header: h,
                        });
                    }
                }
                files.push(Open {
                    file,
                    path,
                    project,
                    matcher,
                    gone: false,
                });
            }
        }
        Ok((files, candidates))
    }

    /// The store of `root`, looked up once a pass.
    fn store_of(&mut self, root: &Path) -> Store {
        self.store
            .get_or_insert_with(|| match super::remote::of(root, layout::Kind::Logs) {
                Ok(Some(r)) => Ok(r),
                Ok(None) => Err(format!(
                    "a cold file is in the object store, but {} names no store",
                    layout::cold_root(root)
                        .join(super::remote::RECORD)
                        .display()
                )),
                Err(e) => Err(format!("{e:#}")),
            })
            .clone()
    }

    fn matcher(&mut self, values: bool, pattern: bool) -> Result<usize> {
        if let Some(i) = self
            .matchers
            .iter()
            .position(|(k, _)| *k == (values, pattern))
        {
            return Ok(i);
        }
        self.matchers
            .push(((values, pattern), Matcher::new(self.q, values, pattern)?));
        Ok(self.matchers.len() - 1)
    }

    /// The rows of block `c` that match. `None` once the budget ran out;
    /// an empty list for a block that fails its checks, reported.
    fn read(&mut self, files: &mut [Open], c: Candidate) -> Result<Option<Vec<Row>>> {
        match self.block(files, c)? {
            Read::Stop => Ok(None),
            Read::Left => Ok(Some(Vec::new())),
            Read::Rows(block, found) => {
                let rows = found.into_iter().map(|i| block.row(i));
                Ok(Some(rows.collect::<Result<_>>()?))
            }
        }
    }

    /// Block `c` and the rows of it that match.
    fn block(&mut self, files: &mut [Open], c: Candidate) -> Result<Read> {
        if files[c.file].gone {
            return Ok(Read::Left);
        }
        if self.spent(c) {
            return Ok(Read::Stop);
        }
        let open = &mut files[c.file];
        let block = match open.file.block(c.block) {
            Ok(b) => b,
            Err(e) if self.failed(open, c, &e)? => return Ok(Read::Stop),
            Err(_) => return Ok(Read::Left),
        };
        self.info.rows += block.len() as u64;
        let found = self.matchers[open.matcher].1.rows(open.project, &block)?;
        Ok(Read::Rows(Box::new(block), found))
    }

    /// Whether the budget ran out before block `c`, which is then where
    /// the pass stops.
    fn spent(&mut self, c: Candidate) -> bool {
        if self.begun().is_some_and(|s| s.elapsed() > self.budget) || blocks_spent() {
            self.stop_at(c);
            return true;
        }
        false
    }

    /// Stops the pass at block `c`: logs up to its newest may be missing.
    fn stop_at(&mut self, c: Candidate) {
        self.info.unscanned_to_ns = Some(c.header.max_ts.min(self.q.until));
    }

    /// Takes in a failure to read block `c` of `open`, and returns whether
    /// the pass stops there. The store failing stops it, as the budget
    /// does; a request the budget cut short is the budget's, not the
    /// store's. An object gone with its stub still there leaves its file
    /// out; with the stub gone too retention took it, and the pass starts
    /// over. Anything else leaves the block out.
    fn failed(&mut self, open: &mut Open, c: Candidate, e: &anyhow::Error) -> Result<bool> {
        match source::store_kind(e) {
            Some(Kind::Unavailable) => {
                self.stop_at(c);
                if self.begun().is_some_and(|s| s.elapsed() >= self.budget) {
                    return Ok(true);
                }
                if !self.info.store_failed {
                    crate::self_report::warn(
                        "log search",
                        format_args!("the cold store failed, the search stopped there: {e:#}"),
                    );
                }
                self.info.store_failed = true;
                Ok(true)
            }
            Some(Kind::NotFound) => {
                if std::fs::symlink_metadata(&open.path).is_err() {
                    bail!(CHANGED);
                }
                open.gone = true;
                self.info.corrupt_files += 1;
                corrupt(format_args!("{}: its object is gone", open.path.display()));
                Ok(false)
            }
            _ => {
                self.left_out(open.project, c, e);
                Ok(false)
            }
        }
    }

    /// Counts block `c`, which failed a check, and reports it.
    fn left_out(&mut self, project: u64, c: Candidate, e: &anyhow::Error) {
        self.info.corrupt_blocks += 1;
        self.info.corrupt_rows += u64::from(c.header.rows);
        corrupt(format_args!("project {project}, {e:#}"));
    }
}

/// What reading one block gave.
enum Read {
    /// The budget ran out or the store failed: the pass stops.
    Stop,
    /// The block failed a check and is left out, reported.
    Left,
    /// The block and the rows of it that match.
    Rows(Box<Block>, Vec<usize>),
}

/// What [`Scan::each`] hands blocks to.
pub(super) trait Rows {
    /// Whether a block of `project` whose rows all match, under header
    /// `h`, is taken from its header alone.
    fn whole(&self, project: u64, h: &Header) -> bool;
    /// Takes such a block.
    fn take_whole(&mut self, project: u64, h: &Header);
    /// Takes rows `rows` of `block`, the ones that match. False when it
    /// stopped before the last, out of time: the pass stops at the block.
    fn take(&mut self, project: u64, block: &Block, rows: &[usize]) -> Result<bool>;
}

/// Counts per bucket of `step` nanoseconds from `from`.
struct Buckets<'c> {
    from: i64,
    step: i64,
    counts: &'c mut [u64],
}

impl Buckets<'_> {
    fn bucket(&self, ts: i64) -> Option<usize> {
        let b = ts.checked_sub(self.from)?.checked_div(self.step)?;
        usize::try_from(b).ok()
    }

    fn add(&mut self, ts: i64, n: u64) {
        if let Some(c) = self.bucket(ts).and_then(|b| self.counts.get_mut(b)) {
            *c += n;
        }
    }
}

impl Rows for Buckets<'_> {
    fn whole(&self, _: u64, h: &Header) -> bool {
        self.bucket(h.min_ts)
            .is_some_and(|b| self.bucket(h.max_ts) == Some(b))
    }

    fn take_whole(&mut self, _: u64, h: &Header) {
        self.add(h.min_ts, u64::from(h.rows));
    }

    fn take(&mut self, _: u64, block: &Block, rows: &[usize]) -> Result<bool> {
        for &i in rows {
            self.add(block.ts[i], 1);
        }
        Ok(true)
    }
}

#[cfg(test)]
thread_local! {
    /// How many blocks a pass on this thread takes before its budget runs
    /// out, for a test that needs the cut at a set block.
    pub(in crate::logs::store) static BLOCKS_LEFT: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Whether a test's [`BLOCKS_LEFT`] ran out; never outside tests.
fn blocks_spent() -> bool {
    #[cfg(test)]
    if let Some(left) = BLOCKS_LEFT.get() {
        BLOCKS_LEFT.set(Some(left.saturating_sub(1)));
        return left == 0;
    }
    false
}

/// The first and last nanosecond of `day` inside `q`'s window.
fn window(day: Date, q: &LogQuery) -> (i64, i64) {
    let start = crate::time::midnight(day);
    let end = day
        .tomorrow()
        .map_or(i64::MAX, |d| crate::time::midnight(d) - 1);
    (start.max(q.since), end.min(q.until))
}

/// Whether `e` says a file is gone, as retention leaves it.
fn corrupt(what: std::fmt::Arguments<'_>) {
    crate::self_report::warn(
        "log search",
        format_args!("a cold file is corrupt, left out: {what}"),
    );
}

#[cfg(test)]
#[path = "cold_search_tests.rs"]
mod tests;
