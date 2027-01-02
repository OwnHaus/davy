//! What `davy doctor` reads of the cold tier: the size of each cold day,
//! and every cold file's head, footer and trailer with each block's
//! header and checksum, without decompressing it. Reading the stored
//! bytes once runs at the speed of the disk, while decompressing every
//! row would take minutes on a large tier. A block that fails its check is
//! one a search reports and skips. A file in the object store is checked
//! through its stub, which holds its head, footer and trailer; its blocks
//! are not fetched. Cold span files are checked the same way.
use crate::logs::store::cold::Kind;

use super::{
    file::ColdFile,
    layout,
    source::{self, Seg},
    stub::{Stub, open_regular},
};
use anyhow::Result;
use jiff::civil::Date;
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// What [`verify`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Verified {
    /// The cold days with the bytes their files take on disk, oldest
    /// first.
    pub days: Vec<(Date, u64)>,
    pub files: u64,
    /// The blocks on disk; those of files in the object store are not
    /// read.
    pub blocks: u64,
    /// The files in the object store, among `files`, and their bytes there.
    pub remote: u64,
    pub remote_bytes: u64,
    /// A line for each file or block that failed its check, the file
    /// first, at most [`MAX_BAD`].
    pub bad: Vec<String>,
    /// Every file or block that failed, also past [`MAX_BAD`].
    pub bad_count: u64,
}

/// The most failures [`Verified::bad`] names.
pub const MAX_BAD: usize = 5;

impl Verified {
    pub fn bytes(&self) -> u64 {
        self.days.iter().map(|(_, b)| b).sum()
    }

    fn fail(&mut self, path: &Path, e: &anyhow::Error) {
        self.bad_count += 1;
        if self.bad.len() < MAX_BAD {
            self.bad.push(format!("{}: {e:#}", path.display()));
        }
    }
}

/// A cold file of either kind, as [`verify_with`] checks it.
pub(crate) trait Checked: Sized {
    /// Reads the head, trailer and footer of `seg`.
    fn read(seg: Seg) -> Result<Self>;
    fn blocks(&self) -> usize;
    /// Fails unless the file is of `day` and `project`.
    fn belongs(&self, day: Date, project: u64) -> Result<()>;
    /// Fails unless the file is of the cold root of `kind` and of segment
    /// `seq`, when the file says. A log or span file does not.
    fn fits(&self, _kind: Kind, _seq: u32) -> Result<()> {
        Ok(())
    }
    /// Fails unless block `i`'s header and checksums match the footer.
    fn check(&self, i: usize) -> Result<()>;
}

impl Checked for ColdFile<Seg> {
    fn read(seg: Seg) -> Result<Self> {
        ColdFile::read(seg)
    }

    fn blocks(&self) -> usize {
        self.footer.blocks.len()
    }

    fn belongs(&self, day: Date, project: u64) -> Result<()> {
        ColdFile::belongs(self, day, project)
    }

    fn check(&self, i: usize) -> Result<()> {
        self.checked(i).map(drop)
    }
}

/// Checks every cold file under the log root `root`. A file or block that
/// fails is counted and named, and the check goes on; a directory that
/// cannot be listed is an error.
pub fn verify(root: &Path) -> Result<Verified> {
    verify_with::<ColdFile<Seg>>(root, Kind::Logs)
}

/// As [`verify`], for the cold files of `kind` under `root`, which `F`
/// reads.
pub(crate) fn verify_with<F: Checked>(root: &Path, kind: Kind) -> Result<Verified> {
    let mut found = Verified::default();
    for day in layout::days(root)? {
        let mut bytes = 0;
        for seq in layout::segments(root, day)? {
            for (project, path) in layout::files(kind, &layout::segment_dir(root, day, seq))? {
                found.files += 1;
                bytes += std::fs::symlink_metadata(&path).map_or(0, |m| m.len());
                let checked = if layout::is_stub(kind, &path) {
                    check_stub::<F>(&path, kind, (day, seq, project), &mut found)
                } else {
                    check::<F>(&path, kind, (day, seq, project), &mut found)
                };
                if let Err(e) = checked {
                    found.fail(&path, &e);
                }
            }
        }
        found.days.push((day, bytes));
    }
    Ok(found)
}

/// Checks the file at `path`, of the cold root of `kind` and of the day,
/// segment and project its path gives, each block that fails noted in
/// `found`.
fn check<F: Checked>(
    path: &Path,
    kind: Kind,
    (day, seq, project): (Date, u32, u64),
    found: &mut Verified,
) -> Result<()> {
    let file = F::read(Seg::Local(open_regular(path)?))?;
    file.belongs(day, project)?;
    file.fits(kind, seq)?;
    for i in 0..file.blocks() {
        found.blocks += 1;
        if let Err(e) = file.check(i) {
            found.fail(path, &e);
        }
    }
    Ok(())
}

/// Checks the stub at `path` of the file `project`'s in segment `seq` of
/// `day`: that it is whole and that the footer it holds belongs there.
fn check_stub<F: Checked>(
    path: &Path,
    kind: Kind,
    (day, seq, project): (Date, u32, u64),
    found: &mut Verified,
) -> Result<()> {
    found.remote += 1;
    found.remote_bytes += Stub::read(path, kind)?.size;
    let no_store = || Err("doctor reads no block from the store".to_owned());
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut path = path.to_path_buf();
    let at = (day, seq, project);
    let file = source::open_with(&mut path, kind, at, no_store, deadline, F::read)?;
    file.belongs(day, project)?;
    file.fits(kind, seq)
}

/// Writes `logs`, all of one day, under the log root `root` and turns
/// their day cold, for tests outside the store. Returns the day.
#[cfg(test)]
pub(crate) fn cold_day(root: &Path, logs: Vec<crate::logs::LogRecord>) -> Result<Date> {
    use super::super::{State, no_overrides};
    let day = crate::time::day_of(logs[0].timestamp);
    let mut state = State::new(root.to_owned(), 30, no_overrides());
    state.add(logs)?;
    state.commit()?;
    state.turn_cold(day)?;
    state.close_all()?;
    Ok(day)
}

#[cfg(test)]
#[path = "cold_verify_tests.rs"]
mod tests;
