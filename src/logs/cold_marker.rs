//! The marker that says which Davy writes under a prefix, and this
//! server's hold on it. See "Failures" under "Object storage" in
//! docs/design.md.
//!
//! The marker, `PREFIX/davy-store.json`, holds the format, the store id,
//! the holder, a random id this data directory keeps in
//! `logs/cold/.holder`, the run, a random id this process made as it
//! started, a random id of each write, and whether its writer let it go
//! as it stopped. A marker of another store id is another Davy's prefix:
//! nothing is written there. One of this store id and another holder or
//! run is another server of the same store: restored, copied file by file
//! with the holder, or this data directory's own server before a crash.
//! One of this holder and run is this process's own only when it holds
//! the id of a write this process sent and did not see hold yet, so a
//! clone of the running process, which shares both, is another server
//! too.
//! It is taken over at once when its writer let it go, and otherwise once
//! it has not been renewed for 15 minutes by the store's clock. A holder
//! renews it on every pass of the uploader and before each write when it
//! last did over 5 minutes ago, by the monotonic or the wall clock,
//! whichever counted more, with `If-Match` on the marker it wrote last,
//! so a holder whose marker was taken finds out before it writes, and two
//! holders never write within the same 10 minutes. A renewal the store
//! refuses is never a takeover: it fails with [`Lost`], whoever wrote the
//! marker since, unless the marker holds a write of this lease whose
//! answer or read back failed, which it writes over. The next pass takes
//! any other marker only on the terms of any other server. After each
//! write it reads the marker back and checks that it holds the write's
//! id. A renewal the store fails is tried again. A server that stops
//! lets the marker go with one more write.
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
/// backups, so a restored server holds the marker as a new holder. A copy
/// of the data directory file by file keeps it: the run tells the two
/// servers apart.
pub(in crate::logs::store) const HOLDER: &str = ".holder";
const FORMAT: u32 = 1;
/// How long a holder writes on after it last renewed the marker.
const RENEW: Duration = Duration::from_mins(5);
/// How long a marker goes unrenewed before another holder takes it.
pub const STALE: Duration = Duration::from_mins(15);
/// How long past [`STALE`] a server waiting on another holder tries
/// again, as the store's clock gives the age in whole seconds.
const PAST_STALE: Duration = Duration::from_secs(5);
/// How old the last renewal gets before an upload whose renewals keep
/// failing stops: 5 minutes short of [`STALE`], as the store's clock and
/// this one's may differ, and the upload's last requests take time too.
const LATE: Duration = Duration::from_mins(10);
/// How long a stopping server waits to let the marker go.
const RELEASE_CAP: Duration = Duration::from_secs(5);

/// Why a store that sends no `ETag` holds no marker.
const NO_ETAG: &str = "a store must send one for every write and read of the marker, as each write sends it back as If-Match so it never goes over another server's; this server uploads and deletes nothing there";
/// The longest marker read.
const MAX_MARKER: usize = 4096;
/// How many unanswered writes of the marker a lease keeps the ids of.
const MAX_SENT: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    format: u32,
    store_id: String,
    holder: String,
    /// A random id of the process that wrote it, new on each start. Empty
    /// in a marker without it.
    #[serde(default)]
    run: String,
    /// A random id of this write, so each write has its own `ETag` and an
    /// `If-Match` on an older one fails. Empty in a marker without it.
    #[serde(default)]
    write: String,
    /// Whether its writer let it go as it stopped, so that any server of
    /// the store may take it at once.
    #[serde(default)]
    released: bool,
}

/// The marker is another server's, or another Davy's: this server writes
/// and deletes nothing there until it holds it again.
#[derive(Debug)]
pub(in crate::logs::store) struct Lost {
    text: String,
    /// How long until this server may take the marker over, when another
    /// server of the store holds it and the store said when it renewed,
    /// and the id of the write it found, which a renewal changes.
    free_in: Option<(Duration, String)>,
}

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Lost {}

/// Whether `e` says the marker is lost, rather than that the store failed.
pub(in crate::logs::store) fn is_lost(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Lost>().is_some()
}

/// How long until the marker `e` says another server holds may be taken
/// over, a few seconds past it, so the try after that wait takes it, and
/// the id of the marker's write, which tells whether its holder renewed
/// it before that try.
pub(in crate::logs::store) fn free_in(e: &anyhow::Error) -> Option<(Duration, &str)> {
    let (left, write) = e.downcast_ref::<Lost>()?.free_in.as_ref()?;
    Some((*left, write))
}

fn lost(text: String) -> anyhow::Error {
    Lost {
        text,
        free_in: None,
    }
    .into()
}

/// This server's hold on the marker of its store.
pub(in crate::logs::store) struct Lease {
    holder: String,
    /// This process's id in the marker, made when the lease is.
    run: String,
    /// The ids of the writes of the marker this lease sent since a write
    /// last held, the newest last: a marker is this process's own only if
    /// it holds one of them. A clone of the running process, as a VM
    /// snapshot with its memory makes, shares the holder and the run, but
    /// each clone sends writes of its own.
    sent: Vec<String>,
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
    /// The marker's `ETag`, never empty: a store that sends none is
    /// refused before this server holds.
    etag: String,
    /// How many renewals with this `ETag` the store refused in a row, each
    /// with a read after it that failed: the lease is due until a renewal
    /// holds, however young, and expiring from the second on.
    refusals: u32,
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
    /// written when there is none, and a run id of its own.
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
            run: crate::secret::random_hex()?[..16].to_owned(),
            sent: Vec::new(),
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

    /// Takes the store's handling of conditional PUTs as checked.
    #[cfg(test)]
    pub(in crate::logs::store) fn skip_conditions(&mut self) {
        self.conditions = Some(Ok(()));
    }

    /// A clone of this lease, as of a process whose memory was copied
    /// while it ran.
    #[cfg(test)]
    pub(in crate::logs::store) fn clone_process(&self) -> Self {
        Self {
            holder: self.holder.clone(),
            run: self.run.clone(),
            sent: self.sent.clone(),
            renewed: self.renewed.as_ref().map(|r| Renewed {
                held: r.held,
                etag: r.etag.clone(),
                refusals: r.refusals,
            }),
            every: self.every,
            clock: self.clock,
            conditions: self.conditions.clone(),
        }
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
    /// marker over soon, or this one never held it, or the store refused
    /// two renewals in a row without a read to say who holds it, as when
    /// another server took it: an upload stops then.
    pub(in crate::logs::store) fn expiring(&self) -> bool {
        let refused = self.renewed.as_ref().is_some_and(|r| r.refusals >= 2);
        refused || self.age().is_none_or(|a| a >= LATE)
    }

    /// Makes sure this server holds the marker of `remote` before it
    /// writes or deletes there: a request only when it last renewed over
    /// 5 minutes ago. Fails with [`Lost`] when the prefix is another
    /// Davy's, when another server holds the marker and did not let it go
    /// and renewed it within 15 minutes, and when a renewal finds that
    /// another server wrote it since this one did; with the store's error
    /// when it failed. A failed renewal is tried again on the next call,
    /// and one the store refused is due until one holds; only a lost
    /// marker forgets the last one.
    pub(in crate::logs::store) fn hold(&mut self, remote: &Remote) -> Result<()> {
        self.hold_within(remote, self.every)
    }

    /// [`Lease::hold`], but renews once the last renewal is half as old
    /// as one is due: an upload that ends hands its file to the writer
    /// with at least 2.5 of the 5 minutes left to settle it.
    pub(in crate::logs::store) fn hold_fresh(&mut self, remote: &Remote) -> Result<()> {
        self.hold_within(remote, self.every / 2)
    }

    fn hold_within(&mut self, remote: &Remote, every: Duration) -> Result<()> {
        self.check_conditions(remote)?;
        let refused = self.renewed.as_ref().is_some_and(|r| r.refusals > 0);
        if !refused && self.age().is_some_and(|a| a < every) {
            return Ok(());
        }
        let held = self.renew(remote);
        if held.as_ref().is_err_and(is_lost) {
            self.renewed = None;
        }
        held
    }

    /// Lets the marker go as this server stops, so the next server, this
    /// one restarted or another, takes it at once: one write with
    /// `If-Match` on its last, which marks it released. Nothing when this
    /// server does not hold it.
    pub(in crate::logs::store) fn release(&mut self, remote: &Remote) -> Result<()> {
        let Some(last) = self.renewed.take() else {
            return Ok(());
        };
        let deadline = Instant::now() + RELEASE_CAP;
        let (body, _write) = self.body(remote, true)?;
        let only = Only::Matching(last.etag);
        let released = remote.client.put(&remote.marker(), body, only, deadline)?;
        released.map(drop).ok_or_else(|| {
            lost("the store refused the write: the marker changed or is gone since this server last renewed it, by another server or by a renewal of this one whose answer never came".into())
        })
    }

    fn renew(&mut self, remote: &Remote) -> Result<()> {
        let started = Instant::now();
        let deadline = started + REQUEST_CAP;
        let Some(last) = self.renewed.as_ref().map(|r| r.etag.clone()) else {
            return self.take(remote, started, Why::Take);
        };
        // Still the marker this server wrote last: one write.
        let (body, write) = self.sending(remote)?;
        let only = Only::Matching(last);
        if let Some(etag) = remote.client.put(&remote.marker(), body, only, deadline)? {
            return self.confirm(remote, &write, etag, started);
        }
        // Due until a renewal holds, though the read below may fail.
        if let Some(r) = &mut self.renewed {
            r.refusals += 1;
        }
        self.take(remote, started, Why::Renewal)
    }

    /// Reads the marker back after a write the store took, and holds the
    /// lease only if the marker is that write, `write` its id. The store
    /// passed the check of conditional PUTs, but one that lost the write,
    /// or ignores a condition now and then, would have another server's
    /// marker there, and two servers writing. Keeps the `ETag` the read
    /// gives, the write's when it gives none, and fails without holding
    /// when neither gave one: with no `ETag` a renewal has no `If-Match`
    /// to send, and no condition keeps it off another server's marker.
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
        // More lenient than the probe, which wants both: the probe showed
        // that the store sends `ETag`s, and one answer that lost its own,
        // as to a proxy that strips it, still leaves the other to send as
        // `If-Match`, all a renewal needs.
        ensure!(
            !(etag.is_empty() && found.etag.is_empty()),
            "the store answered the write of the marker and its read back without an ETag: {NO_ETAG}"
        );
        let back = parse(&found.bytes)?;
        if !self.ours(&back) || back.write != write {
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
        self.sent.clear();
        self.renewed = Some(Renewed {
            held: Held { at: started, wall },
            etag,
            refusals: 0,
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
    /// there is none, or it is this store's and holds a write this lease
    /// sent, or its writer let it go, or has not renewed it for 15
    /// minutes. On a renewal, `why`, only a marker of a write this lease
    /// sent may be written over: a store that refused the renewal and
    /// holds it lost the answer to that write or its read back. Each write
    /// holds only if the marker is still the one read.
    fn take(&mut self, remote: &Remote, started: Instant, why: Why) -> Result<()> {
        let deadline = started + REQUEST_CAP;
        let key = remote.marker();
        let client = &remote.client;
        let found = client.get(&key, deadline)?;
        // An id goes into `sent` only for a write that is sent, so reads
        // that end without one push out no id of a write that may hold.
        let (written, write) = match found {
            None if why == Why::Renewal => {
                return Err(lost(
                    "the store refused this server's renewal of the marker, which is gone: this server writes and deletes nothing there until it takes the marker again".into(),
                ));
            }
            None => {
                let (body, write) = self.sending(remote)?;
                (client.put(&key, body, Only::New, deadline)?, write)
            }
            Some(found) => {
                let theirs = parse(&found.bytes)?;
                if theirs.store_id != remote.store_id {
                    return Err(lost(format!(
                        "the prefix holds the cold files of another Davy (store {}): nothing is written or deleted there",
                        theirs.store_id
                    )));
                }
                let age = found
                    .date
                    .zip(found.modified)
                    .map(|(now, then)| now.duration_since(then));
                if !self.ours(&theirs) {
                    self.may_take(&theirs, age, why)?;
                }
                ensure!(
                    !found.etag.is_empty(),
                    "the store answered a read of the marker without an ETag: {NO_ETAG}"
                );
                let (body, write) = self.sending(remote)?;
                let only = Only::Matching(found.etag);
                (client.put(&key, body, only, deadline)?, write)
            }
        };
        let etag = written
            .ok_or_else(|| lost("another server wrote the marker at the same time".into()))?;
        self.confirm(remote, &write, etag, started)
    }

    /// Whether `theirs` was written by this process: its holder, its run
    /// and the id of a write this lease sent and did not see hold.
    fn ours(&self, theirs: &Marker) -> bool {
        theirs.holder == self.holder && theirs.run == self.run && self.sent.contains(&theirs.write)
    }

    /// Fails with [`Lost`] unless this server may take over `theirs`,
    /// another server's marker written `age` ago by the store's clock: on
    /// a take, when its writer let it go or has not renewed it for 15
    /// minutes; on a renewal, never.
    fn may_take(&self, theirs: &Marker, age: Option<jiff::SignedDuration>, why: Why) -> Result<()> {
        let who = if theirs.holder == self.holder {
            format!(
                "a server of this data directory or of a copy of it (run {})",
                theirs.run
            )
        } else {
            format!("the server of holder {}", theirs.holder)
        };
        let ago = age.map_or_else(
            || "at a time the store does not say".to_owned(),
            |a| format!("{} s ago", a.as_secs()),
        );
        if why == Why::Renewal {
            return Err(lost(format!(
                "the store refused this server's renewal of the marker: {who} wrote it {ago}; this server writes and deletes nothing there until it takes the marker again"
            )));
        }
        if theirs.released {
            return Ok(());
        }
        let Some(age) = age else {
            bail!("the store does not say when its marker was written");
        };
        let left = jiff::SignedDuration::try_from(STALE)? - age;
        if left.is_positive() {
            return Err(Lost {
                text: format!(
                    "another server holds this store: {who} renewed the marker {ago}, and this one takes it over once it has not for 15 min"
                ),
                free_in: Some((Duration::try_from(left)? + PAST_STALE, theirs.write.clone())),
            }
            .into());
        }
        Ok(())
    }

    /// [`Lease::body`] of a write that may hold, its id kept in `sent`.
    fn sending(&mut self, remote: &Remote) -> Result<(Vec<u8>, String)> {
        let (body, write) = self.body(remote, false)?;
        if self.sent.len() == MAX_SENT {
            self.sent.remove(0);
        }
        self.sent.push(write.clone());
        Ok((body, write))
    }

    /// The marker this server writes, let go when `released`, and its new
    /// write id.
    fn body(&self, remote: &Remote, released: bool) -> Result<(Vec<u8>, String)> {
        let ours = Marker {
            format: FORMAT,
            store_id: remote.store_id.clone(),
            holder: self.holder.clone(),
            run: self.run.clone(),
            write: crate::secret::random_hex()?[..16].to_owned(),
            released,
        };
        Ok((serde_json::to_vec(&ours)?, ours.write))
    }
}

/// Why the marker is read before a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// To take it: this server does not hold it.
    Take,
    /// To renew it: this server held it, and the store refused its
    /// `If-Match`.
    Renewal,
}

/// Who holds the marker of a store, as `davy doctor` says it.
#[derive(Debug, PartialEq, Eq)]
pub enum Holder {
    /// No marker yet: nothing was uploaded.
    Nobody,
    /// A marker its last server let go as it stopped: the next server of
    /// the store takes it at once.
    Released,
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
    if marker.released {
        return Ok(Holder::Released);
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
