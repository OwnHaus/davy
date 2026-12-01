//! Who owns a path and whether other users may read it, for the doctor's
//! checks of the data directory and of the files that hold secrets.

use std::path::Path;

#[cfg(unix)]
pub(super) fn current_user() -> u32 {
    nix::unistd::geteuid().as_raw()
}

#[cfg(not(unix))]
pub(super) fn current_user() -> u32 {
    0
}

/// The owner of `path`, when that is not `me`.
#[cfg(unix)]
pub(super) fn other_owner(path: &Path, me: u32) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    let owner = std::fs::metadata(path).ok()?.uid();
    (owner != me).then_some(owner)
}

#[cfg(not(unix))]
pub(super) fn other_owner(_path: &Path, _me: u32) -> Option<u32> {
    None
}

/// The permission bits that let other users in, when there are any.
#[cfg(unix)]
pub(super) fn open_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o777;
    (mode & 0o077 != 0).then_some(mode)
}

#[cfg(not(unix))]
pub(super) fn open_mode(_path: &Path) -> Option<u32> {
    None
}
