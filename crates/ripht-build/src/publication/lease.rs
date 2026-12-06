//! Leases: a shared `flock` on the current generation's directory inode.
//!
//! The lock belongs to the open file description of a directory descriptor, so a
//! second open of the same directory conflicts with it even inside one process.
//! It follows the inode, so an in-place rename of the directory does not
//! release it, and no lease file exists to unlink.
//!
//! # Acquisition
//!
//! A generation can be retired between reading `current` and locking it, so each
//! attempt is:
//!
//! 1. read `current` as text and name the generation,
//! 2. open `generations/<id>` without following a symbolic link,
//! 3. `try_lock_shared`; `WouldBlock` means a collector holds the directory, so
//!    the attempt is abandoned and retried,
//! 4. read `current` again and require the same generation,
//! 5. require that `generations/<id>` still resolves to the locked inode,
//! 6. require the tree to be frozen.
//!
//! Steps 4 and 5 are what make the lease belong to the generation `current`
//! names: a generation that was selected away from, or retired, after step 1 fails
//! one of them and the attempt restarts.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use cap_std::fs::Dir;

use crate::directory_sync;
use crate::runtime_build::WORKER_FILE;

use super::filesystem::{self, FilesystemKind};
use super::reader::{self, classify_generation};
use super::store::{GenerationLease, RuntimeGenerationState, RuntimeStoreError};
use super::{
    CurrentPointer, GENERATIONS_DIRECTORY, RuntimeGenerationId, RuntimePublicationStoreError,
    io_error, open_child_directory, read_current_pointer, unsafe_path,
};

const LEASE_ATTEMPTS: usize = 64;
const LEASE_BACKOFF: Duration = Duration::from_millis(5);

#[derive(Clone, Copy)]
pub(super) enum LeaseCheck {
    Tree,
    Worker,
}

/// A point in [`acquire`] where a test can act between two steps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LeaseStep {
    /// The generation directory is open and not yet locked.
    Opened,

    /// The shared lock is held and `current` has not been read again.
    Locked,
}

/// Leases the generation `current` names under `root`.
pub(super) fn acquire_current<E>(root: &Path) -> Result<GenerationLease, RuntimeStoreError<E>> {
    acquire(root, &mut |_| {})
}

/// Like [`acquire_current`], calling `observe` at each [`LeaseStep`].
pub(super) fn acquire<E>(
    root: &Path,
    observe: &mut dyn FnMut(LeaseStep),
) -> Result<GenerationLease, RuntimeStoreError<E>> {
    let Some(root_dir) = reader::open_root(root)? else {
        return Err(RuntimeStoreError::NoCurrentGeneration);
    };
    acquire_from(
        root,
        &root_dir,
        read_current_generation,
        LeaseCheck::Tree,
        observe,
    )
}

pub(super) fn acquire_generation<E>(
    root: &Path,
    generation: &RuntimeGenerationId,
    check: LeaseCheck,
) -> Result<GenerationLease, RuntimeStoreError<E>> {
    let Some(root_dir) = reader::open_root(root)? else {
        return Err(RuntimeStoreError::GenerationMissing {
            generation: generation.clone(),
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
    read_generation: impl Fn(&Dir, &Path) -> Result<RuntimeGenerationId, RuntimeStoreError<E>>,
    check: LeaseCheck,
    observe: &mut dyn FnMut(LeaseStep),
) -> Result<GenerationLease, RuntimeStoreError<E>> {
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
                    return Err(RuntimeStoreError::GenerationMissing { generation });
                }
                Err(error) => return Err(error.into()),
            };
        let directory = match open_child_directory(&generations, name.as_ref(), &path) {
            Ok(directory) => directory,
            Err(error) if is_not_found(&error) => {
                if read_generation(root_dir, root)? == generation {
                    return Err(RuntimeStoreError::GenerationMissing { generation });
                }

                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let lock = directory_sync::readable_directory(&directory)
            .map_err(|source| io_error("open generation directory", &path, source))?;

        observe(LeaseStep::Opened);
        require_local(&lock, &path)?;

        match lock.try_lock_shared() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                thread::sleep(LEASE_BACKOFF);

                continue;
            }
            Err(fs::TryLockError::Error(source)) => {
                return Err(io_error("lock generation directory", &path, source).into());
            }
        }

        observe(LeaseStep::Locked);

        if read_generation(root_dir, root)? != generation {
            continue;
        }

        if !locks_entry(&generations, name.as_ref(), &lock, &path)? {
            continue;
        }

        match check {
            LeaseCheck::Tree => match classify_generation(&generations, name.as_ref(), &path)? {
                Some(RuntimeGenerationState::Ready) => {}
                Some(state) => {
                    return Err(RuntimeStoreError::GenerationNotReady { generation, state });
                }
                None => continue,
            },
            LeaseCheck::Worker => validate_worker(&directory, &path, &lock)?,
        }

        return Ok(GenerationLease::new(lock, generation, path));
    }

    Err(RuntimeStoreError::LeaseContended)
}

pub(super) fn adopt_worker<E>(
    root: &Path,
    id: &RuntimeGenerationId,
    descriptor: OwnedFd,
) -> Result<Option<GenerationLease>, RuntimeStoreError<E>> {
    let lock = File::from(descriptor);
    let Some(root_dir) = reader::open_root(root)? else {
        return Ok(None);
    };
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let Some(generations) =
        reader::open_optional_child(&root_dir, GENERATIONS_DIRECTORY, &generations_path)?
    else {
        return Ok(None);
    };
    let name = OsStr::new(id.as_str());
    let path = generations_path.join(name);
    if !locks_entry(&generations, name, &lock, &path)? {
        return Ok(None);
    }
    require_local(&lock, &path)?;
    match lock.try_lock_shared() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(source)) => {
            return Err(io_error("lock generation directory", &path, source).into());
        }
    }
    if !locks_entry(&generations, name, &lock, &path)? {
        return Ok(None);
    }
    let directory = Dir::from_std_file(
        lock.try_clone()
            .map_err(|source| io_error("open generation directory", &path, source))?,
    );
    validate_worker(&directory, &path, &lock)?;
    Ok(Some(GenerationLease::new(lock, id.clone(), path)))
}

pub(super) fn php_entry(lease: &GenerationLease) -> Result<PathBuf, RuntimePublicationStoreError> {
    let root = lease
        .path()
        .parent()
        .and_then(Path::parent)
        .expect("a lease belongs to a store generation");
    let directory = reader::open_root(root)?
        .ok_or_else(|| io_error("open", root, io::ErrorKind::NotFound.into()))?;
    let php_path = root.join("php");
    let php = link_directory(&directory, OsStr::new("php"), &php_path)?;
    let name = OsStr::new(lease.generation().as_str());
    let generation_path = php_path.join(name);
    let generation = link_directory(&php, name, &generation_path)?;
    let entry = generation_path.join("php");
    let target = Path::new("../..")
        .join(GENERATIONS_DIRECTORY)
        .join(name)
        .join(WORKER_FILE);

    let link = match generation.read_link_contents("php") {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match generation.symlink_contents(&target, "php") {
                Ok(()) => return Ok(entry),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(source) => return Err(io_error("create PHP link", &entry, source)),
            }
            generation.read_link_contents("php")
        }
        link => link,
    }
    .map_err(|source| io_error("read PHP link", &entry, source))?;
    if link != target {
        return Err(unsafe_path(&entry, "PHP link points to another executable"));
    }
    Ok(entry)
}

fn link_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<Dir, RuntimePublicationStoreError> {
    match open_child_directory(parent, name, path) {
        Ok(directory) => return Ok(directory),
        Err(error) if is_not_found(&error) => (),
        Err(error) => return Err(error),
    }
    match parent.create_dir(name) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(source) => return Err(io_error("create directory", path, source)),
    }
    open_child_directory(parent, name, path)
}

fn validate_worker(
    directory: &Dir,
    path: &Path,
    lock: &File,
) -> Result<(), RuntimePublicationStoreError> {
    use cap_std::fs::MetadataExt as _;

    let root = lock
        .metadata()
        .map_err(|error| io_error("inspect", path, error))?;
    if root.mode() & 0o222 != 0 {
        return Err(unsafe_path(path, "generation directory is writable"));
    }
    let worker_path = path.join(WORKER_FILE);
    let worker = directory
        .symlink_metadata(WORKER_FILE)
        .map_err(|error| io_error("inspect", &worker_path, error))?;
    if !worker.is_file()
        || worker.nlink() != 1
        || worker.mode() & 0o222 != 0
        || worker.mode() & 0o111 == 0
    {
        return Err(unsafe_path(
            &worker_path,
            "worker must be a read-only executable file",
        ));
    }
    Ok(())
}

/// What [`lock_shared`] found.
pub(super) enum SharedLock {
    /// The shared lock is held for as long as the file is.
    Held(File),

    /// A collector holds the directory exclusively.
    Contended,

    /// The directory is gone.
    Vanished,
}

/// Takes a shared lock on `generations/<name>` for a read that must not race a
/// collector's deletion.
pub(super) fn lock_shared(
    generations: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<SharedLock, RuntimePublicationStoreError> {
    let directory = match open_child_directory(generations, name, path) {
        Ok(directory) => directory,
        Err(error) if is_not_found(&error) => return Ok(SharedLock::Vanished),
        Err(error) => return Err(error),
    };
    let lock = directory_sync::readable_directory(&directory)
        .map_err(|source| io_error("open generation directory", path, source))?;

    match lock.try_lock_shared() {
        Ok(()) => Ok(SharedLock::Held(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(SharedLock::Contended),
        Err(fs::TryLockError::Error(source)) => {
            Err(io_error("lock generation directory", path, source))
        }
    }
}

/// Refuses a network filesystem.
pub(super) fn require_local<E>(file: &File, path: &Path) -> Result<(), RuntimeStoreError<E>> {
    match filesystem::classify(file) {
        Ok(FilesystemKind::Local) => Ok(()),
        Ok(FilesystemKind::Network(filesystem)) => Err(RuntimeStoreError::NetworkFilesystem {
            path: path.to_path_buf(),
            filesystem,
        }),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            Err(RuntimePublicationStoreError::UnsupportedPlatform.into())
        }
        Err(source) => Err(io_error("inspect filesystem", path, source).into()),
    }
}

pub(super) fn is_not_found(error: &RuntimePublicationStoreError) -> bool {
    matches!(
        error,
        RuntimePublicationStoreError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound
    )
}

fn read_current_generation<E>(
    root_dir: &Dir,
    root: &Path,
) -> Result<RuntimeGenerationId, RuntimeStoreError<E>> {
    match read_current_pointer(root_dir, root)? {
        CurrentPointer::Absent => Err(RuntimeStoreError::NoCurrentGeneration),
        CurrentPointer::Unusable(reason) => Err(RuntimeStoreError::CurrentUnusable { reason }),
        CurrentPointer::Names(generation) => Ok(generation),
    }
}

/// Whether `generations/<name>` is still the directory that `lock` holds.
fn locks_entry(
    generations: &Dir,
    name: &OsStr,
    lock: &File,
    path: &Path,
) -> Result<bool, RuntimePublicationStoreError> {
    let entry = match generations.symlink_metadata(name) {
        Ok(entry) => entry,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(io_error("inspect generation directory", path, source)),
    };
    let locked = lock
        .metadata()
        .map_err(|source| io_error("inspect locked generation directory", path, source))?;

    Ok(!entry.file_type().is_symlink() && entry.is_dir() && {
        use cap_std::fs::MetadataExt as _;

        entry.dev() == locked.dev() && entry.ino() == locked.ino()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_up_store(names: &[&str]) -> (tempfile::TempDir, Dir) {
        let directory = tempfile::tempdir().unwrap();

        for name in names {
            fs::create_dir_all(directory.path().join("generations").join(name)).unwrap();
        }

        let root = Dir::open_ambient_dir(directory.path(), cap_std::ambient_authority()).unwrap();

        (directory, root)
    }

    #[test]
    fn shared_locks_coexist_and_conflict_with_an_exclusive_try_lock() {
        let (directory, _) = set_up_store(&["a"]);
        let path = directory.path().join("generations/a");
        let first = File::open(&path).unwrap();
        let second = File::open(&path).unwrap();
        let third = File::open(&path).unwrap();

        first.try_lock_shared().unwrap();
        second.try_lock_shared().unwrap();
        assert!(matches!(
            third.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));

        drop((first, second));
        third.try_lock().unwrap();
    }

    #[test]
    fn a_lock_survives_an_in_place_rename() {
        let (directory, _) = set_up_store(&["a"]);
        let path = directory.path().join("generations/a");
        let renamed = directory.path().join("generations/.retired-a-0");
        let held = File::open(&path).unwrap();

        held.try_lock_shared().unwrap();
        fs::rename(&path, &renamed).unwrap();

        let reopened = File::open(&renamed).unwrap();

        assert_eq!(
            reopened.metadata().unwrap().ino(),
            held.metadata().unwrap().ino()
        );
        assert!(matches!(
            reopened.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
    }
}
