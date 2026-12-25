//! A trace by id, day first. The lookup reads the day of the caller's
//! hint and its two neighbours, and goes on outward one day at a time
//! while the farthest day read still holds a span of the trace, the newer
//! side first. With no hint, or one whose three days hold none, it reads
//! the days newest first and stops at the first that holds the trace, plus
//! its older neighbours the same way. Read in that order, a cut leaves
//! unread only spans that end at or before `unscanned_to`. However large
//! the trace, it keeps the [`SPANS`] that started first and the slowest of
//! the rest (`query_keep.rs`). See "Queries" under "Traces" in
//! docs/design.md.

use super::{
    super::{StoredSpan, hex, schema, stored},
    BUDGET, ColdScan, Kept, Only, bounds,
    cold::{Pass, Read},
    days,
    deadline::{Deadline, each},
    keep::{EARLY, Keeper},
    searcher, start,
};
use crate::{
    logs::store::cold::parts::{Parts, retrying},
    time::day_of,
};
use anyhow::{Result, bail};
use jiff::civil::Date;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::Path,
    time::{Duration, Instant},
};
use tantivy::{
    DocAddress, Term,
    query::{BooleanQuery, EnableScoring, Occur, Query, TermQuery},
    schema::IndexRecordOption,
};

/// How long a lookup reads hot days at most, from its start.
pub const HOT_BUDGET: Duration = Duration::from_secs(2);
/// The spans a lookup answers with at most, those that started first.
pub const SPANS: usize = EARLY;
/// The slowest of the other spans a lookup names.
pub const SLOWEST: usize = 20;

/// Which trace to look up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceQuery {
    pub trace: [u8; 16],
    /// Spans of this project only. A distributed trace crosses projects,
    /// so none reads them all.
    pub project: Option<i64>,
    /// A time near the trace, in nanoseconds: an event's or a log's.
    pub at: Option<i64>,
    /// What retention keeps: the lookup answers nothing else.
    pub kept: Kept,
}

/// What a lookup found of a trace.
#[derive(Debug, PartialEq)]
pub struct Trace {
    /// The [`SPANS`] spans that started first, by start and then span id.
    pub spans: Vec<StoredSpan>,
    /// How many spans of the trace the lookup read.
    pub total: u64,
    /// When `total` is past [`SPANS`]: the [`SLOWEST`] slowest of the
    /// others, slowest first, without their attributes.
    pub slowest: Vec<StoredSpan>,
    /// What the lookup read of the cold tier, none when it read no cold
    /// file.
    pub cold: Option<ColdScan>,
    /// When a budget ran out or the store failed: every span of the trace
    /// that ends after this nanosecond was read, those up to here may be
    /// missing.
    pub unscanned_to: Option<i64>,
    /// The cold files and blocks that may hold spans of the trace but
    /// failed a check or whose object is gone, left out: when not zero,
    /// spans of the trace may be missing whatever `unscanned_to` says.
    pub left_out: u64,
}

/// The trace `q` asks for under the trace directory `root`, within
/// [`HOT_BUDGET`] for hot days and [`BUDGET`] for cold files.
pub fn trace(root: &Path, q: &TraceQuery) -> Result<Trace> {
    trace_for(root, q, HOT_BUDGET, BUDGET)
}

/// As [`trace`], with budgets of `hot` and `cold` from the call.
pub fn trace_for(root: &Path, q: &TraceQuery, hot: Duration, cold: Duration) -> Result<Trace> {
    let began = Instant::now();
    let (all, hot_days) = days(root)?;
    let mut lookup = Lookup {
        root,
        q,
        began,
        hot,
        pass: RefCell::new(Pass::new("trace lookup", began, cold, i64::MAX)),
        keeper: Keeper::default(),
        all: all.iter().copied().collect(),
        hot_days: hot_days.iter().copied().collect(),
        done: BTreeSet::new(),
        stopped: None,
        newer_read: false,
    };
    lookup.run(&all)?;
    let unscanned_to = lookup.unscanned_to();
    let pass = lookup.pass.into_inner();
    let left_out = pass.left_out();
    let total = lookup.keeper.total();
    // The slowest come without attributes: the lookup kept them lean.
    let (mut spans, slowest) = lookup.keeper.split(SLOWEST);
    spans.sort_by_key(|s| (start(s.end, s.duration), s.span_id));
    Ok(Trace {
        spans,
        total,
        slowest,
        cold: pass.finish(),
        unscanned_to,
        left_out,
    })
}

/// The spans of `trace` in `project` that `day` under `root` holds, hot
/// and cold, at most the 500 that started first and the 520 slowest, with
/// no budget but the store's. It fails rather than answer a trace with
/// spans missing: when the store failed or a cold file or block that may
/// hold the trace failed a check.
pub(in crate::traces::store) fn kept(
    root: &Path,
    day: Date,
    project: i64,
    trace: [u8; 16],
) -> Result<Vec<StoredSpan>> {
    let q = TraceQuery {
        trace,
        project: Some(project),
        at: None,
        kept: Kept::default(),
    };
    let began = Instant::now();
    let pass = RefCell::new(Pass::new("trace lookup", began, BUDGET, i64::MAX));
    let read = How {
        deadline: Deadline::new(began, Duration::MAX),
        lean: false,
    };
    let Some(keeper) = read_day(root, &q, &pass, day, read)? else {
        bail!("the hot index of {day} was not read whole");
    };
    let pass = pass.into_inner();
    // A store that is down fails the read rather than miss its spans.
    if let Some(at) = pass.unscanned_to() {
        bail!("the cold files of {day} were read only past {at}: the store failed or was slow");
    }
    // As does a file or block that failed a check, named in the warning.
    let left_out = pass.left_out();
    if left_out > 0 {
        bail!(
            "a cold span file or block of {day} that may hold the trace failed a check or is \
             gone ({left_out} in all), so spans of it may be missing: see davy doctor"
        );
    }
    Ok(keeper.items().into_iter().map(|(_, _, s)| s).collect())
}

struct Lookup<'a> {
    root: &'a Path,
    q: &'a TraceQuery,
    began: Instant,
    hot: Duration,
    pass: RefCell<Pass>,
    keeper: Keeper<StoredSpan>,
    all: BTreeSet<Date>,
    hot_days: BTreeSet<Date>,
    /// The days looked at, read or not there.
    done: BTreeSet<Date>,
    /// Where a hot budget stopped the lookup.
    stopped: Option<i64>,
    /// Whether every day newer than the one being read that the lookup
    /// would read was read whole.
    newer_read: bool,
}

impl Lookup<'_> {
    fn run(&mut self, all: &[Date]) -> Result<()> {
        if let Some(at) = self.q.at {
            let day = day_of(at);
            let held = self.read(day)?;
            // A cut on the way leaves the bound where the hint put it.
            if self.outward(day)? || held || self.over() {
                return Ok(());
            }
        }
        // Newest first, hot or cold, so that a cut leaves only older days
        // unread. The hot days are the newest but for one a late span
        // heated again.
        self.newer_read = true;
        for &day in all.iter().rev() {
            if self.over() {
                break;
            }
            if self.done.contains(&day) {
                continue;
            }
            if self.read(day)? {
                self.outward(day)?;
                break;
            }
        }
        Ok(())
    }

    /// Reads the days on each side of `day`, one at a time, while the
    /// last one read holds a span, the newer side first. Whether one did.
    fn outward(&mut self, day: Date) -> Result<bool> {
        let mut any = false;
        for step in [Date::tomorrow, Date::yesterday] {
            let mut at = day;
            while let Ok(next) = step(at) {
                if self.done.contains(&next) || !self.read(next)? {
                    break;
                }
                any = true;
                at = next;
            }
            if self.over() {
                break;
            }
            self.newer_read = true;
        }
        Ok(any)
    }

    /// Where the lookup was cut, if it was: the cut itself once the newer
    /// days were read whole, else the end of the newest day not looked at
    /// if later, as the walk could have gone on to it.
    fn unscanned_to(&self) -> Option<i64> {
        let cut = self.stopped.max(self.pass.borrow().unscanned_to())?;
        let newest = (!self.newer_read)
            .then(|| self.all.iter().rev().find(|d| !self.done.contains(d)))
            .flatten();
        Some(newest.map_or(cut, |d| cut.max(bounds(*d).1)))
    }

    /// Whether a budget ran out or the store failed.
    fn over(&self) -> bool {
        self.stopped.is_some() || self.pass.borrow().unscanned_to().is_some()
    }

    /// Reads `day` into the keeper. Whether it holds a span of the trace.
    fn read(&mut self, day: Date) -> Result<bool> {
        if self.over() {
            return Ok(false);
        }
        self.done.insert(day);
        if !self.all.contains(&day) {
            return Ok(false);
        }
        if self.hot_days.contains(&day) && self.began.elapsed() >= self.hot {
            self.stopped = Some(bounds(day).1);
            return Ok(false);
        }
        let read = How {
            deadline: Deadline::new(self.began, self.hot),
            lean: true,
        };
        // A hot index read out of time leaves the day and the older ones.
        let Some(found) = read_day(self.root, self.q, &self.pass, day, read)? else {
            self.stopped = Some(bounds(day).1);
            return Ok(false);
        };
        let held = found.total() > 0;
        self.keeper.merge(found);
        self.keeper.lean(lean);
        Ok(held)
    }
}

/// How a day is read: until when its hot index may be, and whether the
/// slowest spans that did not start first keep their attributes.
#[derive(Clone, Copy)]
struct How {
    deadline: Deadline,
    lean: bool,
}

/// Drops what a span answered among the slowest does not show.
fn lean(s: &mut StoredSpan) {
    s.attributes.clear();
}

/// What `day` holds of the trace `q` asks for, hot and cold, read again
/// when the day changed under the read. None when the hot index was read
/// out of time, and then the cold files are not read.
fn read_day(
    root: &Path,
    q: &TraceQuery,
    pass: &RefCell<Pass>,
    day: Date,
    how: How,
) -> Result<Option<Keeper<StoredSpan>>> {
    let saved = pass.borrow().info.clone();
    retrying(|| {
        pass.borrow_mut().info = saved.clone();
        let parts = Parts::of(root, day)?;
        let mut keeper = Keeper::default();
        if parts.hot && !hot(root, day, q, how, &mut keeper)? {
            return Ok(None);
        }
        cold(root, &parts, q, how, &mut pass.borrow_mut(), &mut keeper)?;
        parts.unchanged(root)?;
        Ok(Some(keeper))
    })
}

/// Adds what the hot index of `day` holds of the trace to `keeper`,
/// reading the stored documents of the spans kept only. The matches are
/// kept by their fast fields, so a trace of a million spans holds only
/// their addresses. Whether it read the index before the deadline.
fn hot(
    root: &Path,
    day: Date,
    q: &TraceQuery,
    how: How,
    keeper: &mut Keeper<StoredSpan>,
) -> Result<bool> {
    let Some((searcher, _)) = searcher(root, day)? else {
        return Ok(true);
    };
    let f = schema().1;
    let id = Term::from_field_text(f.trace_id, &hex(&q.trace));
    let id: Box<dyn Query> = Box::new(TermQuery::new(id, IndexRecordOption::Basic));
    let mut clauses = vec![(Occur::Must, id)];
    clauses.extend(Only::of(q.project, &q.kept, day).clauses());
    let query = BooleanQuery::new(clauses);
    let weight = query.weight(EnableScoring::disabled_from_searcher(&searcher))?;
    let mut found = Keeper::default();
    for (ord, seg) in searcher.segment_readers().iter().enumerate() {
        let fast = seg.fast_fields();
        let (end, dur) = (fast.i64("end")?, fast.u64("dur")?);
        let segment = u32::try_from(ord)?;
        let whole = each(seg, weight.as_ref(), how.deadline, |doc| {
            let (end, duration) = (end.first(doc).unwrap_or(0), dur.first(doc).unwrap_or(0));
            found.push(
                start(end, duration),
                duration,
                DocAddress::new(segment, doc),
            );
            Ok(())
        })?;
        if !whole {
            return Ok(false);
        }
    }
    let total = found.total();
    let items = found
        .marked()
        .into_iter()
        .map(|(start, duration, at, first)| {
            let mut s = stored(&searcher, &f, at)?;
            if how.lean && !first {
                lean(&mut s);
            }
            Ok((start, duration, s))
        })
        .collect::<Result<_>>()?;
    keeper.merge_items(total, items);
    if how.lean {
        keeper.lean(lean);
    }
    Ok(true)
}

/// Adds what the cold files of `parts` hold of the trace to `keeper`: the
/// blocks whose bloom lets its id through.
fn cold(
    root: &Path,
    parts: &Parts,
    q: &TraceQuery,
    how: How,
    pass: &mut Pass,
    keeper: &mut Keeper<StoredSpan>,
) -> Result<()> {
    let only = Only::of(q.project, &q.kept, parts.day);
    let window = (&only, bounds(parts.day));
    let wants = |f: &super::super::cold::SpanFile<_>, i| f.may_hold(i, &q.trace);
    let (mut files, mut candidates) = pass.open(root, parts, window, wants)?;
    // Newest end first, so a cut leaves unread only blocks that end at or
    // before the block it names.
    candidates.sort_by_key(|c| std::cmp::Reverse(c.header.max_end));
    for c in candidates {
        match pass.read(&mut files, c, |f, i| f.trace_in(i, &q.trace))? {
            Read::Stop => break,
            Read::Left => {}
            Read::Got(spans) => {
                for s in spans {
                    keeper.push(start(s.end, s.duration), s.duration, s);
                }
                if how.lean {
                    keeper.lean(lean);
                }
            }
        }
    }
    Ok(())
}
