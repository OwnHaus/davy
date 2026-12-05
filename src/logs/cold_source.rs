//! Where a search reads a cold file from: the local disk, or the object
//! store by byte range behind its stub. See "Reads" under "Object storage"
//! in docs/design.md.

use super::{
    file::{ColdFile, Source},
    format::HEAD,
    layout,
    remote::{self, Remote},
    stub::{Stub, open_regular},
};
use crate::cold_store::{Kind, StoreError};
use anyhow::Result;
use std::{
    cell::RefCell,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// The most a remote file reads in one request: the block asked for and
/// those before it, which a scan reads next.
pub(in crate::logs::store) const WINDOW: u64 = 4 << 20;
/// A request that failed for a reason that may pass is sent once more when
/// at least this much of the budget is left.
const RETRY_LEFT: Duration = Duration::from_millis(250);

/// A cold file as a reader sees it.
pub(crate) enum Seg {
    Local(File),
    Remote(RemoteSource),
}

impl Source for Seg {
    fn size(&self) -> Result<u64> {
        match self {
            Self::Local(f) => f.size(),
            Self::Remote(r) => r.size(),
        }
    }

    fn read_at(&self, buf: &mut [u8], at: u64) -> Result<()> {
        match self {
            Self::Local(f) => f.read_at(buf, at),
            Self::Remote(r) => r.read_at(buf, at),
        }
    }

    fn forget(&self) {
        if let Self::Remote(r) = self {
            r.forget();
        }
    }
}

/// The store a remote file is read from, or why there is none.
pub(crate) type Store = Result<Arc<Remote>, String>;

/// A remote file: the head and the tail from its stub, its blocks by
/// range, each request within `deadline`.
pub(crate) struct RemoteSource {
    store: Store,
    key: String,
    stub: Stub,
    deadline: Instant,
    /// The last bytes fetched and where they start.
    window: RefCell<Option<(u64, Vec<u8>)>>,
}

impl RemoteSource {
    fn fetch(&self, at: u64, len: u64) -> Result<(), StoreError> {
        let remote = self
            .store
            .as_ref()
            .map_err(|why| StoreError::new(Kind::Unavailable, why.clone()))?;
        let end = at + len;
        let start = end.saturating_sub(WINDOW).max(HEAD).min(at);
        let mut again = true;
        loop {
            let got =
                remote
                    .client
                    .range(&self.key, start, end - start, self.stub.size, self.deadline);
            match got {
                Ok(bytes) => {
                    *self.window.borrow_mut() = Some((start, bytes));
                    return Ok(());
                }
                Err(e) if again && e.again() && self.left() >= RETRY_LEFT => again = false,
                Err(e) => return Err(e),
            }
        }
    }

    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Copies the bytes at `at` from the window, if it holds them all.
    fn windowed(&self, buf: &mut [u8], at: u64) -> bool {
        let window = self.window.borrow();
        let Some((start, bytes)) = window.as_ref() else {
            return false;
        };
        let Some(from) = at.checked_sub(*start).and_then(|f| usize::try_from(f).ok()) else {
            return false;
        };
        match from
            .checked_add(buf.len())
            .and_then(|end| bytes.get(from..end))
        {
            Some(b) => {
                buf.copy_from_slice(b);
                true
            }
            None => false,
        }
    }
}

impl Source for RemoteSource {
    fn size(&self) -> Result<u64> {
        Ok(self.stub.size)
    }

    fn read_at(&self, buf: &mut [u8], at: u64) -> Result<()> {
        if let Some(b) = self.stub.bytes(at, buf.len()) {
            buf.copy_from_slice(b);
            return Ok(());
        }
        if !self.windowed(buf, at) {
            self.fetch(at, buf.len() as u64)?;
            anyhow::ensure!(self.windowed(buf, at), "a read outside the object");
        }
        Ok(())
    }

    fn forget(&self) {
        self.window.borrow_mut().take();
    }
}

/// Opens the cold log file or stub at `path`, see [`open_with`].
pub(super) fn open(
    path: &mut PathBuf,
    at: (jiff::civil::Date, u32, u64),
    store: impl FnOnce() -> Store,
    deadline: Instant,
) -> Result<ColdFile<Seg>> {
    open_with(
        path,
        layout::Kind::Logs,
        at,
        store,
        deadline,
        ColdFile::read,
    )
}

/// Opens the cold file of `kind` or its stub at `path`, `project`'s in
/// segment `seq` of `day`, with `read`. A stub costs no request; its
/// blocks are fetched from `store`, each request ending by `deadline`. A
/// cold file that is gone was swapped for its stub since its directory
/// was listed: `path` becomes the stub, and the stub is opened.
pub(crate) fn open_with<F>(
    path: &mut PathBuf,
    kind: layout::Kind,
    (day, seq, project): (jiff::civil::Date, u32, u64),
    store: impl FnOnce() -> Store,
    deadline: Instant,
    read: impl FnOnce(Seg) -> Result<F>,
) -> Result<F> {
    if !layout::is_stub(kind, path) {
        match open_regular(path) {
            Ok(file) => return read(Seg::Local(file)),
            Err(e) if missing(&e) => path.set_extension(kind.stub()),
            Err(e) => return Err(e),
        };
    }
    let stub = Stub::read(path, kind)?;
    let store = store();
    let key = store
        .as_ref()
        .map(|r| r.object(day, seq, project))
        .unwrap_or_default();
    read(remote_source(stub, store, key, deadline))
}

/// Opens the object `key` of `store` behind `stub`: its footer from the
/// stub, each block by range, each request ending by `deadline`.
pub(super) fn remote(
    stub: Stub,
    store: Store,
    key: String,
    deadline: Instant,
) -> Result<ColdFile<Seg>> {
    ColdFile::read(remote_source(stub, store, key, deadline))
}

fn remote_source(stub: Stub, store: Store, key: String, deadline: Instant) -> Seg {
    Seg::Remote(RemoteSource {
        store,
        key,
        stub,
        deadline,
        window: RefCell::new(None),
    })
}

/// The store the cold files of `kind` under `root` are read from, or why
/// there is none.
pub(crate) fn store(root: &Path, kind: layout::Kind) -> Store {
    match remote::of(root, kind) {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(format!(
            "a cold file is in the object store, but {} names no store",
            layout::cold_root(root).join(remote::RECORD).display()
        )),
        Err(e) => Err(format!("{e:#}")),
    }
}

/// Whether `e` is a file that is not there.
pub(crate) fn missing(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

/// The kind of the store's failure behind `e`, if one is.
pub(in crate::logs::store) fn store_kind(e: &anyhow::Error) -> Option<Kind> {
    e.chain()
        .find_map(|c| c.downcast_ref::<StoreError>())
        .map(StoreError::kind)
}

#[cfg(test)]
#[path = "cold_source_tests.rs"]
mod tests;
