//! The marker that says which Davy writes under a prefix, and this
//! server's hold on it. See "Failures" under "Object storage" in
//! docs/design.md.
//!
//! The marker, `PREFIX/davy-store.json`, holds the format, the store id,
//! the holder, a random id this server keeps in `logs/cold/.holder`, and
//! a random id of each write. A marker of another store id is another
//! Davy's prefix: nothing is written there. One of this store id and
//! another holder is the same store restored or copied onto another
//! machine, and is taken over once its holder has not renewed it for 15
//! minutes by the store's clock. A holder renews it on every pass of the
//! uploader and before each write when it last did over 5 minutes ago,
//! by the monotonic or the wall clock, whichever counted more,
//! with `If-Match` on the marker it wrote last, so a holder whose marker
//! was taken finds out before it writes, and two holders never write
//! within the same 10 minutes. After each write it reads the marker back
//! and checks that it holds the write's id. A renewal the store fails
//! is tried again; only a marker found taken fails with [`Lost`].
//!
//! All of it rests on conditional PUTs, so before its first write the
//! lease checks that the store refuses them when it must, and refuses to
//! write to a store that does not.

use super::{layout, remote::Remote};
use crate::cold_store::{
    client::{Only, REQUEST_CAP},
    precondition::{self, Ignored},
};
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
/// How old the last renewal gets before an upload whose renewals keep
/// failing stops: 5 minutes short of [`STALE`], as the store's clock and
/// this one's may differ, and the upload's last requests take time too.
const LATE: Duration = Duration::from_mins(10);
/// The longest marker read.
const MAX_MARKER: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    format: u32,
    store_id: String,
    holder: String,
    /// A random id of this write, so each write has its own `ETag` and an
    /// `If-Match` on an older one fails. Empty in a marker without it.
    #[serde(default)]
    write: String,
}

/// The marker is another server's, or another Davy's: this server writes
/// and deletes nothing there until it holds it again.
#[derive(Debug)]
pub(in crate::logs::store) struct Lost(String);

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Lost {}

/// Whether `e` says the marker is lost, rather than that the store failed.
pub(in crate::logs::store) fn is_lost(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Lost>().is_some()
}

fn lost(text: String) -> anyhow::Error {
    Lost(text).into()
}

/// This server's hold on the marker of its store.
pub(in crate::logs::store) struct Lease {
    holder: String,
    /// When this server last wrote the marker, and its `ETag`.
    renewed: Option<Renewed>,
    /// How long a renewal lasts: [`RENEW`], shorter in tests.
    every: Duration,
    /// The wall clock, which a test sets.
    clock: fn() -> jiff::Timestamp,
    /// What the store did with conditional PUTs, once checked: a store
    /// that ignores them stays refused until the server restarts.
    conditions: Option<Result<(), Ignored>>,
}

/// A write of the marker this server read back.
struct Renewed {
    held: Held,
    /// The marker's `ETag`, empty when the store sent none.
    etag: String,
}

/// When this server last renewed the marker, by two clocks.
#[derive(Debug, Clone, Copy)]
pub(in crate::logs::store) struct Held {
    /// By the monotonic clock.
    at: Instant,
    /// By the wall clock, which counts the time a suspended machine slept,
    /// as the store's clock does and the monotonic one may not.
    wall: jiff::Timestamp,
}

impl Held {
    /// How long ago, the wall clock reading `now`: the longer of the two
    /// clocks, so a wall clock that jumped ahead counts, and one that went
    /// back changes nothing.
    fn age_by(self, now: jiff::Timestamp) -> Duration {
        let wall = Duration::try_from(now.duration_since(self.wall)).unwrap_or(Duration::ZERO);
        self.at.elapsed().max(wall)
    }

    pub(in crate::logs::store) fn age(self) -> Duration {
        self.age_by(jiff::Timestamp::now())
    }

    /// Whether this server still holds the marker for sure: renewed
    /// within the 5 minutes a renewal lasts, so 10 more pass before
    /// another server may take it over.
    pub(in crate::logs::store) fn fresh(self) -> bool {
        self.age() < RENEW
    }

    /// A renewal `ago` back by the wall clock.
    #[cfg(test)]
    pub(in crate::logs::store) fn ago(ago: Duration) -> Self {
        Self {
            at: Instant::now(),
            wall: jiff::Timestamp::now() - ago,
        }
    }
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
            every: RENEW,
            clock: jiff::Timestamp::now,
            conditions: None,
        })
    }

    /// Makes the lease due on every call, as if 5 minutes passed each time.
    #[cfg(test)]
    pub(in crate::logs::store) fn always_due(&mut self) {
        self.every = Duration::ZERO;
    }

    /// Reads the wall clock from `clock`.
    #[cfg(test)]
    pub(in crate::logs::store) fn set_clock(&mut self, clock: fn() -> jiff::Timestamp) {
        self.clock = clock;
    }

    /// How long ago the marker was last written: a wall clock that jumped
    /// ahead, as after a suspend, makes a renewal due.
    fn age(&self) -> Option<Duration> {
        let r = self.renewed.as_ref()?;
        Some(r.held.age_by((self.clock)()))
    }

    /// When this server last renewed the marker, if it holds it.
    pub(in crate::logs::store) fn held(&self) -> Option<Held> {
        self.renewed.as_ref().map(|r| r.held)
    }

    /// Whether a renewal is so late that another server may take the
    /// marker over soon, or this one never held it: an upload stops then.
    pub(in crate::logs::store) fn expiring(&self) -> bool {
        self.age().is_none_or(|a| a >= LATE)
    }

    /// Makes sure this server holds the marker of `remote` before it
    /// writes or deletes there: a request only when it last renewed over
    /// 5 minutes ago. Fails with [`Lost`] when the prefix is another
    /// Davy's, or another server wrote the marker since this one did and
    /// renewed it within 15 minutes, and with the store's error when it
    /// failed. A failed renewal is tried again on the next call; only a
    /// lost marker forgets the last one.
    pub(in crate::logs::store) fn hold(&mut self, remote: &Remote) -> Result<()> {
        self.check_conditions(remote)?;
        if self.age().is_some_and(|a| a < self.every) {
            return Ok(());
        }
        let held = self.renew(remote);
        if held.as_ref().is_err_and(is_lost) {
            self.renewed = None;
        }
        held
    }

    fn renew(&mut self, remote: &Remote) -> Result<()> {
        let started = Instant::now();
        let deadline = started + REQUEST_CAP;
        // A store that sent no `ETag` gets no `If-Match`: an empty one
        // matches no object, and some stores refuse it as malformed. The
        // marker is read for its `ETag` instead.
        let last = self.renewed.as_ref().map(|r| r.etag.clone());
        if let Some(etag) = last.filter(|e| !e.is_empty()) {
            // Still the marker this server wrote last: one write.
            let (body, write) = self.body(remote)?;
            let renewed =
                remote
                    .client
                    .put(&remote.marker(), body, Only::Matching(etag), deadline)?;
            if let Some(etag) = renewed {
                return self.confirm(remote, &write, etag, started);
            }
        }
        self.take(remote, started)
    }

    /// Reads the marker back after a write the store took, and holds the
    /// lease only if the marker is that write, `write` its id. The store
    /// passed the check of conditional PUTs, but one that lost the write,
    /// or ignores a condition now and then, would have another server's
    /// marker there, and two servers writing. Keeps the `ETag` the read
    /// gives, the write's when it gives none.
    fn confirm(
        &mut self,
        remote: &Remote,
        write: &str,
        etag: String,
        started: Instant,
    ) -> Result<()> {
        let deadline = Instant::now() + REQUEST_CAP;
        let found = remote
            .client
            .get(&remote.marker(), deadline)?
            .ok_or_else(|| lost("the marker is gone right after this server wrote it".into()))?;
        let back = parse(&found.bytes)?;
        if back.holder != self.holder || back.write != write {
            return Err(lost(
                "another server wrote the marker over this one's write: this server writes nothing more there".into(),
            ));
        }
        let etag = if found.etag.is_empty() {
            etag
        } else {
            found.etag
        };
        let wall = (self.clock)() - started.elapsed();
        self.renewed = Some(Renewed {
            held: Held { at: started, wall },
            etag,
        });
        Ok(())
    }

    /// Checks once that the store honours conditional PUTs. A store that
    /// does not is refused from then on; one that failed is checked again
    /// on the next call.
    fn check_conditions(&mut self, remote: &Remote) -> Result<()> {
        match &self.conditions {
            Some(Ok(())) => return Ok(()),
            Some(Err(ignored)) => return Err(ignored.clone().into()),
            None => {}
        }
        match precondition::check(&remote.client, &remote.probe()?) {
            Ok(()) => {
                self.conditions = Some(Ok(()));
                Ok(())
            }
            Err(e) => {
                if let Some(ignored) = e.downcast_ref::<Ignored>() {
                    self.conditions = Some(Err(ignored.clone()));
                }
                Err(e.context("checking that the store honours conditional PUTs"))
            }
        }
    }

    /// Reads the marker and writes it as this server's when it may: when
    /// there is none, or it is this store's and its holder is this server
    /// or one that has not renewed it for 15 minutes. Each write holds
    /// only if the marker is still the one read.
    fn take(&mut self, remote: &Remote, started: Instant) -> Result<()> {
        let deadline = started + REQUEST_CAP;
        let key = remote.marker();
        let client = &remote.client;
        let (body, write) = self.body(remote)?;
        let written = match client.get(&key, deadline)? {
            None => client.put(&key, body, Only::New, deadline)?,
            Some(found) => {
                let theirs = parse(&found.bytes)?;
                if theirs.store_id != remote.store_id {
                    return Err(lost(format!(
                        "the prefix holds the cold files of another Davy (store {}): nothing is written or deleted there",
                        theirs.store_id
                    )));
                }
                if theirs.holder != self.holder {
                    let age = match (found.date, found.modified) {
                        (Some(now), Some(then)) => now.duration_since(then),
                        _ => bail!("the store does not say when its marker was written"),
                    };
                    let stale = jiff::SignedDuration::try_from(STALE)?;
                    if age < stale {
                        return Err(lost(format!(
                            "another server holds this store: it renewed the marker {} s ago, and this one takes it over once it has not for 15 min",
                            age.as_secs()
                        )));
                    }
                }
                ensure!(
                    !found.etag.is_empty(),
                    "the store gives no ETag of its marker, so a takeover cannot be made safe"
                );
                client.put(&key, body, Only::Matching(found.etag), deadline)?
            }
        };
        let etag = written
            .ok_or_else(|| lost("another server wrote the marker at the same time".into()))?;
        self.confirm(remote, &write, etag, started)
    }

    /// The marker this server writes, and its new write id.
    fn body(&self, remote: &Remote) -> Result<(Vec<u8>, String)> {
        let ours = Marker {
            format: FORMAT,
            store_id: remote.store_id.clone(),
            holder: self.holder.clone(),
            write: crate::secret::random_hex()?[..16].to_owned(),
        };
        Ok((serde_json::to_vec(&ours)?, ours.write))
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

#[cfg(test)]
#[path = "cold_marker_tests.rs"]
mod tests;
