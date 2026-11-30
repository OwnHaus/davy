//! What `davy doctor` asks of the object store: that the key can write,
//! read, list and delete under the store's prefix, who holds its marker,
//! and what waits on the disk for the uploader. See "Usage, doctor,
//! backup and restore" under "Object storage" in docs/design.md.

use super::{layout, marker, remote::Remote};
use crate::cold_store::{
    client::{Only, REQUEST_CAP},
    precondition,
};
use anyhow::{Context, Result, ensure};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

pub use crate::cold_store::precondition::Ignored;
pub use marker::Holder;

/// What [`waiting`] found on the disk.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Waiting {
    /// Cold files with no stub yet, which the uploader sends next.
    pub files: u64,
    /// How long the oldest of them has waited since it was written.
    pub oldest: Option<Duration>,
    /// Objects retention cut whose delete has not run yet.
    pub deletes: u64,
}

/// The store of the log root `root`, as `davy logs` would find it, or
/// `None` when the data directory has none.
pub fn store(root: &Path) -> Result<Option<Arc<Remote>>> {
    super::remote::of(root)
}

/// Writes, reads, lists and deletes a probe under `PREFIX/STORE_ID/doctor/`,
/// checks that the store honours conditional PUTs, then reads the marker.
/// An error names the step that failed; a store that ignores conditional
/// PUTs fails with [`Ignored`].
pub fn probe(root: &Path, remote: &Remote) -> Result<Holder> {
    let client = &remote.client;
    let deadline = || Instant::now() + REQUEST_CAP;
    let dir = client.key(&format!("{}/doctor/", remote.store_id));
    let key = remote.probe()?;
    let body = b"davy doctor".to_vec();
    client
        .put(&key, body.clone(), Only::Always, deadline())
        .context("writing a probe")?;
    let back = client
        .get(&key, deadline())
        .context("reading the probe back")?;
    let listed = client.list(&dir, deadline()).context("listing the probes");
    let deleted = client
        .delete(&key, deadline())
        .context("deleting the probe");
    ensure!(
        back.is_some_and(|o| o.bytes == body),
        "the probe read back is not what was written"
    );
    ensure!(
        listed?.iter().any(|(k, _)| *k == key),
        "the probe is not listed"
    );
    deleted?;
    precondition::check(client, &remote.probe()?).context("checking conditional PUTs")?;
    marker::holder(root, remote).context("reading the marker")
}

/// The cold files under `root` that wait for their upload, how long by
/// the clock `now`, and the tombstones that wait for their delete.
pub fn waiting(root: &Path, now: SystemTime) -> Result<Waiting> {
    let mut found = Waiting {
        deletes: layout::tombstones(root)?.len() as u64,
        ..Waiting::default()
    };
    for day in layout::days(root)? {
        for seq in layout::segments(root, day)? {
            let dir = layout::segment_dir(root, day, seq);
            for (project, path) in layout::local_files(&dir)? {
                if layout::stub(&dir, project).exists() {
                    continue;
                }
                found.files += 1;
                let written = std::fs::symlink_metadata(&path).and_then(|m| m.modified());
                let waited = written.ok().and_then(|t| now.duration_since(t).ok());
                found.oldest = found.oldest.max(waited);
            }
        }
    }
    Ok(found)
}
