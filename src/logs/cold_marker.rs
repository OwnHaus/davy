//! The marker that says which Davy writes under a prefix, and this
//! server's hold on it. See "Failures" under "Object storage" in
//! docs/design.md.
//!
//! The marker, `PREFIX/davy-store.json`, holds the format, the store id and
//! the holder: a random id this server keeps in `logs/cold/.holder`. A
//! marker of another store id is another Davy's prefix: nothing is written
//! there. One of this store id and another holder is the same store
//! restored or copied onto another machine, and is taken over once its
//! holder has not renewed it for 15 minutes by the store's clock. A holder
//! renews it before a write when it last did over 5 minutes ago, so two
//! holders never write within the same 10 minutes.

use super::{layout, remote::Remote};
use crate::cold_store::client::REQUEST_CAP;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, Instant},
};

/// The holder's file in the cold root. Its dot name keeps it out of
/// backups, so a restored server holds the marker as a new holder.
pub(in crate::logs::store) const HOLDER: &str = ".holder";
const FORMAT: u32 = 1;
/// How long a holder writes on after it last renewed the marker.
const RENEW: Duration = Duration::from_mins(5);
/// How long a marker goes unrenewed before another holder takes it.
const STALE: Duration = Duration::from_mins(15);
/// The longest marker read.
const MAX_MARKER: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    format: u32,
    store_id: String,
    holder: String,
}

/// This server's hold on the marker of its store.
pub(in crate::logs::store) struct Lease {
    holder: String,
    renewed: Option<Instant>,
}

impl Lease {
    /// The lease of the log root `root`, its holder id read, or made and
    /// written when there is none.
    pub(in crate::logs::store) fn new(root: &Path) -> Result<Self> {
        let dir = layout::cold_root(root);
        std::fs::create_dir_all(&dir)?;
        let holder = if let Some(holder) = read_holder(&dir.join(HOLDER))? {
            holder
        } else {
            let holder = crate::secret::random_hex()?[..16].to_owned();
            layout::write_atomic(&dir, HOLDER, holder.as_bytes())?;
            holder
        };
        Ok(Self {
            holder,
            renewed: None,
        })
    }

    /// Makes sure this server holds the marker of `remote` before it
    /// writes or deletes there: a request only when it last renewed over
    /// 5 minutes ago. Fails when the prefix is another Davy's, another
    /// server renewed the marker within 15 minutes, or the store failed.
    pub(in crate::logs::store) fn hold(&mut self, remote: &Remote) -> Result<()> {
        if self.renewed.is_some_and(|t| t.elapsed() < RENEW) {
            return Ok(());
        }
        self.renewed = None;
        let started = Instant::now();
        let deadline = started + REQUEST_CAP;
        let key = remote.marker();
        let ours = Marker {
            format: FORMAT,
            store_id: remote.store_id.clone(),
            holder: self.holder.clone(),
        };
        let body = serde_json::to_vec(&ours)?;
        let client = &remote.client;
        match client.get(&key, deadline)? {
            None => {
                // One written since by another server is read back below.
                client.put(&key, body, true, deadline)?;
            }
            Some(found) => {
                let theirs = parse(&found.bytes)?;
                ensure!(
                    theirs.store_id == ours.store_id,
                    "the prefix holds the cold files of another Davy (store {}): nothing is written or deleted there",
                    theirs.store_id
                );
                if theirs.holder != ours.holder {
                    let age = match (found.date, found.modified) {
                        (Some(now), Some(then)) => now.duration_since(then),
                        _ => bail!("the store does not say when its marker was written"),
                    };
                    let stale = jiff::SignedDuration::try_from(STALE)?;
                    ensure!(
                        age >= stale,
                        "another server holds this store: it renewed the marker {} s ago, and this one takes it over once it has not for 15 min",
                        age.as_secs()
                    );
                }
                client.put(&key, body, false, deadline)?;
            }
        }
        let back = client
            .get(&key, deadline)?
            .context("the marker is gone right after it was written")?;
        ensure!(
            parse(&back.bytes)? == ours,
            "another server wrote the marker at the same time"
        );
        self.renewed = Some(started);
        Ok(())
    }
}

/// Who holds the marker of a store, as `davy doctor` says it.
#[derive(Debug, PartialEq, Eq)]
pub enum Holder {
    /// No marker yet: nothing was uploaded.
    Nobody,
    /// This data directory's server, last renewed this long ago by the
    /// store's clock.
    Here(Option<jiff::SignedDuration>),
    /// Another server of the same store, as after a restore elsewhere.
    There(Option<jiff::SignedDuration>),
    /// Another Davy, of this store id: the prefix is not this store's.
    Other(String),
}

/// Who holds the marker of `remote`, the store of the log root `root`.
pub(in crate::logs::store) fn holder(root: &Path, remote: &Remote) -> Result<Holder> {
    let deadline = Instant::now() + REQUEST_CAP;
    let Some(found) = remote.client.get(&remote.marker(), deadline)? else {
        return Ok(Holder::Nobody);
    };
    let marker = parse(&found.bytes)?;
    if marker.store_id != remote.store_id {
        return Ok(Holder::Other(marker.store_id));
    }
    let age = found
        .date
        .zip(found.modified)
        .map(|(now, then)| now.duration_since(then));
    let here = read_holder(&layout::cold_root(root).join(HOLDER))?;
    Ok(if here.as_deref() == Some(marker.holder.as_str()) {
        Holder::Here(age)
    } else {
        Holder::There(age)
    })
}

fn parse(bytes: &[u8]) -> Result<Marker> {
    ensure!(
        bytes.len() <= MAX_MARKER,
        "a marker of {} bytes",
        bytes.len()
    );
    serde_json::from_slice(bytes).context("the marker under the prefix is not Davy's")
}

/// The holder id in `path`, 16 hex digits, if it holds one.
fn read_holder(path: &Path) -> Result<Option<String>> {
    let opened = std::fs::File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path);
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut text = String::new();
    file.take(64).read_to_string(&mut text)?;
    let ok = text.len() == 16 && text.bytes().all(|b| b.is_ascii_hexdigit());
    Ok(ok.then_some(text))
}
