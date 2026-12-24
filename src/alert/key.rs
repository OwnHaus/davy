//! A PagerDuty integration key, a GitHub token or a Linear API key, read
//! from a file or from standard input so it never lands in a shell history
//! or a process list. No message names a character of it. See "Secrets"
//! in docs/design.md.

use super::{Kind, Secret};
use anyhow::{Context as _, Result};
use std::{fs::File, io::Read as _, path::Path};

/// The characters of an integration key, each a letter or a digit.
const LENGTH: usize = 32;
/// The fewest and the most characters of a tracker's token.
const TOKEN: std::ops::RangeInclusive<usize> = 20..=255;
/// The most bytes read, so a wrong path, such as a log, is not read whole.
const MAX_READ: u64 = 4096;

/// The key in the file at `path`, or on standard input for `-`, without
/// the white space around it or a byte order mark before it, with a
/// warning when the file is readable by every user. A file that is not a
/// regular one, such as a pipe, a device or a directory, is refused, and
/// opening it waits for no writer.
pub fn read(path: &Path) -> Result<(Secret, Option<String>)> {
    read_for(path, Kind::PagerDuty)
}

/// The credential of a channel of `kind` in the file at `path`, as
/// [`read`] reads it.
pub fn read_for(path: &Path, kind: Kind) -> Result<(Secret, Option<String>)> {
    let (mut bytes, source) = (Vec::new(), source(path));
    let context = || format!("could not read {source}");
    let mut warning = None;
    if path == Path::new("-") {
        std::io::stdin()
            .lock()
            .take(MAX_READ + 1)
            .read_to_end(&mut bytes)
            .with_context(context)?;
    } else {
        let file = open(path).with_context(context)?;
        let meta = file.metadata().with_context(context)?;
        anyhow::ensure!(
            meta.is_file(),
            "{}: it is not a regular file, and a key is read from one, or from standard input with --key-file -",
            context()
        );
        if open_to_all(&meta) {
            warning = Some(OPEN_TO_ALL.to_owned());
        }
        file.take(MAX_READ + 1)
            .read_to_end(&mut bytes)
            .with_context(context)?;
    }
    Ok((
        parse_for(&bytes, source, kind).map_err(anyhow::Error::msg)?,
        warning,
    ))
}

/// What `davy channel add` says of a key file every user can read.
pub const OPEN_TO_ALL: &str = "warning: every user of this machine can read this key file: \
     chmod 600 it, or pass the key on standard input with --key-file -";

/// Opens `path` for reading, so a pipe opens without waiting for a writer.
fn open(path: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, nix::libc::O_NONBLOCK);
    options.open(path)
}

/// Whether every user of the machine can read the file of `meta`.
#[cfg(unix)]
fn open_to_all(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o004 != 0
}

#[cfg(not(unix))]
fn open_to_all(_: &std::fs::Metadata) -> bool {
    false
}

fn source(path: &Path) -> &'static str {
    if path == Path::new("-") {
        "standard input"
    } else {
        "this file"
    }
}

/// The key in `bytes`, read from `source`, or why it is none. A byte order
/// mark before it, which some editors write, is not part of it.
pub fn parse(bytes: &[u8], source: &str) -> Result<Secret, String> {
    parse_for(bytes, source, Kind::PagerDuty)
}

/// The credential of a channel of `kind` in `bytes`, read from `source`,
/// or why it is none: an integration key for PagerDuty, a token for GitHub
/// and Linear.
pub fn parse_for(bytes: &[u8], source: &str, kind: Kind) -> Result<Secret, String> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if kind.tracker() {
        return token(bytes, source, kind);
    }
    let want = format!("a PagerDuty integration key has {LENGTH} characters");
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_READ {
        return Err(format!(
            "{want}, and {source} has more than {MAX_READ} bytes"
        ));
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(format!("{want}, and {source} is not text"));
    };
    let key = text.trim();
    let count = key.chars().count();
    if count != LENGTH {
        return Err(format!("{want}, and {source} has {count}"));
    }
    if !key.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!(
            "{want}, each a letter or a digit, and {source} has others"
        ));
    }
    Ok(Secret::load(key.to_owned()))
}

/// A GitHub token or a Linear API key in `bytes`: the characters both
/// make them of, so no byte can end a header or start another.
fn token(bytes: &[u8], source: &str, kind: Kind) -> Result<Secret, String> {
    let want = match kind {
        Kind::GitHub => "a GitHub token",
        _ => "a Linear API key",
    };
    let want = format!("{want} has {} to {} characters", TOKEN.start(), TOKEN.end());
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_READ {
        return Err(format!(
            "{want}, and {source} has more than {MAX_READ} bytes"
        ));
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(format!("{want}, and {source} is not text"));
    };
    let token = text.trim();
    let count = token.chars().count();
    if !TOKEN.contains(&count) {
        return Err(format!("{want}, and {source} has {count}"));
    }
    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return Err(format!(
            "{want}, each a letter, a digit, _ or -, and {source} has others"
        ));
    }
    Ok(Secret::load(token.to_owned()))
}
