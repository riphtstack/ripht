//! Stage directories, their sidecar locks, and the sweep of dead stages.
//!
//! A stage is `<root>/.stage-<name>` guarded by `<root>/.stage-<name>.lock`.
//! The lock file is created and locked before the directory exists and is
//! removed only after the directory is gone, so a live stage always has a lock
//! file. `flock` is per open file description, so the sweep cannot take the lock
//! of a live extractor, in this process or another.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::error::ApplicationBundleError;
use super::id::ApplicationBundleId;
use super::trust::require_trusted_root;

const STAGE_PREFIX: &str = ".stage-";
const LOCK_SUFFIX: &str = ".lock";
const STAGE_MODE: u32 = 0o755;
const ROOT_MODE: u32 = 0o700;
const LOCK_MODE: u32 = 0o600;
const CREATE_ATTEMPTS: usize = 16;

/// Names stages unique within the process; it moves with the process-facts row.
static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Creates `root` with mode `0700` when absent, requires it to be private to
/// the effective user, and proves it accepts new files.
pub(super) fn prepare_root(root: &Path) -> Result<(), ApplicationBundleError> {
    let root_error = |source: io::Error| ApplicationBundleError::CacheRoot {
        path: root.to_path_buf(),
        source,
    };

    DirBuilder::new()
        .recursive(true)
        .mode(ROOT_MODE)
        .create(root)
        .map_err(root_error)?;

    require_trusted_root(root)?;

    tempfile::Builder::new()
        .prefix(".probe-")
        .tempfile_in(root)
        .map(drop)
        .map_err(root_error)
}

/// A private extraction directory and the lock that marks it live.
pub(super) struct Stage {
    _lock: File,
    lock_path: PathBuf,
    path: PathBuf,
}

impl Stage {
    /// Creates a locked, empty stage directory under `root`.
    pub(super) fn create(root: &Path) -> Result<Self, ApplicationBundleError> {
        for _ in 0..CREATE_ATTEMPTS {
            let name = next_stage_name();
            let lock_path = root.join(format!("{name}{LOCK_SUFFIX}"));
            let path = root.join(&name);
            let lock = match open_new_lock(&lock_path) {
                Ok(lock) => lock,
                Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(ApplicationBundleError::io(
                        "create stage lock",
                        lock_path,
                        source,
                    ));
                }
            };

            if let Err(source) = lock.lock() {
                let _ = fs::remove_file(&lock_path);

                return Err(ApplicationBundleError::io("lock", lock_path, source));
            }

            // A sweep can take and unlink the lock between its creation and
            // the lock call above. This stage then has no lock file; start over.
            match is_same_file(&lock, &lock_path) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(source) => {
                    let _ = fs::remove_file(&lock_path);

                    return Err(ApplicationBundleError::io("inspect", lock_path, source));
                }
            }

            if let Err(source) = create_stage_directory(&path) {
                let _ = fs::remove_file(&lock_path);

                return Err(ApplicationBundleError::io(
                    "create stage directory",
                    path,
                    source,
                ));
            }

            return Ok(Self {
                _lock: lock,
                lock_path,
                path,
            });
        }

        Err(ApplicationBundleError::io(
            "create stage lock",
            root,
            io::Error::new(io::ErrorKind::AlreadyExists, "no unused stage name"),
        ))
    }

    /// The directory to extract into.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Drops the lock of a stage that was renamed into its final place.
    pub(super) fn release(self) {
        // The directory is already published. A lock file that cannot be
        // removed is removed by the next sweep.
        let _ = fs::remove_file(&self.lock_path);
    }

    /// Removes the stage directory and then its lock file.
    ///
    /// When the directory cannot be removed the lock file stays for the next
    /// sweep.
    pub(super) fn discard(self) -> io::Result<()> {
        remove_directory(&self.path)?;

        fs::remove_file(&self.lock_path)
    }
}

/// Removes every stage whose extractor is gone. Returns how many were removed.
///
/// A stage is dead when its lock file is absent, or present and free to take.
/// A stage whose lock is held by a live extractor is left alone.
pub(super) fn remove_orphans(root: &Path) -> Result<u64, ApplicationBundleError> {
    let read_error = |source| ApplicationBundleError::io("read", root, source);
    let mut bases = BTreeSet::new();

    for entry in fs::read_dir(root).map_err(read_error)? {
        let name = entry.map_err(read_error)?.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let base = name.strip_suffix(LOCK_SUFFIX).unwrap_or(name);

        if base.starts_with(STAGE_PREFIX) {
            bases.insert(base.to_owned());
        }
    }

    let mut removed = 0;

    for base in bases {
        let stage_path = root.join(&base);
        let lock_path = root.join(format!("{base}{LOCK_SUFFIX}"));
        let lock = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
        {
            Ok(lock) => Some(lock),
            Err(source) if source.kind() == io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(ApplicationBundleError::io(
                    "open stage lock",
                    lock_path,
                    source,
                ));
            }
        };

        if let Some(lock) = &lock {
            match lock.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(source)) => {
                    return Err(ApplicationBundleError::io("lock", lock_path, source));
                }
            }
        }

        remove_directory(&stage_path)
            .map_err(|source| ApplicationBundleError::io("remove stage", &stage_path, source))?;

        if lock.is_some() {
            match fs::remove_file(&lock_path) {
                Ok(()) => {}
                Err(source) if source.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(ApplicationBundleError::io(
                        "remove stage lock",
                        lock_path,
                        source,
                    ));
                }
            }
        }

        removed += 1;
    }

    Ok(removed)
}

/// Hashes every byte read through it.
pub(super) struct DigestReader<R> {
    inner: R,
    digest: Sha256,
}

impl<R> DigestReader<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            digest: Sha256::new(),
        }
    }

    /// The identity of every byte read so far.
    pub(super) fn finish(self) -> ApplicationBundleId {
        ApplicationBundleId::from_digest(format!("{:x}", self.digest.finalize()))
    }
}

impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;

        self.digest.update(&buffer[..read]);

        Ok(read)
    }
}

fn next_stage_name() -> String {
    let nanoseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let sequence = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);

    format!(
        "{STAGE_PREFIX}{}-{nanoseconds:x}-{sequence}",
        std::process::id()
    )
}

fn open_new_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(LOCK_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

fn is_same_file(held: &File, path: &Path) -> io::Result<bool> {
    let held = held.metadata()?;

    match fs::symlink_metadata(path) {
        Ok(current) => Ok(current.dev() == held.dev() && current.ino() == held.ino()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(source),
    }
}

fn create_stage_directory(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(STAGE_MODE).create(path)?;

    fs::set_permissions(path, fs::Permissions::from_mode(STAGE_MODE))
}

fn remove_directory(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
