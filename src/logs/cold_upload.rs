//! The uploader: on a thread of its own, it sends each finished cold file
//! to the object store and checks it (step 5), and deletes the objects of
//! cut files, in one queue so a delete never runs before an upload of the
//! same key it follows. Steps 6 and 7, which change the log root, are the
//! writer's, see `settle`. See "Lifecycle" under "Object storage" in
//! docs/design.md.

use super::{
    layout,
    marker::{self, Held, Lease},
    remote::Remote,
    stub::Stub,
};
use crate::{
    cold_store::{
        StoreError,
        client::{Cancel, REQUEST_CAP},
    },
    retention::Lock,
    self_report,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use jiff::civil::Date;
use std::{
    collections::HashSet,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How often the uploader looks for work, and how long it waits after the
/// first failure; the wait doubles with each failure after.
const EVERY: Duration = Duration::from_mins(1);
const MAX_WAIT: Duration = Duration::from_hours(1);
/// The largest object one PUT sends.
const MAX_PUT: u64 = 5 << 30;
/// How long a stopping server waits for a request in flight.
const STOP_WAIT: Duration = Duration::from_secs(10);
/// How often an upload in flight looks at the lease, which renews it when
/// it is due, and tries again a renewal that failed.
const WATCH: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(30)
};
/// How often an upload in flight looks whether the server stops.
const POLL: Duration = Duration::from_millis(500);
/// How long the end of an upload waits before it tries a failed request
/// again: none in tests, which wait for nothing.
const AGAIN: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(30)
};
/// How many times the end of an upload sends a request the store failed,
/// 5 minutes of tries at [`AGAIN`].
const TRIES: u32 = 10;

/// A file the store holds and checked, for the writer's steps 6 and 7.
pub(in crate::logs::store) struct Uploaded {
    /// The local file, `<project>.dlc`.
    pub(in crate::logs::store) path: PathBuf,
    /// Its stub, encoded.
    pub(in crate::logs::store) stub: Vec<u8>,
    /// When the marker was last renewed, as the upload ended: the writer
    /// settles nothing once the renewal is due again.
    pub(in crate::logs::store) held: Held,
}

/// A test's hook into [`Uploader::drop_if_back`].
#[cfg(test)]
type Window = Box<dyn FnMut(&Lock) + Send>;

/// The uploader's side: what it needs to work, apart from the writer.
pub(in crate::logs::store) struct Uploader {
    root: PathBuf,
    remote: Arc<Remote>,
    lock: Lock,
    lease: Lease,
    done: mpsc::Sender<Uploaded>,
    /// Files the writer could not settle, to be sent again.
    failed: mpsc::Receiver<PathBuf>,
    /// Files sent to the writer whose `.dlc` may still be there.
    handed: HashSet<PathBuf>,
    /// Files that cannot be uploaded, warned of once, each until it is
    /// gone from the disk.
    skipped: HashSet<PathBuf>,
    /// Tombstones whose delete failed, warned of once and tried again on
    /// each pass.
    undeleted: HashSet<String>,
    /// Whether this pass sent a PUT or a DELETE the store did not answer,
    /// as a cancelled upload: it may still land, so a stop keeps the
    /// marker rather than let the next start write meanwhile.
    unanswered: bool,
    stop: Arc<AtomicBool>,
    /// Runs between a tombstone's check and its removal, as retention
    /// could, given the lock.
    #[cfg(test)]
    window: Option<Window>,
    /// The warnings of [`Uploader::warn`], for a test to read.
    #[cfg(test)]
    warned: Vec<String>,
}

/// The writer's side of the uploader.
pub(in crate::logs::store) struct Link {
    pub(in crate::logs::store) done: mpsc::Receiver<Uploaded>,
    /// What the writer could not settle yet, for the lock.
    pub(in crate::logs::store) waiting: Vec<Uploaded>,
    failed: mpsc::Sender<PathBuf>,
    thread: Option<Running>,
}

struct Running {
    stop: Arc<AtomicBool>,
    wake: mpsc::Sender<()>,
    ended: mpsc::Receiver<()>,
    thread: JoinHandle<()>,
}

impl Link {
    /// Starts the uploader of the log root `root`.
    pub(in crate::logs::store) fn start(
        root: &Path,
        remote: Arc<Remote>,
        lock: Lock,
    ) -> Result<Self> {
        let (mut link, mut uploader) = Self::inline(root, remote, lock)?;
        let stop = uploader.stop.clone();
        let (wake, woken) = mpsc::channel();
        let (end, ended) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("davy-cold-upload".into())
            .spawn(move || {
                uploader.run(&woken);
                let _gone = end.send(());
            })?;
        link.thread = Some(Running {
            stop,
            wake,
            ended,
            thread,
        });
        Ok(link)
    }

    /// The two sides with no thread: a test runs passes itself.
    pub(in crate::logs::store) fn inline(
        root: &Path,
        remote: Arc<Remote>,
        lock: Lock,
    ) -> Result<(Self, Uploader)> {
        let (done, rx) = mpsc::channel();
        let (failed, failures) = mpsc::channel();
        let uploader = Uploader {
            root: root.to_path_buf(),
            remote,
            lock,
            lease: Lease::new(root)?,
            done,
            failed: failures,
            handed: HashSet::new(),
            skipped: HashSet::new(),
            undeleted: HashSet::new(),
            unanswered: false,
            stop: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            window: None,
            #[cfg(test)]
            warned: Vec::new(),
        };
        let link = Self {
            done: rx,
            waiting: Vec::new(),
            failed,
            thread: None,
        };
        Ok((link, uploader))
    }

    /// Hands back a file the writer could not settle: the uploader sends
    /// it again on its next pass.
    pub(in crate::logs::store) fn failed(&self, path: PathBuf) {
        let _gone = self.failed.send(path);
    }

    /// Starts a pass now rather than at the next minute.
    pub(in crate::logs::store) fn nudge(&self) {
        if let Some(r) = &self.thread {
            let _gone = r.wake.send(());
        }
    }

    /// Stops the uploader. An upload in flight is cancelled within half a
    /// second, and the thread lets the marker go unless the last pass sent
    /// a write the store did not answer; a request in flight gets a few
    /// seconds. Past them the thread is left to end on its own,
    /// which loses nothing: a file is local until the writer settles it.
    pub(in crate::logs::store) fn stop(&mut self) {
        let Some(r) = self.thread.take() else {
            return;
        };
        r.stop.store(true, Ordering::Relaxed);
        drop(r.wake);
        if r.ended.recv_timeout(STOP_WAIT).is_ok() {
            let _panic = r.thread.join();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Uploader {
    /// Passes until the link stops: each minute, and after a failure a
    /// minute, then twice as long each time up to an hour, or, while
    /// another server holds the marker, until it may be taken over. Then lets the
    /// marker go, unless the last pass sent a write the store did not
    /// answer, as the upload the stop cancelled: one that lands late
    /// could land after the next start took the marker.
    fn run(&mut self, wake: &mpsc::Receiver<()>) {
        self.passes(wake);
        if self.unanswered {
            self_report::info(
                "cold store",
                "keeping the store marker as the server stops, as a write the store did not answer may still land: the next start uploads nothing until 15 min after its last renewal",
            );
        } else {
            self.release();
        }
    }

    /// Lets the marker go, so the next start takes it at once. One that
    /// fails leaves it to go stale: the next server waits 15 minutes.
    pub(in crate::logs::store) fn release(&mut self) {
        if let Err(e) = self.lease.release(&self.remote) {
            self_report::warn(
                "cold store",
                format_args!(
                    "letting the store marker go as the server stops: {e:#}; unless another server let it go or took it since, the next start uploads nothing until 15 min after its last renewal"
                ),
            );
        }
    }

    fn passes(&mut self, wake: &mpsc::Receiver<()>) {
        let mut retry = EVERY;
        loop {
            let wait = match self.pass() {
                Ok(()) => {
                    retry = EVERY;
                    EVERY
                }
                // A stop cancels what the pass did: nothing to warn of.
                Err(_) if self.stopped() => return,
                Err(e) => {
                    let wait = next_wait(&e, &mut retry);
                    self_report::warn(
                        "cold store",
                        format_args!("{e:#}; tried again in {} min", wait.as_secs().div_ceil(60)),
                    );
                    wait
                }
            };
            if self.stopped() {
                return;
            }
            match wake.recv_timeout(wait) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// One pass: the lease renewed when due, with or without work, the
    /// deletes the tombstones ask for, then the uploads, oldest day first.
    /// Stops at the first failure of the store.
    pub(in crate::logs::store) fn pass(&mut self) -> Result<()> {
        self.unanswered = false;
        self.lease.hold(&self.remote)?;
        self.deletes()?;
        self.uploads()
    }

    /// Deletes the object of each tombstone whose file is not back, then
    /// the tombstone. A delete the store refuses keeps its tombstone, for
    /// the next pass, and holds back no other delete and no upload.
    fn deletes(&mut self) -> Result<()> {
        let dir = layout::deletes_dir(&self.root);
        let mut removed = false;
        for (name, (day, seq, project)) in layout::tombstones(&self.root)? {
            if self.stopped() {
                break;
            }
            if !self.drop_if_back(&dir.join(&name), (day, seq, project))? {
                self.lease.hold(&self.remote)?;
                let key = self.remote.object(day, seq, project);
                let deleted = self
                    .remote
                    .client
                    .delete(&key, Instant::now() + REQUEST_CAP);
                if let Err(e) = deleted {
                    self.unanswered |= e.status().is_none();
                    if self.undeleted.insert(name.clone()) {
                        self_report::warn(
                            "cold store",
                            format_args!(
                                "deleting the object of {day}/{seq}/{project}: {e}; \
                                 tried again on each pass"
                            ),
                        );
                    }
                    continue;
                }
                // The object is gone, and no upload of its key runs but on
                // this thread: a cut since then wrote this tombstone again
                // for nothing.
                let _held = self.lock.hold();
                layout::remove_file(&dir.join(&name))?;
            }
            self.undeleted.remove(&name);
            removed = true;
        }
        if removed {
            layout::sync_dir(&dir)?;
        }
        Ok(())
    }

    /// Removes the tombstone at `path` when `project`'s file in segment
    /// `seq` of `day` is on the disk, local or as a stub: a cut a crash
    /// stopped wrote it, and the next cut writes it again if it still
    /// should. Whether it removed it. The look and the removal hold the
    /// lock, as retention writes a tombstone and removes the file under
    /// it: a file cut between the two would lose its tombstone, and its
    /// object would stay in the store.
    fn drop_if_back(&mut self, path: &Path, (day, seq, project): (Date, u32, u64)) -> Result<bool> {
        let _held = self.lock.hold();
        let seg = layout::segment_dir(&self.root, day, seq);
        let there = |p: &Path| std::fs::symlink_metadata(p).is_ok();
        let back = there(&layout::file(&seg, project)) || there(&layout::stub(&seg, project));
        #[cfg(test)]
        if let Some(window) = &mut self.window {
            window(&self.lock);
        }
        if back {
            layout::remove_file(path)?;
        }
        Ok(back)
    }

    /// Sends each local file that has no stub, oldest day first.
    fn uploads(&mut self) -> Result<()> {
        for path in self.failed.try_iter() {
            self.handed.remove(&path);
        }
        self.handed.retain(|p| p.exists());
        // Retention cuts a skipped file in time, and a server that runs
        // for years would otherwise keep every path it ever skipped.
        self.skipped.retain(|p| p.exists());
        for day in layout::days(&self.root)? {
            for seq in layout::segments(&self.root, day)? {
                let seg = layout::segment_dir(&self.root, day, seq);
                for (project, path) in layout::local_files(&seg)? {
                    if self.stopped() {
                        return Ok(());
                    }
                    let skip = self.handed.contains(&path)
                        || self.skipped.contains(&path)
                        || layout::stub(&seg, project).exists();
                    if !skip {
                        self.upload((day, seq, project), &path)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Step 5 for one file. A file that cannot be read as a cold file, or
    /// is too big for one PUT, stays local with a warning.
    fn upload(&mut self, (day, seq, project): (Date, u32, u64), path: &Path) -> Result<()> {
        let stub = match Stub::of(path) {
            Ok(stub) if stub.size <= MAX_PUT => stub,
            Ok(stub) => {
                let e = anyhow::anyhow!("{} bytes, over the 5 GiB of one PUT", stub.size);
                self.skip(path, &e);
                return Ok(());
            }
            // Cut since it was listed: its tombstone says what to do.
            Err(_) if !path.exists() => return Ok(()),
            Err(e) => {
                self.skip(path, &e);
                return Ok(());
            }
        };
        self.lease.hold(&self.remote)?;
        let key = self.remote.object(day, seq, project);
        let sent = self.send_held(&key, path, &stub, &format!("{day}/{seq}/{project}"));
        match sent {
            Ok(()) => {}
            Err(_) if !path.exists() => return Ok(()),
            Err(e) => return Err(e.context(format!("uploading {day}/{seq}/{project}"))),
        }
        let held = self.lease.held().context("the marker is not held")?;
        let done = Uploaded {
            path: path.to_path_buf(),
            stub: stub.encode(),
            held,
        };
        // A writer that stopped settles nothing: the file is sent again.
        if self.done.send(done).is_ok() {
            self.handed.insert(path.to_path_buf());
        }
        Ok(())
    }

    /// Sends the file at `path` as `key` while the lease is renewed when
    /// due, then renews it if it is half due and checks the object. A
    /// server whose marker was taken meanwhile, whose renewals kept
    /// failing until another server may take it, or that stops, cancels
    /// the upload, so the writer settles nothing. `what` names the file in
    /// a warning.
    fn send_held(&mut self, key: &str, path: &Path, stub: &Stub, what: &str) -> Result<()> {
        let etag = self
            .watched(key, path, stub)
            .inspect_err(|e| self.unanswered |= unanswered(e))?;
        self.finish(key, stub, &etag, what)
    }

    /// Sends the file at `path` as `key`, and looks at the lease every
    /// 30 s meanwhile, whether the server stops more often.
    fn watched(&mut self, key: &str, path: &Path, stub: &Stub) -> Result<String> {
        let (remote, lease, stop) = (&*self.remote, &mut self.lease, &*self.stop);
        let cancel = Cancel::new();
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let sending = &cancel;
            scope.spawn(move || {
                let _gone = tx.send(send(remote, key, path, stub, sending));
            });
            let (mut lost, mut looked) = (None, Instant::now());
            let sent = loop {
                match rx.recv_timeout(POLL.min(WATCH)) {
                    Ok(sent) => break sent,
                    Err(mpsc::RecvTimeoutError::Timeout) if stop.load(Ordering::Relaxed) => {
                        cancel.cancel();
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if lost.is_none() && looked.elapsed() >= WATCH {
                            looked = Instant::now();
                            lost = renew_during(lease, remote, &cancel);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the upload stopped"),
                }
            };
            if stop.load(Ordering::Relaxed) {
                let stops =
                    "the server stops: the upload is cancelled, and sent again after a restart";
                return Err(sent
                    .err()
                    .map_or_else(|| anyhow!(stops), |e| e.context(stops)));
            }
            match lost {
                Some(e) => Err(during(e)),
                None => sent,
            }
        })
    }

    /// Renews the lease when it is half due, then checks the object `key`,
    /// the file `what`. A request the store failed with a `5xx` or a `409`,
    /// or did not answer, is tried again every 30 s, 10 times at most and
    /// while the lease is not late, with a warning at the first failure;
    /// then the pass fails, and the uploader backs off. Any other failure,
    /// as a `403`, fails it at once.
    fn finish(&mut self, key: &str, stub: &Stub, etag: &str, what: &str) -> Result<()> {
        let mut tried = 0;
        loop {
            tried += 1;
            let checked = (self.lease.hold_fresh(&self.remote))
                .map_err(during)
                .and_then(|()| check(&self.remote, key, stub, etag));
            let Err(e) = checked else {
                return Ok(());
            };
            if !again(&e) || self.lease.expiring() || tried >= TRIES {
                return Err(e);
            }
            if tried == 1 {
                self.warn(format_args!(
                    "checking {what} after its upload: {e:#}; tried again every {} s, {TRIES} times at most",
                    AGAIN.as_secs()
                ));
            }
            if !self.pause(AGAIN) {
                return Err(e);
            }
        }
    }

    /// Waits `wait`, less when the server stops: whether it did not.
    fn pause(&self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        while !self.stopped() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(POLL));
        }
        false
    }

    /// Warns under "cold store", and keeps the warning for a test.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "a test reads the warnings")
    )]
    fn warn(&mut self, message: std::fmt::Arguments<'_>) {
        #[cfg(test)]
        self.warned.push(message.to_string());
        self_report::warn("cold store", message);
    }

    fn skip(&mut self, path: &Path, e: &anyhow::Error) {
        self_report::warn(
            "cold store",
            format_args!("{} stays on the disk: {e:#}", path.display()),
        );
        self.skipped.insert(path.to_path_buf());
    }
}

/// The error of a renewal during an upload, said as a lost marker only
/// when it is one.
fn during(e: anyhow::Error) -> anyhow::Error {
    if marker::is_lost(&e) {
        e.context("the marker was lost during the upload")
    } else {
        e.context("renewing the marker during the upload")
    }
}

/// Whether `e` is a failure of the store that the same request may not
/// meet again: a `5xx`, a `409`, or no answer at all.
fn again(e: &anyhow::Error) -> bool {
    !marker::is_lost(e)
        && e.downcast_ref::<StoreError>()
            .is_some_and(|s| s.again() || s.status().is_none())
}

/// How long to wait after the pass failed with `e`: until the marker may
/// be taken over when another server holds it, else `retry`, which then
/// doubles up to an hour.
fn next_wait(e: &anyhow::Error, retry: &mut Duration) -> Duration {
    if let Some(left) = marker::free_in(e) {
        return left.min(MAX_WAIT);
    }
    let wait = *retry;
    *retry = (wait * 2).min(MAX_WAIT);
    wait
}

/// Whether `e` is a request the store may have taken without answering:
/// one cancelled, timed out, or cut off.
fn unanswered(e: &anyhow::Error) -> bool {
    (e.downcast_ref::<StoreError>()).is_some_and(|s| s.status().is_none())
}

/// Renews `lease` when due during an upload. A renewal that failed is
/// tried again at the next look, until the marker is lost or the lease is
/// expiring: then the upload is cancelled, with that error.
fn renew_during(lease: &mut Lease, remote: &Remote, cancel: &Cancel) -> Option<anyhow::Error> {
    let e = lease.hold(remote).err()?;
    if marker::is_lost(&e) || lease.expiring() {
        cancel.cancel();
        return Some(e);
    }
    None
}

/// Sends the file at `path` as `key`, signed with its SHA-256, until
/// `cancel`, and returns the object's `ETag`.
fn send(remote: &Remote, key: &str, path: &Path, stub: &Stub, cancel: &Cancel) -> Result<String> {
    let sha256 = file_sha256(path, cancel)?;
    let deadline = Instant::now() + REQUEST_CAP + Duration::from_secs(stub.size / (256 << 10));
    let file = path.to_path_buf();
    let etag = remote
        .client
        .put_file(key, file, stub.size, &sha256, deadline, cancel)?;
    Ok(etag)
}

/// Checks the object `key` against what was sent: the `ETag` the PUT got,
/// so no other write came after it, the size, and the tail byte for byte.
fn check(remote: &Remote, key: &str, stub: &Stub, etag: &str) -> Result<()> {
    let client = &remote.client;
    let deadline = Instant::now() + REQUEST_CAP;
    let Some(head) = client.head(key, deadline)? else {
        bail!("the store does not hold the object it took");
    };
    ensure!(
        head.size == stub.size,
        "the store holds {} bytes of {} sent",
        head.size,
        stub.size
    );
    // A store that sent no `ETag` for one of the two has nothing to match.
    ensure!(
        etag.is_empty() || head.etag.is_empty() || head.etag == etag,
        "the store holds another object than the one sent: another write came after it"
    );
    let tail = client.range(
        key,
        stub.tail_at,
        stub.tail.len() as u64,
        stub.size,
        deadline,
    )?;
    ensure!(
        tail == stub.tail,
        "the store holds other bytes than were sent"
    );
    Ok(())
}

/// The SHA-256 of the file at `path`, read 1 MiB at a time until
/// `cancel`, so a stop need not wait for the hash of a file of gigabytes.
fn file_sha256(path: &Path, cancel: &Cancel) -> Result<[u8; 32]> {
    use sha2::{Digest as _, Sha256};
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        ensure!(!cancel.cancelled(), "the upload is cancelled");
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().into())
}

#[cfg(test)]
#[path = "cold_upload_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cold_upload_hold_tests.rs"]
mod hold_tests;
