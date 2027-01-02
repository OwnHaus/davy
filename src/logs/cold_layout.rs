//! Where the cold tier lies in the log root, and in the trace root, whose
//! span files are laid out the same way as `.dsc` and `.dsr`.
//!
//! ```text
//! logs/cold/YYYY-MM-DD/N/              segment N of the day, from 1 up
//!     <project>.dlc                    a project's logs, see `format`
//!     <project>.dlr                    or its stub, its bytes in the store
//!     patterns-<project>.json          its pattern counters
//! logs/cold/YYYY-MM-DD/.N.tmp/         segment N while it is written
//! logs/cold/deletes/YYYY-MM-DD.N.<project>
//!                                      a cut file whose object goes
//! logs/YYYY-MM-DD/cold-seal            N, while the hot day turns into N
//! ```
//!
//! A day is read as its hot index and its segments, except that a hot day
//! sealed with N is not read once segment N exists: that segment holds the
//! same logs. See "Cold tier" in docs/design.md for the order of the steps
//! and why a crash at any of them loses and doubles nothing.
//!
//! Only real directories and regular files are read, as in the hot root: a
//! symlink is never followed, so nothing outside the data directory is
//! read, renamed or deleted.

use super::super::{day_dirs::real_dir, parse_day};
use anyhow::{Context, Result};
use jiff::civil::Date;
use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

/// The directory of the cold tier in the log root.
pub const DIR: &str = "cold";
/// The file in a hot day that names the segment it is turning into.
pub(crate) const SEAL: &str = "cold-seal";

/// What a cold root holds: log files or span files. The two share the
/// layout, the stubs and the uploads; only the names of the files differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `<project>.dlc`, see `format`, and its stub `<project>.dlr`.
    Logs,
    /// `<project>.dsc`, see `traces::store::cold::format`, and its stub
    /// `<project>.dsr`.
    Spans,
    /// `<project>.dmh`, a metric day's hour rows, series and bounds, see
    /// `metrics::cold::format`, and its stub `<project>.dmr`.
    MetricHours,
    /// `<project>.dmm`, a metric day's minute rows and marks, and its
    /// stub `<project>.dmr`, in a root of its own.
    MetricMinutes,
}

impl Kind {
    /// The extension of a cold file.
    pub(crate) const fn ext(self) -> &'static str {
        match self {
            Self::Logs => "dlc",
            Self::Spans => "dsc",
            Self::MetricHours => "dmh",
            Self::MetricMinutes => "dmm",
        }
    }

    /// The extension of the stub of a cold file in the object store.
    pub(crate) const fn stub(self) -> &'static str {
        match self {
            Self::Logs => "dlr",
            Self::Spans => "dsr",
            Self::MetricHours | Self::MetricMinutes => "dmr",
        }
    }

    /// The writer that owns a root of this kind, as its warnings name it.
    pub(crate) const fn writer(self) -> &'static str {
        match self {
            Self::Logs => "log writer",
            Self::Spans => "trace writer",
            Self::MetricHours | Self::MetricMinutes => "metric writer",
        }
    }
}

pub(crate) fn cold_root(root: &Path) -> PathBuf {
    root.join(DIR)
}

pub(crate) fn day_dir(root: &Path, day: Date) -> PathBuf {
    cold_root(root).join(day.to_string())
}

pub(crate) fn segment_dir(root: &Path, day: Date, seq: u32) -> PathBuf {
    day_dir(root, day).join(seq.to_string())
}

pub(crate) fn temp_dir(root: &Path, day: Date, seq: u32) -> PathBuf {
    day_dir(root, day).join(format!(".{seq}.tmp"))
}

/// The path of `project`'s cold file in the segment at `dir`.
pub(crate) fn file(kind: Kind, dir: &Path, project: u64) -> PathBuf {
    dir.join(format!("{project}.{}", kind.ext()))
}

/// The number a segment directory is named by: decimal, from 1, written
/// one way only.
pub(crate) fn seq_of(name: &str) -> Option<u32> {
    let n: u32 = name.parse().ok()?;
    (n > 0 && n.to_string() == name).then_some(n)
}

/// The number of a segment being written, from its name `.N.tmp`.
pub(crate) fn temp_of(name: &str) -> Option<u32> {
    seq_of(name.strip_prefix('.')?.strip_suffix(".tmp")?)
}

/// The path of the stub of `project`'s cold file in the segment at `dir`.
pub(crate) fn stub(kind: Kind, dir: &Path, project: u64) -> PathBuf {
    dir.join(format!("{project}.{}", kind.stub()))
}

/// The project of a cold file or a stub of `kind`, from its name
/// `<project>.dlc` or `<project>.dlr` for logs, and whether it is a stub.
pub(crate) fn project_of(kind: Kind, name: &str) -> Option<(u64, bool)> {
    let (stem, ext) = name.split_once('.')?;
    let p: u64 = stem.parse().ok()?;
    let remote = if ext == kind.ext() {
        false
    } else if ext == kind.stub() {
        true
    } else {
        return None;
    };
    (p.to_string() == stem).then_some((p, remote))
}

/// The names in `dir` with the type of each entry, not of a symlink's
/// target. Empty when `dir` does not exist; an error when it is not a
/// real directory.
fn entries(dir: &Path) -> Result<Vec<(String, std::fs::FileType)>> {
    if !real_dir(dir)? {
        return Ok(Vec::new());
    }
    let read = match std::fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
    };
    let mut out = Vec::new();
    for e in read {
        let e = e?;
        out.push((e.file_name().to_string_lossy().into_owned(), e.file_type()?));
    }
    Ok(out)
}

/// The days that have a cold directory, oldest first.
pub(crate) fn days(root: &Path) -> Result<Vec<Date>> {
    let mut days: Vec<Date> = entries(&cold_root(root))?
        .into_iter()
        .filter(|(_, t)| t.is_dir())
        .filter_map(|(name, _)| parse_day(&name))
        .collect();
    days.sort_unstable();
    Ok(days)
}

/// The segments of `day`, lowest first.
pub(crate) fn segments(root: &Path, day: Date) -> Result<Vec<u32>> {
    let mut seqs: Vec<u32> = entries(&day_dir(root, day))?
        .into_iter()
        .filter(|(_, t)| t.is_dir())
        .filter_map(|(name, _)| seq_of(&name))
        .collect();
    seqs.sort_unstable();
    Ok(seqs)
}

/// The segments of `day` being written, by number.
pub(crate) fn temps(root: &Path, day: Date) -> Result<Vec<u32>> {
    Ok(entries(&day_dir(root, day))?
        .into_iter()
        .filter(|(_, t)| t.is_dir())
        .filter_map(|(name, _)| temp_of(&name))
        .collect())
}

/// The cold files of the segment at `dir`, by project: the local file
/// where there is one, its stub otherwise. Between steps 6 and 7 of an
/// upload a project has both, and the two hold the same logs.
pub(crate) fn files(kind: Kind, dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut files: Vec<(u64, bool, PathBuf)> = entries(dir)?
        .into_iter()
        .filter(|(_, t)| t.is_file())
        .filter_map(|(name, _)| project_of(kind, &name).map(|(p, r)| (p, r, dir.join(name))))
        .collect();
    files.sort_unstable();
    files.dedup_by_key(|(p, _, _)| *p);
    Ok(files.into_iter().map(|(p, _, path)| (p, path)).collect())
}

/// The local cold files of the segment at `dir`, by project, also those
/// that have a stub.
pub(crate) fn local_files(kind: Kind, dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    of_kind(kind, dir, false)
}

/// The stubs of the segment at `dir`, by project.
pub(crate) fn stubs(kind: Kind, dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    of_kind(kind, dir, true)
}

fn of_kind(kind: Kind, dir: &Path, remote: bool) -> Result<Vec<(u64, PathBuf)>> {
    let mut files: Vec<(u64, PathBuf)> = entries(dir)?
        .into_iter()
        .filter(|(_, t)| t.is_file())
        .filter_map(|(name, _)| match project_of(kind, &name) {
            Some((p, r)) if r == remote => Some((p, dir.join(name))),
            _ => None,
        })
        .collect();
    files.sort_unstable();
    Ok(files)
}

/// The stubs a crash left half written in the segment at `dir`.
pub(crate) fn stub_temps(kind: Kind, dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(entries(dir)?
        .into_iter()
        .filter(|(name, _)| {
            let stub = name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp"));
            stub.and_then(|n| project_of(kind, n))
                .is_some_and(|(_, r)| r)
        })
        .map(|(name, _)| dir.join(name))
        .collect())
}

/// Where the tombstones of cut files wait for their objects' delete.
pub(crate) fn deletes_dir(root: &Path) -> PathBuf {
    cold_root(root).join("deletes")
}

/// The tombstone name of `project`'s file in segment `seq` of `day`.
pub(crate) fn tombstone(day: Date, seq: u32, project: u64) -> String {
    format!("{day}.{seq}.{project}")
}

/// The file a tombstone names, from its name; only a name
/// [`tombstone`] writes.
pub(crate) fn tombstone_of(name: &str) -> Option<(Date, u32, u64)> {
    let mut parts = name.splitn(3, '.');
    let day = parse_day(parts.next()?)?;
    let seq = seq_of(parts.next()?)?;
    let project: u64 = parts.next()?.parse().ok()?;
    (tombstone(day, seq, project) == name).then_some((day, seq, project))
}

/// A tombstone's name and the day, segment and project of its file.
pub(crate) type Tombstone = (String, (Date, u32, u64));

/// The tombstones in `root`, by name, and the file each names.
pub(crate) fn tombstones(root: &Path) -> Result<Vec<Tombstone>> {
    let mut out: Vec<_> = entries(&deletes_dir(root))?
        .into_iter()
        .filter(|(_, t)| t.is_file())
        .filter_map(|(name, _)| tombstone_of(&name).map(|f| (name, f)))
        .collect();
    out.sort_unstable();
    Ok(out)
}

/// Whether `path` is a stub of `kind`, by its name.
pub(crate) fn is_stub(kind: Kind, path: &Path) -> bool {
    path.extension().is_some_and(|e| e == kind.stub())
}

/// Writes `bytes` as `name` in `dir` durably: as `.name.tmp` first,
/// synced, renamed into place and the directory synced. A crash leaves
/// the old file or the new one, and perhaps the `.tmp`.
pub(crate) fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let aside = dir.join(format!(".{name}.tmp"));
    remove_file(&aside)?;
    let mut f = File::options()
        .write(true)
        .create_new(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&aside)
        .with_context(|| format!("creating {}", aside.display()))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&aside, dir.join(name))?;
    sync_dir(dir)
}

/// The segment the hot day at `hot` is sealed for, if it is. A seal that
/// cannot be read as one is none: only a crash while it was written leaves
/// one, and the start after it removes it.
pub(crate) fn seal(hot: &Path) -> Result<Option<u32>> {
    let opened = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(hot.join(SEAL));
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading the seal of {}", hot.display())),
    };
    let mut text = String::new();
    file.take(16).read_to_string(&mut text)?;
    Ok(seq_of(text.trim_end()))
}

/// Seals the hot day at `hot` for segment `seq`, durably: written aside,
/// synced and renamed into place.
pub(crate) fn write_seal(hot: &Path, seq: u32) -> Result<()> {
    let aside = hot.join(format!(".{SEAL}.tmp"));
    remove_file(&aside)?;
    let mut f = File::options()
        .write(true)
        .create_new(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&aside)?;
    writeln!(f, "{seq}")?;
    f.sync_all()?;
    std::fs::rename(&aside, hot.join(SEAL))?;
    sync_dir(hot)
}

/// Removes the seal of the hot day at `hot`, if it has one.
pub(crate) fn remove_seal(hot: &Path) -> Result<()> {
    remove_file(&hot.join(SEAL))
}

/// Removes the file at `path` if there is one.
pub(crate) fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Makes the entries of `dir` durable: a rename into it survives a crash
/// once this returns.
pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))
}

#[cfg(test)]
#[path = "cold_layout_tests.rs"]
mod tests;
