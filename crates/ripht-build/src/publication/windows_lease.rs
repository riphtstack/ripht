//! Windows holds for the store's read path.
//!
//! A shared hold is a handle on the generation directory opened without
//! `FILE_SHARE_DELETE`, so Windows refuses to rename or delete the directory
//! while the handle is open. Leasing a build to run it is refused with
//! [`RuntimePublicationStoreError::UnsupportedPlatform`].

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;

use cap_fs_ext::DirExt;
use cap_std::fs::Dir;

use super::filesystem::{self, FilesystemKind};
use super::store::{BuildLease, BuildStoreError};
use super::{BuildId, RuntimePublicationStoreError, io_error};

#[derive(Clone, Copy)]
pub(super) enum LeaseCheck {
    Tree,
    Worker,
}

pub(super) fn acquire_from<E>(
    _root: &Path,
    _root_dir: &Dir,
    _read_generation: impl Fn(&Dir, &Path) -> Result<BuildId, BuildStoreError<E>>,
    _check: LeaseCheck,
    _observe: &mut dyn FnMut(()),
) -> Result<BuildLease, BuildStoreError<E>> {
    Err(RuntimePublicationStoreError::UnsupportedPlatform.into())
}

/// What [`lock_shared`] found.
pub(super) enum SharedLock {
    /// The directory cannot be renamed or deleted for as long as the file is held.
    Held(File),

    /// Another handle refuses to share the directory.
    Contended,

    /// The directory is gone.
    Vanished,
}

/// Holds `generations/<name>` for a read that must not race its removal.
pub(super) fn lock_shared(
    generations: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<SharedLock, RuntimePublicationStoreError> {
    match generations.open_dir_nofollow(name) {
        Ok(directory) => Ok(SharedLock::Held(directory.into_std_file())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SharedLock::Vanished),
        Err(error) if crate::windows_file::is_held(&error) => Ok(SharedLock::Contended),
        Err(source) => Err(io_error("open generation directory", path, source)),
    }
}

/// Refuses a network drive.
pub(super) fn require_local<E>(file: &File, path: &Path) -> Result<(), BuildStoreError<E>> {
    match filesystem::classify(file) {
        Ok(FilesystemKind::Local) => Ok(()),
        Ok(FilesystemKind::Network(filesystem)) => Err(BuildStoreError::NetworkFilesystem {
            path: path.to_path_buf(),
            filesystem,
        }),
        Err(source) => Err(io_error("inspect filesystem", path, source).into()),
    }
}

pub(super) fn is_not_found(error: &RuntimePublicationStoreError) -> bool {
    matches!(
        error,
        RuntimePublicationStoreError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound
    )
}
