//! The writer's part of moving cold files to the object store: steps 6
//! and 7 for each file the uploader checked, what a crash left of them,
//! and the tombstones of cut files. See "Lifecycle" and "Retention" under
//! "Object storage" in docs/design.md.
//!
//! 6. Under the retention lock, if the `.dlc` is still there and the
//!    store marker was renewed within 5 minutes, its stub is written
//!    beside it: as `.<project>.dlr.tmp`, synced, renamed and the
//!    directory synced.
//! 7. The `.dlc` is removed and the directory synced.
//!
//! A crash after step 6 leaves both: recovery removes the `.dlc` when the
//! stub reads whole and is the file's, and the stub otherwise, so the file
//! is sent again.

use super::super::State;
use super::{
    layout::{self, Kind},
    stub::Stub,
    turn::Step,
    upload::{Link, Uploaded},
};
use crate::retention::Lock;
use anyhow::{Context, Result, ensure};
use jiff::civil::Date;
use std::path::Path;

impl State {
    /// Starts the uploader when the root has a store.
    pub(in crate::logs::store) fn start_uploads(&mut self) -> Result<()> {
        let Some(remote) = self.cold.remote.clone() else {
            return Ok(());
        };
        let link = Link::start(&self.root, remote, self.overrides.lock.clone())?;
        self.cold.upload = Some(link);
        Ok(())
    }

    /// Steps 6 and 7 for each file the uploader checked. Called on each
    /// commit tick; a lock that cannot be had leaves them for the next.
    pub(in crate::logs::store) fn settle_uploads(&mut self) -> Result<()> {
        let crash = self.cold.crash;
        match &mut self.cold.upload {
            Some(link) => settle_link(link, Kind::Logs, &self.overrides.lock, crash),
            None => Ok(()),
        }
    }

    /// What a crash left between steps 6 and 7, see [`recover_uploads`].
    pub(in crate::logs::store) fn recover_uploads(&self) -> Result<()> {
        recover_uploads(&self.root, Kind::Logs)
    }

    /// Writes a tombstone for each of `projects` in segment `seq` of
    /// `day`, before their files go, when the root has a store. Called
    /// under the lock.
    pub(in crate::logs::store) fn tombstones(
        &self,
        day: Date,
        seq: u32,
        projects: &[u64],
    ) -> Result<()> {
        if self.cold.remote.is_none() {
            return Ok(());
        }
        tombstones(&self.root, day, seq, projects)
    }

    /// The tombstones of every file of `day`, before the day goes whole.
    pub(in crate::logs::store) fn tombstone_day(&self, day: Date) -> Result<()> {
        tombstone_day(&self.root, Kind::Logs, day, self.cold.remote.is_some())
    }
}

/// Steps 6 and 7 for each file of `kind` the uploader of `link` checked,
/// under `lock`. A lock that cannot be had leaves them for the next call.
pub(crate) fn settle_link(
    link: &mut Link,
    kind: Kind,
    lock: &Lock,
    crash: Option<Step>,
) -> Result<()> {
    link.waiting.extend(link.done.try_iter());
    if link.waiting.is_empty() {
        return Ok(());
    }
    let _held = lock.hold_all().context("taking the retention lock")?;
    for done in std::mem::take(&mut link.waiting) {
        if let Err(e) = settle(kind, &done, crash) {
            report_file(kind, &done.path, &e);
            link.failed(done.path);
        }
    }
    Ok(())
}

/// What a crash left between steps 6 and 7 in the cold root of `root`: a
/// file both local and remote keeps its stub when it reads whole, and its
/// local file otherwise. Stubs half written are removed. Called under the
/// lock.
pub(crate) fn recover_uploads(root: &Path, kind: Kind) -> Result<()> {
    for day in layout::days(root)? {
        for seq in layout::segments(root, day)? {
            let seg = layout::segment_dir(root, day, seq);
            if let Err(e) = recover_segment(kind, &seg) {
                let e = e.context(format!("recovering segment {seq}"));
                crate::self_report::warn(kind.writer(), format_args!("cold tier, {day}: {e:#}"));
            }
        }
    }
    Ok(())
}

/// Writes a tombstone for each of `projects` in segment `seq` of `day` of
/// the cold root of `root`, before their files go. Called under the lock,
/// only when the root has a store.
pub(crate) fn tombstones(root: &Path, day: Date, seq: u32, projects: &[u64]) -> Result<()> {
    if projects.is_empty() {
        return Ok(());
    }
    let dir = layout::deletes_dir(root);
    std::fs::create_dir_all(&dir)?;
    for project in projects {
        let path = dir.join(layout::tombstone(day, seq, *project));
        std::fs::File::create(&path)
            .and_then(|f| f.sync_all())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    layout::sync_dir(&dir)
}

/// The tombstones of every file of `day`, before the day goes whole, when
/// the root has a `store`. The files are listed either way, so a day whose
/// files cannot be listed is not cut whole.
pub(crate) fn tombstone_day(root: &Path, kind: Kind, day: Date, store: bool) -> Result<()> {
    for seq in layout::segments(root, day)? {
        let seg = layout::segment_dir(root, day, seq);
        let projects: Vec<u64> = layout::files(kind, &seg)?
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        if store {
            tombstones(root, day, seq, &projects)?;
        }
    }
    Ok(())
}

/// Steps 6 and 7 for `done`, unless retention cut its file first.
fn settle(kind: Kind, done: &Uploaded, crash: Option<Step>) -> Result<()> {
    if crash == Some(Step::Uploaded) {
        return Ok(());
    }
    let path = &done.path;
    let dir = path.parent().context("a cold file outside a segment")?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let Some((project, false)) = layout::project_of(kind, name) else {
        anyhow::bail!("not a cold file");
    };
    match std::fs::symlink_metadata(path) {
        Ok(m) => ensure!(m.is_file(), "not a regular file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    // Under the lock, right before the local file goes: a renewal 5
    // minutes old is due, and the marker may be lost by the time it is
    // made, so the uploader renews it and sends the file again.
    ensure!(
        done.held.fresh(),
        "the store marker was last renewed {} s ago, so the file is sent again after a renewal",
        done.held.age().as_secs()
    );
    // The file must be the one sent: the path alone may name another.
    ensure!(
        Stub::of(path, kind)?.encode() == done.stub,
        "the file changed since its upload, it is sent again"
    );
    let stub = format!("{project}.{}", kind.stub());
    layout::write_atomic(dir, &stub, &done.stub)?;
    if crash == Some(Step::Stubbed) {
        return Ok(());
    }
    layout::remove_file(path)?;
    layout::sync_dir(dir)
}

fn recover_segment(kind: Kind, seg: &Path) -> Result<()> {
    let mut changed = false;
    for temp in layout::stub_temps(kind, seg)? {
        layout::remove_file(&temp)?;
        changed = true;
    }
    for (project, stub) in layout::stubs(kind, seg)? {
        let local = layout::file(kind, seg, project);
        if std::fs::symlink_metadata(&local).is_err() {
            continue;
        }
        layout::remove_file(&recover_pair(kind, &local, &stub))?;
        changed = true;
    }
    if changed {
        layout::sync_dir(seg)?;
    }
    Ok(())
}

/// Which of a file both local and remote goes: the local file when the
/// stub reads whole and is the file's, or the file does not read, as the
/// stub was written only after its object was checked against the file;
/// the stub when it does not read or is another file's, so the file is
/// sent again.
fn recover_pair(kind: Kind, local: &Path, stub: &Path) -> std::path::PathBuf {
    let Ok(remote) = Stub::read(stub, kind) else {
        return stub.to_path_buf();
    };
    match Stub::of(local, kind) {
        Ok(here) if here != remote => stub.to_path_buf(),
        _ => local.to_path_buf(),
    }
}

fn report_file(kind: Kind, path: &Path, e: &anyhow::Error) {
    crate::self_report::warn(
        kind.writer(),
        format_args!("cold store, {}: {e:#}", path.display()),
    );
}

#[cfg(test)]
#[path = "cold_settle_tests.rs"]
mod tests;
