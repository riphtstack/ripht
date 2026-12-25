//! Windows leases: share modes on the generation directory as a reader-writer lock.
//!
//! A lease is a handle on `generations/<id>` opened for reading, sharing read
//! and write but not delete. A collection or a name removal opens the same
//! directory for `DELETE`, which Windows refuses with `ERROR_SHARING_VIOLATION`
//! while any lease is open, and while that open is held Windows refuses a new
//! lease the same way. A lease also keeps the directory from being renamed or
//! deleted. Another program's handle that reads the directory without sharing
//! delete, such as Explorer's, keeps it in use the same way.
//!
//! A handle opened only for attributes takes no part in share checks, so a
//! lease must open the directory for reading. Handles are not inheritable, so a
//! child process never holds a lease.
//!
//! # Acquisition
//!
//! 1. name the generation,
//! 2. open `generations/<id>` without following a reparse point; a sharing
//!    violation means a collector holds it, so the attempt is retried,
//! 3. name the generation again and require the same one,
//! 4. require that `generations/<id>` is still the held directory,
//! 5. require the tree to be frozen, or the worker to be a frozen file.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;
use std::thread;
use std::time::Duration;

use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt as _};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use crate::windows_file;

use super::filesystem::{self, FilesystemKind};
use super::reader::{self, classify_generation};
use super::store::{BuildLease, BuildState, BuildStoreError};
use super::{
    BuildId, GENERATIONS_DIRECTORY, RuntimePublicationStoreError, io_error, open_child_directory,
    unsafe_path,
};

const LEASE_ATTEMPTS: usize = 64;
const LEASE_BACKOFF: Duration = Duration::from_millis(5);

/// A Windows generation's worker, which is also its PHP binary.
pub(super) const WORKER_FILE: &str = "worker.exe";

#[derive(Clone, Copy)]
pub(super) enum LeaseCheck {
    Tree,
    Worker,
}

pub(super) fn acquire_build<E>(
    root: &Path,
    generation: &BuildId,
    check: LeaseCheck,
) -> Result<BuildLease, BuildStoreError<E>> {
    let Some(root_dir) = reader::open_root(root)? else {
        return Err(BuildStoreError::BuildMissing {
            build_id: generation.clone(),
        });
    };
    acquire_from(
        root,
        &root_dir,
        |_, _| Ok(generation.clone()),
        check,
        &mut |_| {},
    )
}

pub(super) fn acquire_from<E>(
    root: &Path,
    root_dir: &Dir,
    read_generation: impl Fn(&Dir, &Path) -> Result<BuildId, BuildStoreError<E>>,
    check: LeaseCheck,
    _observe: &mut dyn FnMut(()),
) -> Result<BuildLease, BuildStoreError<E>> {
    let generations_path = root.join(GENERATIONS_DIRECTORY);

    for _ in 0..LEASE_ATTEMPTS {
        let generation = read_generation(root_dir, root)?;
        let name = generation.as_str();
        let path = generations_path.join(name);
        let generations =
            match open_child_directory(root_dir, GENERATIONS_DIRECTORY.as_ref(), &generations_path)
            {
                Ok(generations) => generations,
                Err(error) if is_not_found(&error) => {
                    return Err(BuildStoreError::BuildMissing {
                        build_id: generation,
                    });
                }
                Err(error) => return Err(error.into()),
            };
        let hold = match lock_shared(&generations, name.as_ref(), &path)? {
            SharedLock::Held(hold) => hold,
            SharedLock::Contended => {
                thread::sleep(LEASE_BACKOFF);

                continue;
            }
            SharedLock::Vanished => {
                if read_generation(root_dir, root)? == generation {
                    return Err(BuildStoreError::BuildMissing {
                        build_id: generation,
                    });
                }

                continue;
            }
        };

        require_local(&hold, &path)?;

        if read_generation(root_dir, root)? != generation {
            continue;
        }

        if !holds_entry(&generations, name.as_ref(), &hold, &path)? {
            continue;
        }

        match check {
            LeaseCheck::Tree => match classify_generation(&generations, name.as_ref(), &path)? {
                Some(BuildState::Ready) => {}
                Some(state) => {
                    return Err(BuildStoreError::BuildNotReady {
                        build_id: generation,
                        state,
                    });
                }
                None => continue,
            },
            LeaseCheck::Worker => validate_worker(&generations, name.as_ref(), &path)?,
        }

        return Ok(BuildLease::new(hold, generation, path));
    }

    Err(BuildStoreError::LeaseContended)
}

/// Requires the worker to be a single-link, read-only regular file.
fn validate_worker(
    generations: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<(), RuntimePublicationStoreError> {
    let worker_path = path.join(WORKER_FILE);
    let worker = generations
        .symlink_metadata(Path::new(name).join(WORKER_FILE))
        .map_err(|error| io_error("inspect", &worker_path, error))?;

    if !worker.is_file()
        || worker.file_type().is_symlink()
        || worker.nlink() != 1
        || !worker.permissions().readonly()
    {
        return Err(unsafe_path(
            &worker_path,
            "worker must be a read-only executable file",
        ));
    }
    Ok(())
}

/// Whether `generations/<name>` is still the plain directory `hold` is open on.
fn holds_entry(
    generations: &Dir,
    name: &OsStr,
    hold: &File,
    path: &Path,
) -> Result<bool, RuntimePublicationStoreError> {
    let held = hold
        .metadata()
        .map_err(|source| io_error("inspect held generation directory", path, source))?;

    if !held.is_dir() || held.file_type().is_symlink() {
        return Ok(false);
    }

    match windows_file::names_opened(generations, name, hold) {
        Ok(names) => Ok(names),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error("inspect generation directory", path, source)),
    }
}

/// What [`lock_shared`] found.
pub(super) enum SharedLock {
    /// The directory cannot be renamed or deleted for as long as the file is held.
    Held(File),

    /// A collector holds the directory for deletion.
    Contended,

    /// The directory is gone.
    Vanished,
}

/// Holds `generations/<name>` for a lease, or for a read that must not race
/// its removal.
pub(super) fn lock_shared(
    generations: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<SharedLock, RuntimePublicationStoreError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .follow(FollowSymlinks::No)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);

    match generations.open_with(name, &options) {
        Ok(hold) => Ok(SharedLock::Held(hold.into_std())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SharedLock::Vanished),
        Err(error) if windows_file::is_held(&error) => Ok(SharedLock::Contended),
        Err(source) => Err(io_error("open generation directory", path, source)),
    }
}

/// What [`lock_exclusive`] found.
pub(super) enum ExclusiveLock {
    /// No lease can be taken for as long as the file is held.
    Held(File),

    /// A lease, or another program, holds the directory without sharing delete.
    InUse,

    /// The directory is gone.
    Vanished,
}

/// Opens `generations/<name>` for deletion, which Windows refuses while any
/// handle that does not share delete is open on it.
pub(super) fn lock_exclusive(
    generations: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<ExclusiveLock, RuntimePublicationStoreError> {
    let mut options = OpenOptions::new();
    options
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .follow(FollowSymlinks::No)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);

    match generations.open_with(name, &options) {
        Ok(lock) => Ok(ExclusiveLock::Held(lock.into_std())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ExclusiveLock::Vanished),
        Err(error) if windows_file::is_held(&error) => Ok(ExclusiveLock::InUse),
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

/// Whether Windows refused `error`'s operation because another handle holds the
/// file, such as a running executable's image.
pub(super) fn is_in_use(error: &RuntimePublicationStoreError) -> bool {
    matches!(
        error,
        RuntimePublicationStoreError::Io { source, .. } if windows_file::is_held(source)
    )
}
