//! A query's pass over cold span files, as a log search's over cold log
//! files (`src/logs/cold_search.rs`): one time budget from the query's
//! start, files behind stubs read by range from the object store, the
//! store failing stopping the pass as the budget does, and a file or
//! block that fails a check left out, counted and reported.

use super::super::cold::{SpanFile, format::Header};
use crate::{
    cold_store::Kind,
    logs::store::cold::{
        ColdScan, Kind as FileKind, layout,
        parts::{CHANGED, Parts},
        source::{self, Seg, Store, missing},
    },
};
use anyhow::{Result, bail};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// One cold file of a day, open.
pub(super) struct Open {
    pub(super) file: SpanFile<Seg>,
    path: PathBuf,
    pub(super) project: u64,
    /// Whether its object is gone, so its blocks are left out.
    gone: bool,
}

/// A block a pass may read: its file, its number and its header.
#[derive(Clone, Copy)]
pub(super) struct Candidate {
    pub(super) file: usize,
    pub(super) block: usize,
    pub(super) header: Header,
}

/// What reading one block gave.
pub(super) enum Read<T> {
    /// The budget ran out or the store failed: the pass stops.
    Stop,
    /// The block failed a check and is left out, reported.
    Left,
    /// What the block gave.
    Got(T),
}

/// A pass over the cold files of the days of one query.
pub(super) struct Pass {
    /// What the warnings name, such as "trace lookup".
    what: &'static str,
    clock: Instant,
    budget: Duration,
    /// The last nanosecond of the query's window: where a cut is reported
    /// at most.
    until: i64,
    started: Option<Instant>,
    pub(super) info: ColdScan,
    store: Option<Store>,
}

impl Pass {
    /// A pass whose `budget` started at `clock`, the query's start, over a
    /// window that ends at `until`.
    pub(super) fn new(what: &'static str, clock: Instant, budget: Duration, until: i64) -> Self {
        Self {
            what,
            clock,
            budget,
            until,
            started: None,
            info: ColdScan::default(),
            store: None,
        }
    }

    /// Where the pass stopped: from the window's start to here, not all
    /// was read.
    pub(super) fn unscanned_to(&self) -> Option<i64> {
        self.info.unscanned_to_ns
    }

    /// The files and blocks the pass left out: those that failed a check
    /// and those whose object is gone.
    pub(super) fn left_out(&self) -> u64 {
        self.info.corrupt_files + self.info.corrupt_blocks
    }

    /// What the pass read, none if it opened no cold file.
    pub(super) fn finish(mut self) -> Option<ColdScan> {
        let started = self.started?;
        self.info.took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(self.info)
    }

    /// Opens the files of `parts`' segments, of `project` only when given,
    /// for the part `window` of the day, and lists the blocks `wants`
    /// lets through, last block of each file first. The budget running out
    /// among the files lists none and stops the pass at the end of
    /// `window`, as a footer read may cost as much as a block.
    pub(super) fn open(
        &mut self,
        root: &Path,
        parts: &Parts,
        (project, window): (Option<u64>, (i64, i64)),
        wants: impl Fn(&SpanFile<Seg>, usize) -> bool,
    ) -> Result<(Vec<Open>, Vec<Candidate>)> {
        let (mut files, mut candidates) = (Vec::new(), Vec::new());
        if parts.segments.is_empty() {
            return Ok((files, candidates));
        }
        if self.started.is_none() {
            self.started = Some(Instant::now());
            (self.info.from_ns, self.info.to_ns) = (i64::MAX, i64::MIN);
        }
        self.info.from_ns = self.info.from_ns.min(window.0);
        self.info.to_ns = self.info.to_ns.max(window.1);
        let deadline = self
            .clock
            .checked_add(self.budget)
            .unwrap_or_else(|| self.clock + Duration::from_hours(24));
        for seq in parts.segments.iter().rev() {
            let dir = layout::segment_dir(root, parts.day, *seq);
            for (p, mut path) in layout::files(FileKind::Spans, &dir)? {
                if project.is_some_and(|want| want != p) {
                    continue;
                }
                // Out of time among the files: none of the day is read,
                // so spans up to its end may be missing.
                if self.clock.elapsed() >= self.budget {
                    let end = window.1.min(self.until);
                    self.info.unscanned_to_ns = self.info.unscanned_to_ns.max(Some(end));
                    return Ok((Vec::new(), Vec::new()));
                }
                let store = || self.store_of(root);
                let at = (parts.day, *seq, p);
                let read = SpanFile::read;
                let opened =
                    source::open_with(&mut path, FileKind::Spans, at, store, deadline, read);
                let file = match opened.and_then(|f| f.belongs(parts.day, p).map(|()| f)) {
                    Ok(f) => f,
                    Err(e) if missing(&e) => return Err(e),
                    Err(e) => {
                        self.info.corrupt_files += 1;
                        self.corrupt(format_args!("{}: {e:#}", path.display()));
                        continue;
                    }
                };
                let at = files.len();
                for block in (0..file.footer.blocks.len()).rev() {
                    if wants(&file, block) {
                        let header = file.footer.blocks[block].header;
                        candidates.push(Candidate {
                            file: at,
                            block,
                            header,
                        });
                    }
                }
                let gone = false;
                files.push(Open {
                    file,
                    path,
                    project: p,
                    gone,
                });
            }
        }
        Ok((files, candidates))
    }

    /// The store of `root`, looked up once a pass.
    fn store_of(&mut self, root: &Path) -> Store {
        self.store
            .get_or_insert_with(|| source::store(root, FileKind::Spans))
            .clone()
    }

    /// What `read` gives of block `c`, its rows counted as read.
    pub(super) fn read<T>(
        &mut self,
        files: &mut [Open],
        c: Candidate,
        read: impl FnOnce(&mut SpanFile<Seg>, usize) -> Result<T>,
    ) -> Result<Read<T>> {
        if files[c.file].gone {
            return Ok(Read::Left);
        }
        if self.spent(c) {
            return Ok(Read::Stop);
        }
        let open = &mut files[c.file];
        match read(&mut open.file, c.block) {
            Ok(got) => {
                self.info.rows += u64::from(c.header.rows);
                Ok(Read::Got(got))
            }
            Err(e) if self.failed(open, c, &e)? => Ok(Read::Stop),
            Err(_) => Ok(Read::Left),
        }
    }

    /// Whether the budget ran out before block `c`, which is then where
    /// the pass stops.
    fn spent(&mut self, c: Candidate) -> bool {
        if self.clock.elapsed() >= self.budget || blocks_spent() {
            self.stop_at(c);
            return true;
        }
        false
    }

    /// Stops the pass at block `c`: spans up to its newest may be missing.
    pub(super) fn stop_at(&mut self, c: Candidate) {
        self.info.unscanned_to_ns = Some(c.header.max_end.min(self.until));
    }

    /// Takes in a failure to read block `c` of `open`, and returns whether
    /// the pass stops there, as a log search does: the store failing stops
    /// it, an object gone with its stub still there leaves its file out,
    /// with the stub gone too retention took it and the read starts over,
    /// and anything else leaves the block out.
    fn failed(&mut self, open: &mut Open, c: Candidate, e: &anyhow::Error) -> Result<bool> {
        match source::store_kind(e) {
            Some(Kind::Unavailable) => {
                self.stop_at(c);
                if self.clock.elapsed() >= self.budget {
                    return Ok(true);
                }
                if !self.info.store_failed {
                    crate::self_report::warn(
                        self.what,
                        format_args!("the cold store failed, the read stopped there: {e:#}"),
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
                self.corrupt(format_args!("{}: its object is gone", open.path.display()));
                Ok(false)
            }
            _ => {
                self.info.corrupt_blocks += 1;
                self.info.corrupt_rows += u64::from(c.header.rows);
                self.corrupt(format_args!("project {}, {e:#}", open.project));
                Ok(false)
            }
        }
    }

    fn corrupt(&self, what: std::fmt::Arguments<'_>) {
        crate::self_report::warn(
            self.what,
            format_args!("a cold span file is corrupt, left out: {what}"),
        );
    }
}

#[cfg(test)]
thread_local! {
    /// How many blocks a pass on this thread reads before its budget runs
    /// out, for a test that needs the cut at a set block.
    static BLOCKS_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Sets [`BLOCKS_LEFT`] for as long as it lives, so a test that fails
/// leaves no budget behind for the next test on its thread.
#[cfg(test)]
pub(super) struct BlocksLeft(());

#[cfg(test)]
pub(super) fn blocks_left(n: usize) -> BlocksLeft {
    BLOCKS_LEFT.set(Some(n));
    BlocksLeft(())
}

#[cfg(test)]
impl Drop for BlocksLeft {
    fn drop(&mut self) {
        BLOCKS_LEFT.set(None);
    }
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
