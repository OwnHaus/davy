//! What `davy doctor` asks of the object store: that the key can write,
//! read, list and delete under the store's prefix, who holds its marker,
//! and what waits on the disk for the uploader. See "Usage, doctor,
//! backup and restore" under "Object storage" in docs/design.md.
use crate::logs::store::cold::Kind;

use super::{layout, marker, remote::Remote};
use crate::cold_store::{
    Client,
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
pub use marker::{Holder, STALE};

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

/// The store of the root `root` of files of `kind`, as the server would
/// find it, or `None` when the root has none.
pub fn store(root: &Path, kind: Kind) -> Result<Option<Arc<Remote>>> {
    super::remote::of(root, kind)
}

/// Writes, reads, lists and deletes a probe under `PREFIX/STORE_ID/doctor/`,
/// checks that the store honours conditional PUTs, then reads the marker.
/// An error names the step that failed; a store that ignores conditional
/// PUTs fails with [`Ignored`]. The probe is deleted whatever failed, a
/// failed write too, as the store may have written it all the same.
pub fn probe(root: &Path, remote: &Remote) -> Result<Holder> {
    let client = &remote.client;
    let key = remote.probe()?;
    let body = b"davy doctor".to_vec();
    let tried = client
        .put(&key, body.clone(), Only::Always, deadline())
        .context("writing a probe")
        .and_then(|_| read_and_list(client, &key, &body));
    let deleted = client
        .delete(&key, deadline())
        .context("deleting the probe");
    tried?;
    deleted?;
    precondition::check(client, &remote.probe()?).context("checking conditional PUTs")?;
    marker::holder(root, remote).context("reading the marker")
}

/// Reads the probe `key` back as `body` and finds it listed. The list
/// names the probe's own key as its prefix: the probes a crash left
/// under `doctor/` could fill every page before it.
fn read_and_list(client: &Client, key: &str, body: &[u8]) -> Result<()> {
    let back = client
        .get(key, deadline())
        .context("reading the probe back")?;
    ensure!(
        back.is_some_and(|o| o.bytes == body),
        "the probe read back is not what was written"
    );
    let listed = client.list(key, deadline()).context("listing the probe")?;
    ensure!(
        listed.iter().any(|(k, _)| k == key),
        "the probe is not listed"
    );
    Ok(())
}

fn deadline() -> Instant {
    Instant::now() + REQUEST_CAP
}

/// The cold files of `kind` under `root` that wait for their upload, how
/// long by the clock `now`, and the tombstones that wait for their delete.
pub fn waiting(root: &Path, kind: Kind, now: SystemTime) -> Result<Waiting> {
    let mut found = Waiting {
        deletes: layout::tombstones(root)?.len() as u64,
        ..Waiting::default()
    };
    for day in layout::days(root)? {
        for seq in layout::segments(root, day)? {
            let dir = layout::segment_dir(root, day, seq);
            for (project, path) in layout::local_files(kind, &dir)? {
                if layout::stub(kind, &dir, project).exists() {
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
