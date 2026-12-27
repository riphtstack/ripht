//! Ownership and permission checks keeping [`ApplicationCache`](super::ApplicationCache)
//! private to the current OS user.
//!
//! Because cache hits trust `<root>/<sha256>` by directory name, a shared or
//! group-writable cache directory would let another local user pre-plant files
//! under a known bundle hash. These helpers enforce that both the cache root
//! and every cached entry are owned by the effective UID, not writable by group
//! or others, and unchanged between check and open.

use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt as StdMetadataExt;
use std::path::Path;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, MetadataExt};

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

/// Opens the directory at `path` as a capability handle, requiring it to be
/// private to this process's effective user, and returns the handle for the
/// caller to read from.
///
/// Trust is decided from an `lstat` of `path`, exactly as
/// [`require_trusted_entry`] decides it. Deciding trust from that `lstat` and
/// then reading the directory through a later, separate open of the same path
/// would let a directory planted between the two resolutions pass the check
/// and be read anyway. This function instead opens the directory once trust
/// is decided and compares the open's device and inode back against the
/// `lstat`, the same defense `tree_identity::scan::open_directory` uses
/// against a swapped directory, so the handle a caller reads from is
/// provably the handle that was checked.
///
/// Returns `Ok(None)` when nothing exists at `path`.
pub(super) fn open_trusted_entry(path: &Path) -> Result<Option<Dir>, ApplicationBundleError> {
    let before = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(ApplicationBundleError::io("inspect", path, source)),
    };

    if !before.is_dir() {
        return Err(ApplicationBundleError::CacheEntryNotDirectory {
            path: path.to_path_buf(),
        });
    }

    require_trusted_entry(path, &before)?;

    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| ApplicationBundleError::io("open", path, source))?;

    confirm_same_entity(path, &before, &directory)?;

    Ok(Some(directory))
}

/// Requires `directory` to be the same entity, by device and inode, that
/// `before` describes.
///
/// `before` comes from the `lstat` that decided trust; `directory` is the
/// handle opened afterward. A mismatch means the path was replaced between
/// the two, which is exactly the swap [`open_trusted_entry`] exists to catch.
fn confirm_same_entity(
    path: &Path,
    before: &Metadata,
    directory: &Dir,
) -> Result<(), ApplicationBundleError> {
    let opened = directory
        .dir_metadata()
        .map_err(|source| ApplicationBundleError::io("inspect", path, source))?;

    if opened.dev() != StdMetadataExt::dev(before) || opened.ino() != StdMetadataExt::ino(before) {
        return Err(ApplicationBundleError::CacheEntryChanged {
            path: path.to_path_buf(),
        });
    }

    Ok(())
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

    #[test]
    fn open_trusted_entry_returns_none_when_nothing_is_there() {
        let scratch = tempfile::tempdir().unwrap();
        let missing = scratch.path().join("absent");

        assert!(open_trusted_entry(&missing).unwrap().is_none());
    }

    #[test]
    fn open_trusted_entry_opens_the_directory_it_checked() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("bundle");

        fs::create_dir(&path).unwrap();

        let directory = open_trusted_entry(&path)
            .unwrap()
            .expect("directory exists");
        let opened = directory.dir_metadata().unwrap();
        let on_disk = fs::symlink_metadata(&path).unwrap();

        assert_eq!(opened.dev(), StdMetadataExt::dev(&on_disk));
        assert_eq!(opened.ino(), StdMetadataExt::ino(&on_disk));
    }

    /// Mirrors the mismatch a race would produce: the `lstat` that decided
    /// trust and the handle a caller reads from name two different
    /// directories. This is the exact comparison `open_trusted_entry` runs
    /// after opening.
    #[test]
    fn confirm_same_entity_rejects_a_directory_that_is_not_the_one_checked() {
        let checked = tempfile::tempdir().unwrap();
        let opened = tempfile::tempdir().unwrap();

        let before = fs::symlink_metadata(checked.path()).unwrap();
        let directory = Dir::open_ambient_dir(opened.path(), ambient_authority()).unwrap();

        let error = confirm_same_entity(checked.path(), &before, &directory).unwrap_err();

        assert!(matches!(
            error,
            ApplicationBundleError::CacheEntryChanged { .. }
        ));
    }

    #[test]
    fn confirm_same_entity_accepts_the_directory_it_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let before = fs::symlink_metadata(dir.path()).unwrap();
        let directory = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();

        confirm_same_entity(dir.path(), &before, &directory).unwrap();
    }
}
