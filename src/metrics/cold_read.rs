//! Reading one cold metric segment as a read of a hot one reads it: the
//! series and bounds of a project from its `.dmh`, its hour rows from the
//! same file and its minute rows from its `.dmm`, each segment through its
//! own ids. A block whose times miss the range, or whose name bloom says
//! the name is not in it, is not read. What does not read is skipped and
//! counted, never the end of a read.

use super::{
    MetricFile,
    format::{ColdRow, Part, bloom_id},
    minutes_root,
};
use crate::{
    logs::store::cold::{
        layout::{self, Kind as ColdKind},
        source::{self, Seg, missing},
    },
    metrics::{
        Kind, SeriesKey,
        read::{Budget, Matched, RowQuery, SeriesDoc},
        store::Doc,
    },
    traces::store::cold::bloom,
};
use anyhow::Result;
use jiff::civil::Date;
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeSet, HashMap},
    ops::ControlFlow,
    path::{Path, PathBuf},
    rc::Rc,
};

/// One cold segment opened to read.
pub struct ColdSegment {
    root: PathBuf,
    day: Date,
    number: u32,
    /// The `.dmh` of each project opened so far.
    hours: RefCell<HashMap<u64, Rc<Hours>>>,
}

/// A project's `.dmh`, opened once for the series, bounds and hour rows.
#[derive(Default)]
struct Hours {
    /// The file, when it was there and its footer read.
    file: RefCell<Option<MetricFile<Seg>>>,
    /// Whether the file was there and did not read: what it holds is
    /// skipped, and counted as one.
    failed: Cell<bool>,
    /// Its series' names and its bounds, once a read needs them, none
    /// when they were past [`MAX_ENTRIES`].
    index: OnceCell<Option<Index>>,
}

/// What a project's `.dmh` says of its series and bounds, for its rows.
#[derive(Default)]
struct Index {
    /// Each series' name by its dense id, of the keys that read.
    names: HashMap<u64, String>,
    bounds: HashMap<u64, Vec<u8>>,
}

/// Whether segment `number` of `day` under the metric directory `root`
/// is cold: its hour segment, the commit of the cold turn, is in place.
/// A minute segment alone is what a crash between the renames left.
pub fn is_cold(root: &Path, day: Date, number: u32) -> bool {
    layout::segment_dir(root, day, number).is_dir()
}

/// The cold segments of `day` under the metric directory `root`.
pub fn segments(root: &Path, day: Date) -> Result<BTreeSet<u32>> {
    let mut out: BTreeSet<u32> = layout::segments(root, day)?.into_iter().collect();
    out.extend(layout::segments(&minutes_root(root), day)?);
    Ok(out)
}

/// The cold days under the metric directory `root`.
pub fn days(root: &Path) -> Result<BTreeSet<Date>> {
    let mut out: BTreeSet<Date> = layout::days(root)?.into_iter().collect();
    out.extend(layout::days(&minutes_root(root))?);
    Ok(out)
}

impl ColdSegment {
    /// Segment `number` of `day` under the metric directory `root`, whose
    /// files are opened as a read asks for them, a remote one's requests
    /// ending with the read's budget.
    pub fn open(root: &Path, day: Date, number: u32) -> Self {
        Self {
            root: root.to_path_buf(),
            day,
            number,
            hours: RefCell::new(HashMap::new()),
        }
    }

    /// The file of `part` of `project`, none when it has none.
    fn file(&self, project: u64, part: Part, budget: &Budget) -> Result<Option<MetricFile<Seg>>> {
        let (root, kind) = match part {
            Part::Hours => (self.root.clone(), ColdKind::MetricHours),
            Part::Minutes => (minutes_root(&self.root), ColdKind::MetricMinutes),
        };
        let seg = layout::segment_dir(&root, self.day, self.number);
        let mut path = layout::file(kind, &seg, project);
        let store = || source::store(&root, kind);
        let at = (self.day, self.number, project);
        let deadline = budget.deadline();
        match source::open_with(&mut path, kind, at, store, deadline, MetricFile::read) {
            Ok(file) => {
                file.belongs(self.day, project)?;
                file.fits(kind, self.number)?;
                Ok(Some(file))
            }
            Err(e) if missing(&e) => Ok(None),
            Err(e) => Err(e.context(format!("reading {}", path.display()))),
        }
    }

    /// The `.dmh` of `project`, opened once. A file that does not open is
    /// as none, and counted.
    fn hours(&self, project: i64, budget: &Budget) -> Rc<Hours> {
        let project = project.cast_unsigned();
        if let Some(h) = self.hours.borrow().get(&project) {
            return h.clone();
        }
        let hours = Hours::default();
        match self.file(project, Part::Hours, budget) {
            Ok(file) => *hours.file.borrow_mut() = file,
            Err(e) => hours.fail(self.day, &e),
        }
        let hours = Rc::new(hours);
        (self.hours.borrow_mut()).insert(project, hours.clone());
        hours
    }

    /// As [`crate::metrics::read::Opened::series`]: one series frame at a
    /// time, the budget looked at before each.
    pub fn series(
        &self,
        project: i64,
        name: Option<&str>,
        budget: &Budget,
        mut f: impl FnMut(SeriesDoc) -> ControlFlow<()>,
    ) -> (bool, u64) {
        if budget.passed() {
            return (false, 0);
        }
        let hours = self.hours(project, budget);
        let mut skipped = u64::from(hours.failed.get());
        let mut file = hours.file.borrow_mut();
        let Some(file) = file.as_mut() else {
            return (true, skipped);
        };
        for i in 0..file.footer.series.len() {
            if i > 0 && budget.passed() {
                return (false, skipped);
            }
            let frame = match file.series_frame(i) {
                Ok(frame) => frame,
                Err(e) => {
                    report(self.day, &e);
                    skipped += 1;
                    continue;
                }
            };
            for e in frame.series {
                let Some(key) = SeriesKey::decode(&e.key) else {
                    skipped += 1;
                    continue;
                };
                if name.is_some_and(|n| n != key.name()) {
                    continue;
                }
                let doc = SeriesDoc {
                    id: e.id,
                    key,
                    noisy: e.noisy,
                };
                if f(doc).is_break() {
                    return (false, skipped);
                }
            }
        }
        (true, skipped)
    }

    /// As [`crate::metrics::read::Opened::bounds`], of `project`'s file.
    pub fn bounds(&self, project: i64, budget: &Budget) -> (HashMap<u64, Vec<f64>>, bool, u64) {
        if budget.passed() {
            return (HashMap::new(), false, 0);
        }
        let hours = self.hours(project, budget);
        let index = match hours.index(self.day, budget) {
            Ok(Some(index)) => index,
            Ok(None) => return (HashMap::new(), false, 0),
            Err(_) => return (HashMap::new(), true, 1),
        };
        let mut out = HashMap::new();
        let mut skipped = u64::from(hours.failed.get());
        for (id, bytes) in &index.bounds {
            match crate::metrics::read::bounds_of(bytes) {
                Some(b) => {
                    out.insert(*id, b);
                }
                None => skipped += 1,
            }
        }
        (out, true, skipped)
    }

    /// Every hour in `[from, to)`: the cold turn built them all, so each
    /// is read from its hour rows.
    pub fn marked(from: i64, to: i64) -> BTreeSet<i64> {
        let hour = crate::metrics::read::HOUR;
        let first = from.div_euclid(hour) * hour + if from % hour == 0 { 0 } else { hour };
        (first..to)
            .step_by(usize::try_from(hour).unwrap_or(1))
            .collect()
    }

    /// As [`crate::metrics::read::Opened::rows`]: the last block first, as
    /// a range read from a store fetches the bytes before a block with it.
    pub fn rows(
        &self,
        q: &RowQuery<'_>,
        budget: &Budget,
        keep: impl Fn(u64, i64) -> Option<Kind>,
        mut f: impl FnMut(Matched) -> Result<()>,
    ) -> Result<(bool, u64)> {
        let part = match q.doc {
            Doc::Hour => Part::Hours,
            Doc::Minute => Part::Minutes,
            _ => return Ok((true, 0)),
        };
        if q.from >= q.to {
            return Ok((true, 0));
        }
        let hours = self.hours(q.project, budget);
        if hours.file.borrow().is_none() {
            return Ok((true, u64::from(hours.failed.get())));
        }
        let index = match hours.index(self.day, budget) {
            Ok(Some(index)) => index,
            Ok(None) => return Ok((false, 0)),
            Err(_) => return Ok((true, 1)),
        };
        let mut minutes;
        let mut held = hours.file.borrow_mut();
        let file = match part {
            Part::Hours => held.as_mut(),
            Part::Minutes => match self.file(q.project.cast_unsigned(), part, budget) {
                Ok(file) => {
                    minutes = file;
                    minutes.as_mut()
                }
                Err(e) => {
                    report(self.day, &e);
                    return Ok((true, 1));
                }
            },
        };
        let Some(file) = file else {
            return Ok((true, 0));
        };
        let id = bloom_id(q.name);
        let mut skipped = 0;
        for i in (0..file.footer.blocks.len()).rev() {
            let b = &file.footer.blocks[i];
            if b.max_at < q.from || b.min_at >= q.to || !bloom::may_hold(&b.names, &id) {
                continue;
            }
            if budget.passed() {
                return Ok((false, skipped));
            }
            let rows = b.rows;
            let Ok(block) = file.block(i) else {
                skipped += u64::from(rows);
                continue;
            };
            for r in block {
                skipped += Self::row(q, index, &r, &keep, &mut f)?;
            }
        }
        Ok((true, skipped))
    }

    /// Gives `f` row `r` when `q` asks for it and `keep` keeps it. The
    /// rows skipped: one whose row does not decode.
    fn row(
        q: &RowQuery<'_>,
        index: &Index,
        r: &ColdRow,
        keep: &impl Fn(u64, i64) -> Option<Kind>,
        f: &mut impl FnMut(Matched) -> Result<()>,
    ) -> Result<u64> {
        let asked = u64::from(r.doc) == q.doc.code()
            && (q.from..q.to).contains(&r.at)
            && index.names.get(&r.series).is_some_and(|n| n == q.name);
        if !asked {
            return Ok(0);
        }
        let Some(kind) = keep(r.series, r.at) else {
            return Ok(0);
        };
        let Ok(row) = r.row(kind) else {
            return Ok(1);
        };
        f(Matched {
            series: r.series,
            bounds: r.bounds,
            at: r.at,
            row,
        })?;
        Ok(0)
    }
}

impl Hours {
    /// Marks the file as one that did not read, and says why.
    fn fail(&self, day: Date, e: &anyhow::Error) {
        self.failed.set(true);
        report(day, e);
    }

    /// The names and bounds of the file, read once, one frame at a time,
    /// the budget looked at before each: none when it passed first. A
    /// frame that does not read leaves its series out, the file failed,
    /// and a file past [`MAX_ENTRIES`] fails whole.
    fn index(&self, day: Date, budget: &Budget) -> Result<Option<&Index>> {
        self.index_of(day, budget, MAX_ENTRIES)
    }

    /// [`Hours::index`], with at most `max` entries.
    fn index_of(&self, day: Date, budget: &Budget, max: usize) -> Result<Option<&Index>> {
        if let Some(index) = self.index.get() {
            return index.as_ref().map(Some).ok_or_else(|| too_many(max));
        }
        let mut out = Index::default();
        if let Some(file) = self.file.borrow_mut().as_mut() {
            for i in 0..file.footer.series.len() {
                if budget.passed() {
                    return Ok(None);
                }
                match file.series_frame(i) {
                    Ok(frame) => {
                        for e in frame.series {
                            if let Some(key) = SeriesKey::decode(&e.key) {
                                out.names.insert(e.id, key.name().to_owned());
                            }
                        }
                        out.bounds.extend(frame.bounds);
                    }
                    Err(e) => self.fail(day, &e),
                }
                if out.names.len() + out.bounds.len() > max {
                    let e = too_many(max);
                    self.fail(day, &e);
                    self.index.get_or_init(|| None);
                    return Err(e);
                }
            }
        }
        Ok(self.index.get_or_init(|| Some(out)).as_ref())
    }
}

/// Most series and bounds an index takes from one file: four times the
/// most series a project may start a day, which a day's file never holds
/// more of. One past it is not read, so a read holds no more.
const MAX_ENTRIES: usize = 4 * crate::metrics::cap::MAX_SERIES as usize;

fn too_many(max: usize) -> anyhow::Error {
    anyhow::anyhow!("past {max} series and bounds, not read")
}

fn report(day: Date, e: &anyhow::Error) {
    crate::self_report::warn("metric read", format_args!("cold tier, {day}: {e:#}"));
}

#[cfg(test)]
#[path = "cold_read_cap_tests.rs"]
mod tests;
