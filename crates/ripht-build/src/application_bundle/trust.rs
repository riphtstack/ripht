//! Ownership and permission checks that decide whether a cache path is trusted.
//!
//! A cache hit is trusted by name, so anyone who can write into the cache root
//! can plant a directory under a bundle identity (the identity is the public
//! SHA-256 of the archive) and have its files served. The checks here keep the
//! root and every entry under it private to the effective user.

use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::error::ApplicationBundleError;

/// The group-write and other-write permission bits.
const GROUP_OTHER_WRITE: u32 = 0o022;

/// The permission bits, including setuid, setgid, and sticky, that errors report.
const MODE_MASK: u32 = 0o7777;

/// The user id this process acts as.
pub(super) fn effective_uid() -> u32 {
    // SAFETY: `geteuid` takes no arguments, reads no caller memory, and cannot
    // fail.
    unsafe { libc::geteuid() }
}

/// Whether a directory owned by `owner` with permission bits `mode` is private
/// to `effective_uid`: owned by that user and writable by neither group nor
/// others.
pub(super) fn is_trusted(owner: u32, mode: u32, effective_uid: u32) -> bool {
    owner == effective_uid && mode & GROUP_OTHER_WRITE == 0
}

/// Requires the directory `root` resolves to to be private to this process's
/// effective user.
pub(super) fn require_trusted_root(root: &Path) -> Result<(), ApplicationBundleError> {
    let metadata = fs::metadata(root).map_err(|source| ApplicationBundleError::CacheRoot {
        path: root.to_path_buf(),
        source,
    })?;
    let effective = effective_uid();

    if is_trusted(metadata.uid(), metadata.mode(), effective) {
        return Ok(());
    }

    Err(ApplicationBundleError::CacheRootUntrusted {
        path: root.to_path_buf(),
        owner: metadata.uid(),
        mode: metadata.mode() & MODE_MASK,
        effective_uid: effective,
    })
}

/// Requires a bundle directory, described by `metadata` from an `lstat` of
/// `path`, to be private to this process's effective user.
pub(super) fn require_trusted_entry(
    path: &Path,
    metadata: &Metadata,
) -> Result<(), ApplicationBundleError> {
    let effective = effective_uid();

    if is_trusted(metadata.uid(), metadata.mode(), effective) {
        return Ok(());
    }

    Err(ApplicationBundleError::CacheEntryUntrusted {
        path: path.to_path_buf(),
        owner: metadata.uid(),
        mode: metadata.mode() & MODE_MASK,
        effective_uid: effective,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 501;

    #[test]
    fn a_private_directory_of_the_effective_user_is_trusted() {
        assert!(is_trusted(ME, 0o040700, ME));
        assert!(is_trusted(ME, 0o040755, ME));
        assert!(is_trusted(ME, 0o040555, ME));
    }

    #[test]
    fn a_directory_of_another_user_is_not_trusted_whatever_its_mode() {
        assert!(!is_trusted(0, 0o040755, ME));
        assert!(!is_trusted(0, 0o040700, ME));
        assert!(!is_trusted(ME + 1, 0o040700, ME));
    }

    #[test]
    fn a_group_or_other_writable_directory_is_not_trusted() {
        assert!(!is_trusted(ME, 0o040775, ME));
        assert!(!is_trusted(ME, 0o040757, ME));
        assert!(!is_trusted(ME, 0o041777, ME));
        assert!(!is_trusted(ME, 0o040720, ME));
        assert!(!is_trusted(ME, 0o040702, ME));
    }

    #[test]
    fn group_and_other_read_and_execute_bits_are_allowed() {
        assert!(is_trusted(ME, 0o040755, ME));
        assert!(is_trusted(ME, 0o040750, ME));
        assert!(is_trusted(ME, 0o040705, ME));
    }
}
