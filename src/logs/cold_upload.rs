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
use crate::{cold_store::client::REQUEST_CAP, retention::Lock, self_report};
use anyhow::{Context, Result};
use jiff::civil::Date;
use std::{
    collections::HashSet,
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
/// How long after a write the store did not answer a stop keeps the
/// marker: a write cut off longer ago has had time to land.
const LANDS: Duration = Duration::from_mins(2);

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
    /// When the last PUT or DELETE the store did not answer failed, as a
    /// cancelled upload, whatever pass sent it: it may still land, so a
    /// stop within [`LANDS`] of it keeps the marker rather than let the
    /// next start write meanwhile.
    unanswered: Option<Instant>,
    /// The last object sent whose check failed only as the store or the
    /// renewal did, so the next try checks it before it sends it again.
    unchecked: Option<send::Unchecked>,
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
            unanswered: None,
            unchecked: None,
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
    /// second, and the thread lets the marker go unless a write the store
    /// did not answer failed in the last 2 min; a request in flight gets
    /// a few seconds. Past them the thread is left to end on its own,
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
    /// Passes until the link stops: each minute, and after a failure as
    /// long as [`Backoff::after`] says. Then ends, see [`Uploader::end`].
    fn run(&mut self, wake: &mpsc::Receiver<()>) {
        self.passes(wake);
        self.end();
    }

    /// Lets the marker go, unless a write the store did not answer failed
    /// in the last 2 min, as the upload the stop cancelled: one that lands
    /// late could land after the next start took the marker.
    pub(in crate::logs::store) fn end(&mut self) {
        if self.unanswered.is_some_and(|at| at.elapsed() < LANDS) {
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
        let mut backoff = Backoff::new();
        loop {
            let wait = match self.pass() {
                Ok(()) => {
                    backoff = Backoff::new();
                    EVERY
                }
                // A stop cancels what the pass did: nothing to warn of.
                Err(_) if self.stopped() => return,
                Err(e) => {
                    let wait = backoff.after(&e);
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
                    if send::unanswered(&e) {
                        self.unanswered = Some(Instant::now());
                    }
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
        let back = there(&layout::file(self.remote.kind, &seg, project))
            || there(&layout::stub(self.remote.kind, &seg, project));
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
                for (project, path) in layout::local_files(self.remote.kind, &seg)? {
                    if self.stopped() {
                        return Ok(());
                    }
                    let skip = self.handed.contains(&path)
                        || self.skipped.contains(&path)
                        || layout::stub(self.remote.kind, &seg, project).exists();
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
        let stub = match Stub::of(path, self.remote.kind) {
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

/// How long the uploader waits after each pass that failed.
struct Backoff {
    /// The wait after the next failure, which doubles up to an hour.
    retry: Duration,
    /// The write of another server's marker the last failed pass found.
    seen: Option<String>,
}

impl Backoff {
    fn new() -> Self {
        Self {
            retry: EVERY,
            seen: None,
        }
    }

    /// How long to wait after the pass failed with `e`. While another
    /// server holds the marker, until it may be taken over, unless its
    /// holder renewed it since the last try: that one lives, and keeps
    /// it, so its marker is waited on as a failing store is, never less
    /// than until it may be taken over. Else `retry`, which then doubles
    /// up to an hour.
    fn after(&mut self, e: &anyhow::Error) -> Duration {
        let free = marker::free_in(e);
        let seen = free.map(|(_, write)| write.to_owned());
        let renewed = self.seen.is_some() && seen.is_some() && self.seen != seen;
        self.seen = seen;
        match free {
            Some((left, _)) if !renewed => left.min(MAX_WAIT),
            _ => {
                let left = free.map_or(Duration::ZERO, |(left, _)| left);
                let wait = self.retry.max(left).min(MAX_WAIT);
                self.retry = (wait * 2).min(MAX_WAIT);
                wait
            }
        }
    }
}

#[path = "cold_upload_send.rs"]
mod send;

#[cfg(test)]
#[path = "cold_upload_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cold_upload_hold_tests.rs"]
mod hold_tests;
