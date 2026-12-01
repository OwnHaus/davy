//! The end of step 5: the PUT of one file while the lease is renewed,
//! then the check of the object it made. See "Lifecycle" under "Object
//! storage" in docs/design.md.

use super::{
    super::{marker, marker::Lease, remote::Remote, stub::Stub},
    Uploader,
};
use crate::cold_store::{
    Kind, StoreError,
    client::{Cancel, REQUEST_CAP},
};
use anyhow::{Result, anyhow, bail, ensure};
use std::{
    io::Read,
    path::Path,
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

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

/// An object the store took whose check failed as the store or the
/// renewal did, not as the object did.
pub(super) struct Unchecked {
    key: String,
    stub: Stub,
    /// The `ETag` its PUT got, which the check matches.
    etag: String,
}

impl Uploader {
    /// Sends the file at `path` as `key` while the lease is renewed when
    /// due, then renews it if it is half due and checks the object. A
    /// server whose marker was taken meanwhile, whose renewals kept
    /// failing until another server may take it, or that stops, cancels
    /// the upload, so the writer settles nothing. An object of the same
    /// file sent before, whose check failed only as the store did, is
    /// checked again rather than sent: the check finds any write after
    /// it by its `ETag`. `what` names the file in a warning.
    pub(super) fn send_held(
        &mut self,
        key: &str,
        path: &Path,
        stub: &Stub,
        what: &str,
    ) -> Result<()> {
        let etag = match self.unchecked.take() {
            Some(u) if u.key == key && u.stub == *stub => u.etag,
            _ => self.watched(key, path, stub)?,
        };
        let checked = self.finish(key, stub, &etag, what);
        if checked.as_ref().is_err_and(again) {
            self.unchecked = Some(Unchecked {
                key: key.to_owned(),
                stub: stub.clone(),
                etag,
            });
        }
        checked
    }

    /// Sends the file at `path` as `key`, and looks at the lease every
    /// 30 s meanwhile, whether the server stops more often. A PUT the
    /// store did not answer is noted before a stop's or a renewal's error
    /// takes its place.
    fn watched(&mut self, key: &str, path: &Path, stub: &Stub) -> Result<String> {
        let (remote, lease, stop) = (&*self.remote, &mut self.lease, &*self.stop);
        let noted = &mut self.unanswered;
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
            if let Err(e) = &sent
                && e.downcast_ref::<StoreError>().is_some_and(unanswered)
            {
                *noted = Some(Instant::now());
            }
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
    pub(super) fn finish(&mut self, key: &str, stub: &Stub, etag: &str, what: &str) -> Result<()> {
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
/// meet again: a `5xx`, a `409`, or no answer at all. An answer that came
/// and was wrong, as other bytes than asked or an object that is gone, is
/// no such failure, though it carries no status either.
fn again(e: &anyhow::Error) -> bool {
    !marker::is_lost(e)
        && e.downcast_ref::<StoreError>()
            .is_some_and(|s| s.kind() == Kind::Unavailable && (s.again() || s.status().is_none()))
}

/// Whether the write that failed with `e` may have been done: one
/// cancelled, timed out or cut off, or answered with a `5xx`, which a
/// store may send after it wrote.
pub(super) fn unanswered(e: &StoreError) -> bool {
    e.kind() == Kind::Unavailable && e.status().is_none_or(|code| code >= 500)
}

/// Renews `lease` when due during an upload. A renewal that failed is
/// tried again at the next look, until the marker is lost or the lease is
/// expiring: then the upload is cancelled, with that error.
pub(super) fn renew_during(
    lease: &mut Lease,
    remote: &Remote,
    cancel: &Cancel,
) -> Option<anyhow::Error> {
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
pub(super) fn file_sha256(path: &Path, cancel: &Cancel) -> Result<[u8; 32]> {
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
