//! The stub of a cold file whose bytes live in the object store,
//! `<project>.dlr` where the `.dlc` was: the object's size, the file's
//! head and its tail from the dictionary on, so the footer stays on the
//! local disk and opening a remote file costs no request. See "Object
//! storage" in docs/design.md.
//!
//! ```text
//! "DAVYSTUB"  version u32  size u64  tail_at u64  head [12]
//! tail_len u32  tail [tail_len]  checksum u64
//! ```
//!
//! Little-endian. The checksum is 64 bits of BLAKE3 of all before it. The
//! tail is the object's bytes from `tail_at` to its end, capped at the
//! largest dictionary, footer and trailer the format allows.

use super::{
    file::ColdFile,
    format::{HEAD, HEAD_LEN, MAX_DICT, MAX_FOOTER, TRAILER, TRAILER_LEN, check_head, checksum},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::Read,
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
};

const MAGIC: [u8; 8] = *b"DAVYSTUB";
const VERSION: u32 = 1;
/// The bytes before the tail.
const FIXED: usize = 8 + 4 + 8 + 8 + HEAD_LEN + 4;
/// The longest tail: the largest dictionary, footer and trailer.
const MAX_TAIL: u64 = MAX_DICT as u64 + MAX_FOOTER + TRAILER;
/// The longest stub.
const MAX_STUB: u64 = FIXED as u64 + MAX_TAIL + 8;

/// What a reader of a remote cold file needs before its first block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::logs::store) struct Stub {
    /// The size of the object, the cold file it holds.
    pub(in crate::logs::store) size: u64,
    /// Where the tail starts in the object.
    pub(in crate::logs::store) tail_at: u64,
    pub(in crate::logs::store) head: [u8; HEAD_LEN],
    pub(in crate::logs::store) tail: Vec<u8>,
}

impl Stub {
    /// The stub of the local cold file at `path`, whose footer is read and
    /// checked first.
    pub(in crate::logs::store) fn of(path: &Path) -> Result<Self> {
        let cold = ColdFile::open(path)?;
        let file = open(path)?;
        let size = file.metadata()?.len();
        let mut trailer = [0; TRAILER_LEN];
        file.read_exact_at(&mut trailer, size - TRAILER)?;
        let footer_len = u64::from(u32::from_le_bytes([
            trailer[12],
            trailer[13],
            trailer[14],
            trailer[15],
        ]));
        let footer_at = size - TRAILER - footer_len;
        let (dict_at, dict_len) = cold.footer.dict;
        let tail_at = if dict_len == 0 {
            footer_at
        } else {
            ensure!(
                dict_at + u64::from(dict_len) == footer_at,
                "the dictionary does not end where the footer starts"
            );
            dict_at
        };
        let mut head = [0; HEAD_LEN];
        file.read_exact_at(&mut head, 0)?;
        let mut tail = vec![0; usize::try_from(size - tail_at)?];
        file.read_exact_at(&mut tail, tail_at)?;
        let stub = Self {
            size,
            tail_at,
            head,
            tail,
        };
        ensure!(stub.sane(), "a cold file whose tail does not fit a stub");
        Ok(stub)
    }

    /// Whether the fields agree with each other and the format's caps: the
    /// tail holds at least the trailer and the footer the trailer gives.
    fn sane(&self) -> bool {
        let tail = self.tail.len() as u64;
        let footer = self
            .tail
            .len()
            .checked_sub(TRAILER_LEN)
            .and_then(|at| self.tail.get(at + 12..at + 16))
            .map(|b| u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        (TRAILER..=MAX_TAIL).contains(&tail)
            && footer.is_some_and(|f| tail >= TRAILER + f)
            && self.tail_at >= HEAD
            && self.tail_at.checked_add(tail) == Some(self.size)
            && check_head(&self.head).is_ok()
    }

    pub(in crate::logs::store) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(FIXED + self.tail.len() + 8);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.tail_at.to_le_bytes());
        out.extend_from_slice(&self.head);
        let tail_len = u32::try_from(self.tail.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&tail_len.to_le_bytes());
        out.extend_from_slice(&self.tail);
        out.extend_from_slice(&checksum(&out).to_le_bytes());
        out
    }

    /// Reads a stub, checked whole: its checksum, its version, and fields
    /// that agree with each other. Allocates at most the bytes given.
    pub(in crate::logs::store) fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() >= FIXED + 8, "a stub of {} bytes", bytes.len());
        let (body, sum) = bytes.split_at(bytes.len() - 8);
        ensure!(
            checksum(body).to_le_bytes() == sum,
            "the stub's checksum does not match"
        );
        ensure!(body[..8] == MAGIC, "not a stub");
        let u32_at =
            |at: usize| u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
        let u64_at = |at: usize| u64::from(u32_at(at)) | (u64::from(u32_at(at + 4)) << 32);
        let version = u32_at(8);
        ensure!(version == VERSION, "a stub of version {version}");
        let mut head = [0; HEAD_LEN];
        head.copy_from_slice(&body[28..28 + HEAD_LEN]);
        let tail_len = usize::try_from(u32_at(28 + HEAD_LEN))?;
        ensure!(
            body.len() - FIXED == tail_len,
            "a stub whose tail is {} bytes, it says {tail_len}",
            body.len() - FIXED
        );
        let stub = Self {
            size: u64_at(12),
            tail_at: u64_at(20),
            head,
            tail: body[FIXED..].to_vec(),
        };
        ensure!(stub.sane(), "a stub whose fields disagree");
        Ok(stub)
    }

    /// Reads the stub at `path`. Only a regular file is read, and no more
    /// than the largest stub.
    pub(in crate::logs::store) fn read(path: &Path) -> Result<Self> {
        let file = open(path)?;
        let len = file.metadata()?.len();
        ensure!(len <= MAX_STUB, "a stub of {len} bytes");
        let mut bytes = Vec::with_capacity(usize::try_from(len)?);
        file.take(MAX_STUB).read_to_end(&mut bytes)?;
        Self::decode(&bytes).with_context(|| format!("reading {}", path.display()))
    }

    /// The bytes of the object from `at` when the stub holds them all: the
    /// head or the tail.
    pub(in crate::logs::store) fn bytes(&self, at: u64, len: usize) -> Option<&[u8]> {
        let end = at.checked_add(len as u64)?;
        if end <= HEAD {
            return self
                .head
                .get(usize::try_from(at).ok()?..usize::try_from(end).ok()?);
        }
        let from = usize::try_from(at.checked_sub(self.tail_at)?).ok()?;
        self.tail.get(from..from.checked_add(len)?)
    }
}

/// Opens a regular file at `path` for reading, never through a symlink.
fn open(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    ensure!(file.metadata()?.is_file(), "not a regular file");
    Ok(file)
}

#[cfg(test)]
#[path = "cold_stub_tests.rs"]
mod tests;
