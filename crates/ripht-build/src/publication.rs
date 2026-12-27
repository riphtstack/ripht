//! Storing, naming, selecting, leasing, and garbage-collecting local PHP builds.
//!
//! Ripht keeps installed static PHP builds as immutable, read-only directories
//! under `<store>/generations/<sha256>/`. Most callers work through
//! [`BuildStore`], which sits on top of the low-level crash-safe publisher
//! ([`BuildPublicationStore`] / [`BuildPublisher`]) in this module.
//!
//! # Security updates and named builds
//!
//! Each installed PHP build can be given a human-readable [`BuildName`] (such
//! as `"8.5.14"` or a custom label) stored in `names.toml`, and one build can
//! be marked as the default in `selection.toml`. When a PHP security release
//! ships, install the patched build and select it by its full version number
//! (`"8.5.14"` rather than a branch like `"8.5"`, which resolves to whichever
//! patch on that branch is newest). Replacing an older build that shares the
//! same name with [`BuildStore::replace_name`] automatically moves the default
//! along with it.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use cap_fs_ext::MetadataExt as _;
#[cfg_attr(
    windows,
    allow(unused_imports, reason = "only the Unix directory open uses `DirExt`")
)]
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
#[cfg(unix)]
use cap_std::fs::MetadataExt as CapMetadataExt;
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt as _;
#[cfg(windows)]
use cap_std::fs::OpenOptionsExt as _;
use cap_std::fs::{Dir, Metadata as CapMetadata, OpenOptions as CapOpenOptions};
use serde::{Deserialize, Serialize};
use thiserror::Error;
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

pub use ripht_runtime_manifest::{BuildId, BuildIdError};
use ripht_runtime_manifest::{LicenseManifestError, RuntimeLicenseManifest};

use crate::{RuntimeBuildLock, RuntimeBuildLockError, directory_sync};

#[cfg(any(unix, windows))]
mod filesystem;
#[cfg(any(unix, windows))]
mod gc;
#[cfg(unix)]
mod lease;
#[cfg(windows)]
#[path = "publication/windows_lease.rs"]
mod lease;
#[cfg(any(unix, windows))]
mod named;
#[cfg(any(unix, windows))]
mod publishing;
#[cfg(any(unix, windows))]
mod reader;
mod store;
#[cfg(all(test, unix))]
mod tests;

#[cfg(windows)]
pub(crate) use store::IDENTITY_LIMITS;
pub use store::{
    BuildEntry, BuildLease, BuildName, BuildNameError, BuildSelection, BuildSelector,
    BuildSelectorError, BuildState, BuildStore, BuildStoreError, BuildStoreListing,
    BuildVerification, CurrentBuild, RuntimeGcKeepReason, RuntimeGcKept, RuntimeGcLeftover,
    RuntimeGcLeftoverOutcome, RuntimeGcOptions, RuntimeGcReport, RuntimeSelectDisposition,
    RuntimeSelectOutcome, RuntimeVerification,
};

const PUBLICATION_INTENT_SCHEMA_VERSION: u32 = 2;
const IMPLICIT_ACTIVATE_INTENT_SCHEMA_VERSION: u32 = 1;
const CURRENT_POINTER: &str = "current";
const GENERATIONS_DIRECTORY: &str = "generations";
const LOCK_FILE: &str = ".publication.lock";
const PUBLICATION_INTENT_BYTE_LIMIT: u64 = 64 * 1024;
const RUNTIME_TREE_DEPTH_LIMIT: usize = 128;
const RUNTIME_TREE_ENTRY_LIMIT: usize = 16_384;
const STAGING_DIRECTORY: &str = "staging";
const TRANSACTIONS_DIRECTORY: &str = "transactions";

/// Attempts for [`LockWait::Bounded`], matching the lease module's own
/// bounded-backoff attempt count.
const PUBLISHER_LOCK_ATTEMPTS: usize = 64;

/// Backoff for [`LockWait::Bounded`], matching the lease module's own backoff.
const PUBLISHER_LOCK_BACKOFF: Duration = Duration::from_millis(5);

#[derive(Debug)]
struct PublisherIdentity;

#[derive(Debug)]
struct PathSequence(AtomicU64);

impl PathSequence {
    fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }
}

/// Whether publishing a new PHP generation may replace an already-active `current`
/// pointer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeActivationMode {
    /// Set `current` only when no other generation is currently active.
    Initialize,

    /// Switch `current` to the newly published generation while keeping older
    /// immutable generations on disk.
    ReplaceCurrent,
}

/// Summary returned after publishing a PHP runtime generation into the store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimePublicationOutcome {
    /// Content-addressed [`BuildId`] of the published generation.
    pub build_id: BuildId,

    /// Generation that was active before this call, or `None` when no previous
    /// generation existed or when publishing without activation.
    pub previous: Option<BuildId>,

    /// Whether the generation directory was newly published or an existing
    /// identical generation was reused.
    pub disposition: RuntimePublicationDisposition,
}

/// Whether publication wrote a new generation directory or reused an identical
/// one already in the store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimePublicationDisposition {
    /// The staged tree was frozen and moved into `generations/<id>`.
    Published,

    /// An already frozen generation with the exact same [`BuildId`] was reused.
    Reused,
}

impl RuntimePublicationDisposition {
    /// Returns the stable `snake_case` label (`"published"` or `"reused"`)
    /// emitted by the `ripht` CLI.
    pub fn code(self) -> &'static str {
        match self {
            Self::Published => "published",
            Self::Reused => "reused",
        }
    }
}

/// Errors returned when a [`RuntimeBuildLock`] and `RuntimeLicenseManifest` do
/// not describe the same build tool and artifact set.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimePublicationInputsError {
    /// The build lock failed validation.
    #[error("invalid runtime build lock: {0}")]
    BuildLock(#[from] RuntimeBuildLockError),

    /// The license manifest failed validation.
    #[error("invalid runtime license manifest: {0}")]
    LicenseManifest(#[from] LicenseManifestError),

    /// The license manifest records a different `static-php-cli` pin than the build lock.
    #[error("runtime license manifest provider does not match the runtime build lock")]
    ProviderMismatch,

    /// An artifact in the build lock is missing from the license manifest.
    #[error("resolved artifact `{artifact}` has no runtime license entry")]
    MissingLicenseArtifact {
        /// Artifact missing its license entry.
        artifact: String,
    },

    /// The license manifest lists an artifact that is not in the build lock.
    #[error("runtime license entry `{artifact}` has no resolved artifact")]
    UnexpectedLicenseArtifact {
        /// Extra artifact name in the license manifest.
        artifact: String,
    },
}

/// Checks that `build_lock` and `license_manifest` record the same build-tool
/// pin and the exact same sorted set of artifact names.
///
/// Run this before validating the runtime profile and notice files on disk.
pub fn validate_runtime_publication_inputs(
    build_lock: &RuntimeBuildLock,
    license_manifest: &RuntimeLicenseManifest,
) -> Result<(), RuntimePublicationInputsError> {
    build_lock.validate()?;
    license_manifest.validate()?;

    if build_lock.provider() != license_manifest.provider() {
        return Err(RuntimePublicationInputsError::ProviderMismatch);
    }

    let mut resolved = build_lock
        .artifacts()
        .iter()
        .map(|artifact| artifact.name());
    let mut licensed = license_manifest
        .artifacts()
        .iter()
        .map(|artifact| artifact.artifact());
    let mut resolved_name = resolved.next();
    let mut licensed_name = licensed.next();

    loop {
        match (resolved_name, licensed_name) {
            (Some(left), Some(right)) if left == right => {
                resolved_name = resolved.next();
                licensed_name = licensed.next();
            }
            (Some(left), Some(right)) if left < right => {
                return Err(RuntimePublicationInputsError::MissingLicenseArtifact {
                    artifact: left.to_owned(),
                });
            }
            (Some(_), Some(right)) => {
                return Err(RuntimePublicationInputsError::UnexpectedLicenseArtifact {
                    artifact: right.to_owned(),
                });
            }
            (Some(left), None) => {
                return Err(RuntimePublicationInputsError::MissingLicenseArtifact {
                    artifact: left.to_owned(),
                });
            }
            (None, Some(right)) => {
                return Err(RuntimePublicationInputsError::UnexpectedLicenseArtifact {
                    artifact: right.to_owned(),
                });
            }
            (None, None) => return Ok(()),
        }
    }
}

/// Storage failures that do not originate in generation validation.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimePublicationStoreError {
    /// Another process holds the publication lock for this store.
    #[error("another runtime publisher holds the lock for {root}")]
    PublisherBusy {
        /// The generation store whose publication lock is held.
        root: PathBuf,
    },

    /// A different current generation exists and replacement was not authorized.
    #[error("runtime generation {current} is already current in {root}")]
    CurrentBuildExists {
        /// The generation store whose current pointer cannot be replaced.
        root: PathBuf,

        /// The already active generation.
        current: BuildId,
    },

    /// A managed path has a type or target that publication never creates.
    #[error("unsafe runtime publication path {path}: {reason}")]
    UnsafePath {
        /// The path that fails the publication layout contract.
        path: PathBuf,

        /// The violated path invariant.
        reason: String,
    },

    /// A transaction cannot be resumed without guessing at the intended state.
    #[error("runtime publication transaction {path} was retained: {reason}")]
    TransactionRetained {
        /// The retained transaction directory.
        path: PathBuf,

        /// The ambiguity or integrity failure that prevents recovery.
        reason: String,
    },

    /// Runtime generation switching needs relative symbolic links.
    #[error("runtime generation publication requires Unix symbolic-link support")]
    UnsupportedPlatform,

    /// A filesystem operation failed.
    #[error("failed to {operation} {path}: {source}")]
    Io {
        /// The filesystem operation that failed.
        operation: &'static str,

        /// The path supplied to the filesystem operation.
        path: PathBuf,

        /// The operating-system error.
        #[source]
        source: io::Error,
    },
}

impl RuntimePublicationStoreError {
    /// Every stable error code returned by this type.
    pub const ALL_CODES: &[&'static str] = &["store_busy", "store_failed"];

    /// The stable snake_case code `ripht` emits as `error.code`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::PublisherBusy { .. } => "store_busy",
            Self::CurrentBuildExists { .. }
            | Self::UnsafePath { .. }
            | Self::TransactionRetained { .. }
            | Self::UnsupportedPlatform
            | Self::Io { .. } => "store_failed",
        }
    }
}

/// A publication failure, preserving the caller's validation error type.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RuntimePublicationError<E> {
    /// Publication storage or recovery failed.
    #[error(transparent)]
    Store(#[from] RuntimePublicationStoreError),

    /// The caller-supplied validator rejected a stage or generation.
    #[error("runtime generation validation failed for {path}: {source}")]
    Validation {
        /// The runtime tree supplied to the validator.
        path: PathBuf,

        /// The caller's exact validation failure.
        source: E,
    },
}

/// Low-level handle for transactional publication into a runtime store.
///
/// Most callers should use [`BuildStore`] instead, which layers reading,
/// naming, leasing, and garbage collection on top of this type.
pub struct BuildPublicationStore {
    directory: Dir,
    root: PathBuf,
}

impl fmt::Debug for BuildPublicationStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BuildPublicationStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl BuildPublicationStore {
    /// Opens or creates a generation store without following a symlink at its root.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, RuntimePublicationStoreError> {
        let root = root.as_ref();

        match fs::symlink_metadata(root) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(unsafe_path(
                    root,
                    "store root must be a non-symlink directory",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(root)
                    .map_err(|source| io_error("create directory", root, source))?;
            }
            Err(source) => return Err(io_error("inspect", root, source)),
        }

        let directory = open_ambient_directory(root)?;
        let root = root
            .canonicalize()
            .map_err(|source| io_error("resolve", root, source))?;
        let metadata =
            fs::symlink_metadata(&root).map_err(|source| io_error("inspect", &root, source))?;

        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(unsafe_path(
                &root,
                "resolved store root must be a non-symlink directory",
            ));
        }

        let opened = directory
            .dir_metadata()
            .map_err(|source| io_error("inspect opened store root", &root, source))?;
        if !same_identity(&cap_snapshot(&opened), &std_snapshot(&metadata)) {
            return Err(unsafe_path(&root, "store root changed while resolving"));
        }

        #[cfg(windows)]
        if !crate::windows_file::path_names_opened(&root, &directory)
            .map_err(|source| io_error("inspect store root", &root, source))?
        {
            return Err(unsafe_path(&root, "store root changed while resolving"));
        }

        Ok(Self { directory, root })
    }

    /// Returns the resolved generation-store root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Acquires exclusive publication authority and recovers durable transactions.
    ///
    /// The validator must return the content identity of the complete runtime tree.
    /// Recovery compares that result with the transaction identity before activation.
    pub fn try_publisher<V, E>(
        &self,
        validator: V,
    ) -> Result<BuildPublisher<V>, RuntimePublicationError<E>>
    where
        V: FnMut(&Path) -> Result<BuildId, E>,
    {
        self.try_publisher_with(validator, Acquisition::Strict, LockWait::Immediate)
    }

    /// Acquires publication authority, optionally without validating `current`.
    ///
    /// [`Acquisition::Lenient`] skips the revalidation of the current generation
    /// after recovery, so a damaged `current` does not block the operations that
    /// repair or collect around it. `lock_wait` decides how long a contended
    /// publication lock is retried before reporting
    /// [`RuntimePublicationStoreError::PublisherBusy`]; see [`LockWait`].
    fn try_publisher_with<V, E>(
        &self,
        validator: V,
        acquisition: Acquisition,
        lock_wait: LockWait,
    ) -> Result<BuildPublisher<V>, RuntimePublicationError<E>>
    where
        V: FnMut(&Path) -> Result<BuildId, E>,
    {
        let (lock, lock_identity) = lock_publication(
            &self.root,
            &self.directory,
            lock_wait,
            PublicationAccess::Write,
        )?;
        ensure_managed_directory(&self.root, &self.directory, GENERATIONS_DIRECTORY)?;
        ensure_managed_directory(&self.root, &self.directory, STAGING_DIRECTORY)?;
        ensure_managed_directory(&self.root, &self.directory, TRANSACTIONS_DIRECTORY)?;

        let mut publisher = BuildPublisher {
            directory: self
                .directory
                .try_clone()
                .map_err(|source| io_error("clone publication root", &self.root, source))?,
            root: self.root.clone(),
            validator,
            _lock: lock,
            lock_identity,
            owner: Arc::new(PublisherIdentity),
            paths: PathSequence::new(),
            acquisition,
        };

        publisher.verify_lock_binding()?;
        publisher.recover()?;

        if acquisition == Acquisition::Strict {
            let _ = publisher.current_generation()?;
        }

        publisher.remove_orphan_stages()?;

        Ok(publisher)
    }
}

/// Exclusive publication lock handle for a [`BuildPublicationStore`].
///
/// While this value is alive, no other writer can publish or switch generations
/// in the same store. Use [`Self::create_stage`] to allocate a staging
/// directory and [`Self::publish`] or [`Self::publish_without_activation`] to
/// freeze and move it into `generations/`.
pub struct BuildPublisher<V> {
    directory: Dir,
    root: PathBuf,
    validator: V,
    _lock: File,
    lock_identity: FileSnapshot,
    owner: Arc<PublisherIdentity>,
    paths: PathSequence,
    acquisition: Acquisition,
}

/// How much of the current generation a publisher trusts at acquisition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Acquisition {
    /// Revalidate the current generation, and refuse a damaged one.
    Strict,

    /// Read the current pointer as text and never revalidate its generation.
    Lenient,
}

/// How long [`BuildPublicationStore::try_publisher_with`] waits for a
/// contended publication lock before reporting
/// [`RuntimePublicationStoreError::PublisherBusy`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LockWait {
    /// One non-blocking attempt.
    ///
    /// Garbage collection acquires the lock this way: a collection that
    /// blocked behind an install or a select, either of which can run for
    /// minutes while it copies a runtime tree, would hold up a caller that
    /// only wants to retire generations that are neither current nor leased.
    Immediate,

    /// Bounded backoff, mirroring the lease module's own retry: up to
    /// [`PUBLISHER_LOCK_ATTEMPTS`] attempts, [`PUBLISHER_LOCK_BACKOFF`] apart.
    ///
    /// Installation and selection acquire the lock this way, so two callers
    /// racing to publish or activate the same generation converge on one
    /// that does the work and one that reuses the result, instead of the
    /// loser failing at once with a busy store.
    Bounded,
}

#[derive(Clone, Copy)]
enum PublicationAccess {
    #[cfg(any(unix, windows))]
    Read,
    Write,
}

fn lock_publication(
    root: &Path,
    directory: &Dir,
    wait: LockWait,
    access: PublicationAccess,
) -> Result<(File, FileSnapshot), RuntimePublicationStoreError> {
    let path = root.join(LOCK_FILE);
    let (lock, original, created) = match access {
        #[cfg(any(unix, windows))]
        PublicationAccess::Read => {
            let (file, identity) =
                open_verified_file(directory, LOCK_FILE.as_ref(), &path, "publication lock")?;
            (file, identity, false)
        }
        PublicationAccess::Write => open_lock_file(root, directory)?,
    };

    if !acquire_publication_lock(&lock, wait, access)
        .map_err(|source| io_error("lock publication store", &path, source))?
    {
        return Err(RuntimePublicationStoreError::PublisherBusy {
            root: root.to_path_buf(),
        });
    }
    if created {
        lock.sync_all()
            .map_err(|source| io_error("sync publication lock", &path, source))?;
        sync_cap_directory(directory, root)?;
    }
    let identity = std_snapshot(
        &lock
            .metadata()
            .map_err(|source| io_error("inspect publication lock", &path, source))?,
    );
    if !same_identity(&original, &identity) {
        return Err(unsafe_path(&path, "publication lock changed while open"));
    }

    verify_opened_file(
        directory,
        LOCK_FILE.as_ref(),
        &path,
        &lock,
        &identity,
        "publication lock",
    )?;
    Ok((lock, identity))
}

/// Attempts the publication lock under `wait`, sleeping [`PUBLISHER_LOCK_BACKOFF`]
/// between attempts.
///
/// Returns `Ok(true)` once the lock is held and `Ok(false)` when every attempt
/// found it held by another publisher.
fn acquire_publication_lock(
    lock: &File,
    wait: LockWait,
    access: PublicationAccess,
) -> io::Result<bool> {
    let attempts = match wait {
        LockWait::Immediate => 1,
        LockWait::Bounded => PUBLISHER_LOCK_ATTEMPTS,
    };

    for attempt in 0..attempts {
        let result = match access {
            #[cfg(any(unix, windows))]
            PublicationAccess::Read => lock.try_lock_shared(),
            PublicationAccess::Write => lock.try_lock(),
        };
        match result {
            Ok(()) => return Ok(true),
            Err(fs::TryLockError::WouldBlock) if attempt + 1 < attempts => {
                thread::sleep(PUBLISHER_LOCK_BACKOFF);
            }
            Err(fs::TryLockError::WouldBlock) => return Ok(false),
            Err(fs::TryLockError::Error(source)) => return Err(source),
        }
    }

    Ok(false)
}

impl<V> fmt::Debug for BuildPublisher<V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BuildPublisher")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl<V> BuildPublisher<V> {
    /// Creates a uniquely owned staging directory on the store filesystem.
    pub fn create_stage(&self) -> Result<BuildStage, RuntimePublicationStoreError> {
        let staging = self.root.join(STAGING_DIRECTORY);
        let staging_directory =
            open_child_directory(&self.directory, STAGING_DIRECTORY.as_ref(), &staging)?;

        for _ in 0..128 {
            let sequence = self.paths.next();
            let name = format!(".stage-{}-{sequence}", std::process::id());
            let path = staging.join(&name);

            match staging_directory.create_dir(&name) {
                Ok(()) => {
                    sync_cap_directory(&staging_directory, &staging)?;
                    let directory = open_child_directory(&staging_directory, name.as_ref(), &path)?;

                    return Ok(BuildStage {
                        directory,
                        parent: staging_directory.try_clone().map_err(|source| {
                            io_error("clone staging directory", &staging, source)
                        })?,
                        name: name.into(),
                        path,
                        owner: Arc::clone(&self.owner),
                        owned: true,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => return Err(io_error("create staging directory", &path, source)),
            }
        }

        Err(unsafe_path(
            &staging,
            "could not allocate a unique staging directory",
        ))
    }
}

impl<V, E> BuildPublisher<V>
where
    V: FnMut(&Path) -> Result<BuildId, E>,
{
    /// Returns the current generation after revalidating its complete runtime tree.
    pub fn current(&mut self) -> Result<Option<BuildId>, RuntimePublicationError<E>> {
        self.current_generation()
    }

    /// Validates, durably publishes, and atomically activates a runtime stage.
    pub fn publish(
        &mut self,
        stage: BuildStage,
        mode: RuntimeActivationMode,
    ) -> Result<RuntimePublicationOutcome, RuntimePublicationError<E>> {
        self.publish_inner(stage, Some(mode))
    }

    /// Validates and durably publishes a runtime stage without touching `current`.
    ///
    /// The generation becomes an immutable, frozen entry that a later selection
    /// can activate. Publishing content that already exists as a valid generation
    /// reuses it. The current pointer is not read, so the outcome's `previous` is
    /// always `None`.
    pub fn publish_without_activation(
        &mut self,
        stage: BuildStage,
    ) -> Result<RuntimePublicationOutcome, RuntimePublicationError<E>> {
        self.publish_inner(stage, None)
    }

    fn publish_inner(
        &mut self,
        mut stage: BuildStage,
        mode: Option<RuntimeActivationMode>,
    ) -> Result<RuntimePublicationOutcome, RuntimePublicationError<E>> {
        self.verify_lock_binding()?;
        self.verify_stage_ownership(&stage)?;
        validate_tree_shape(stage.path())?;

        let generation = self.validate(stage.path())?;
        let previous = match mode {
            Some(_) => self.current_generation()?,
            None => None,
        };

        if let Some(current) = &previous
            && current != &generation
            && mode == Some(RuntimeActivationMode::Initialize)
        {
            return Err(RuntimePublicationStoreError::CurrentBuildExists {
                root: self.root.clone(),
                current: current.clone(),
            }
            .into());
        }

        if previous.as_ref() == Some(&generation) {
            return Ok(RuntimePublicationOutcome {
                build_id: generation,
                previous,
                disposition: RuntimePublicationDisposition::Reused,
            });
        }

        sync_tree(stage.path())?;

        let generation_path = self.generation_path(&generation);
        let generation_exists = path_exists(&generation_path)?;
        let disposition = if generation_exists {
            ensure_directory(
                &generation_path,
                "generation must be a non-symlink directory",
            )?;
            validate_tree_shape(&generation_path)?;
            validate_tree_frozen(&generation_path)?;

            let actual = self.validate(&generation_path)?;

            if actual != generation {
                return Err(unsafe_path(
                    &generation_path,
                    "generation directory content does not match its identity",
                )
                .into());
            }

            RuntimePublicationDisposition::Reused
        } else {
            RuntimePublicationDisposition::Published
        };

        if mode.is_none() && generation_exists {
            return Ok(RuntimePublicationOutcome {
                build_id: generation,
                previous,
                disposition,
            });
        }

        let mut transaction = self.begin_transaction()?;
        let intent = PublicationIntent {
            schema_version: PUBLICATION_INTENT_SCHEMA_VERSION,
            generation: generation.as_str().to_owned(),
            previous: previous.as_ref().map(|value| value.as_str().to_owned()),
            replace_current: mode == Some(RuntimeActivationMode::ReplaceCurrent),
            activate: Some(mode.is_some()),
        };

        let intent_binding = transaction.record(&intent)?;

        if generation_exists {
            drop(stage);
        } else {
            let transaction_stage = transaction.path().join("stage");
            stage.verify_binding()?;
            stage
                .parent
                .rename(&stage.name, &transaction.directory, "stage")
                .map_err(|source| {
                    io_error(
                        "move stage into publication transaction",
                        &transaction_stage,
                        source,
                    )
                })?;
            stage.disarm();
            sync_cap_directory(&transaction.directory, transaction.path())?;
            sync_cap_directory(
                &stage.parent,
                stage.path.parent().expect("managed stage has a parent"),
            )?;
        }

        transaction.retain();
        self.resume_transaction(&transaction, &intent, &intent_binding)?;

        Ok(RuntimePublicationOutcome {
            build_id: generation,
            previous,
            disposition,
        })
    }

    /// Activates an existing frozen generation without a stage.
    ///
    /// The outgoing `current` is read as text and never revalidated, so a damaged
    /// pointer is replaced rather than refused. The target is shape-checked,
    /// frozen-checked, and rehashed before a select-only transaction is recorded,
    /// and a crash after that point is finished by [`Self::recover`].
    fn select_existing(&mut self, generation: &BuildId) -> Result<Selection, SelectionFailure<E>> {
        self.verify_lock_binding()?;

        let generation_path = self.generation_path(generation);

        ensure_directory(
            &generation_path,
            "generation must be a non-symlink directory",
        )?;
        validate_tree_shape(&generation_path)?;
        validate_tree_frozen(&generation_path)?;

        let actual = self.validate(&generation_path)?;

        if &actual != generation {
            return Err(SelectionFailure::IdentityMismatch { actual });
        }

        let previous = read_current_pointer(&self.directory, &self.root)?;

        if previous.names(generation) {
            return Ok(Selection {
                previous,
                switched: false,
            });
        }

        let mut transaction = self.begin_transaction()?;
        let intent = PublicationIntent {
            schema_version: PUBLICATION_INTENT_SCHEMA_VERSION,
            generation: generation.as_str().to_owned(),
            previous: previous.generation().map(|value| value.as_str().to_owned()),
            replace_current: true,
            activate: Some(true),
        };
        let intent_binding = transaction.record(&intent)?;

        transaction.retain();
        self.resume_transaction(&transaction, &intent, &intent_binding)?;

        Ok(Selection {
            previous,
            switched: true,
        })
    }

    fn recover(&mut self) -> Result<(), RuntimePublicationError<E>> {
        self.verify_lock_binding()?;
        let transactions = self.root.join(TRANSACTIONS_DIRECTORY);
        let transactions_directory = open_child_directory(
            &self.directory,
            TRANSACTIONS_DIRECTORY.as_ref(),
            &transactions,
        )?;
        let names = read_directory_names(&transactions_directory, &transactions)?;

        for name in names {
            let path = transactions.join(&name);
            let directory = open_child_directory(&transactions_directory, &name, &path)?;
            let transaction = PublicationTransaction {
                directory,
                parent: transactions_directory.try_clone().map_err(|source| {
                    io_error("clone transactions directory", &transactions, source)
                })?,
                name,
                path,
                retained: true,
            };

            if transaction.is_unrecorded()? {
                transaction.remove("discard unrecorded publication transaction")?;

                continue;
            }

            let (intent, intent_binding) =
                match read_intent(&transaction.directory, transaction.path()) {
                    Ok(intent) => intent,
                    Err(error) => {
                        return Err(RuntimePublicationStoreError::TransactionRetained {
                            path: transaction.path.clone(),
                            reason: error.to_string(),
                        }
                        .into());
                    }
                };

            let generation = BuildId::parse(intent.generation.clone()).map_err(|error| {
                RuntimePublicationStoreError::TransactionRetained {
                    path: transaction.path.clone(),
                    reason: error.to_string(),
                }
            })?;
            let generation_path = self.generation_path(&generation);
            let stage_path = transaction.path.join("stage");

            if !path_exists(&generation_path)? && !path_exists(&stage_path)? {
                transaction.remove("discard incomplete publication transaction")?;

                continue;
            }

            self.resume_transaction(&transaction, &intent, &intent_binding)?;
        }

        Ok(())
    }

    fn resume_transaction(
        &mut self,
        transaction: &PublicationTransaction,
        intent: &PublicationIntent,
        intent_binding: &PublicationIntentBinding,
    ) -> Result<(), RuntimePublicationError<E>> {
        self.verify_lock_binding()?;
        transaction.verify_binding()?;
        intent_binding.verify(&transaction.directory)?;

        let generation = BuildId::parse(intent.generation.clone()).map_err(|error| {
            RuntimePublicationStoreError::TransactionRetained {
                path: transaction.path.clone(),
                reason: error.to_string(),
            }
        })?;
        let previous = intent
            .previous
            .as_ref()
            .map(|value| BuildId::parse(value.clone()))
            .transpose()
            .map_err(|error| RuntimePublicationStoreError::TransactionRetained {
                path: transaction.path.clone(),
                reason: error.to_string(),
            })?;

        if !intent.replace_current && previous.is_some() {
            return Err(RuntimePublicationStoreError::TransactionRetained {
                path: transaction.path.clone(),
                reason: "non-replacing transaction declares a previous generation".to_owned(),
            }
            .into());
        }

        if !intent.activates() && (previous.is_some() || intent.replace_current) {
            return Err(RuntimePublicationStoreError::TransactionRetained {
                path: transaction.path.clone(),
                reason: "non-activating transaction declares a current switch".to_owned(),
            }
            .into());
        }

        let generations = self.root.join(GENERATIONS_DIRECTORY);
        let generations_directory = open_child_directory(
            &self.directory,
            GENERATIONS_DIRECTORY.as_ref(),
            &generations,
        )?;
        let generation_path = self.generation_path(&generation);
        let stage = transaction.path.join("stage");

        if path_exists(&generation_path)? {
            ensure_directory(
                &generation_path,
                "generation must be a non-symlink directory",
            )?;
            freeze_child_tree(
                &generations_directory,
                generation.as_str().as_ref(),
                &generation_path,
            )?;
            validate_tree_shape(&generation_path)?;
            validate_tree_frozen(&generation_path)?;

            let actual = self.validate(&generation_path)?;

            if actual != generation {
                return Err(RuntimePublicationStoreError::TransactionRetained {
                    path: transaction.path.clone(),
                    reason: "published generation content does not match the transaction identity"
                        .to_owned(),
                }
                .into());
            }
        } else {
            ensure_directory(&stage, "transaction stage must be a non-symlink directory")?;
            validate_tree_shape(&stage)?;

            let actual = self.validate(&stage)?;

            if actual != generation {
                return Err(RuntimePublicationStoreError::TransactionRetained {
                    path: transaction.path.clone(),
                    reason: "transaction stage content does not match the transaction identity"
                        .to_owned(),
                }
                .into());
            }

            sync_tree(&stage)?;
            transaction
                .directory
                .rename("stage", &generations_directory, generation.as_str())
                .map_err(|source| {
                    io_error("publish runtime generation", &generation_path, source)
                })?;
            sync_cap_directory(&generations_directory, &generations)?;
            sync_cap_directory(&transaction.directory, transaction.path())?;

            freeze_child_tree(
                &generations_directory,
                generation.as_str().as_ref(),
                &generation_path,
            )?;
            validate_tree_shape(&generation_path)?;
            validate_tree_frozen(&generation_path)?;

            let actual = self.validate(&generation_path)?;

            if actual != generation {
                return Err(RuntimePublicationStoreError::TransactionRetained {
                    path: transaction.path.clone(),
                    reason: "frozen generation content does not match the transaction identity"
                        .to_owned(),
                }
                .into());
            }
        }

        intent_binding.verify(&transaction.directory)?;

        if intent.activates() {
            self.activate_generation(
                transaction,
                &generation,
                previous.as_ref(),
                intent.replace_current,
            )?;
        }

        intent_binding.verify(&transaction.directory)?;
        transaction.remove("finalize publication transaction")?;

        Ok(())
    }

    /// Points `current` at `generation` when the pointer is where the intent expects.
    ///
    /// A strict publisher observes `current` through full revalidation. A lenient
    /// publisher reads it as text, and it may then replace an unusable pointer
    /// when the intent replaces `current`.
    fn activate_generation(
        &mut self,
        transaction: &PublicationTransaction,
        generation: &BuildId,
        previous: Option<&BuildId>,
        replace_current: bool,
    ) -> Result<(), RuntimePublicationError<E>> {
        let observed = match self.acquisition {
            Acquisition::Strict => match self.current_generation()? {
                Some(current) => CurrentPointer::Names(current),
                None => CurrentPointer::Absent,
            },
            Acquisition::Lenient => read_current_pointer(&self.directory, &self.root)?,
        };
        let switch = match &observed {
            CurrentPointer::Names(current) if current == generation => return Ok(()),
            CurrentPointer::Names(current) => previous == Some(current),
            CurrentPointer::Absent => previous.is_none(),
            CurrentPointer::Unusable(_) => replace_current,
        };

        if !switch {
            return Err(RuntimePublicationStoreError::TransactionRetained {
                path: transaction.path.clone(),
                reason: format!(
                    "expected current generation {:?}, found {:?}",
                    previous.map(BuildId::as_str),
                    observed.generation().map(BuildId::as_str),
                ),
            }
            .into());
        }

        self.switch_current(transaction, generation)?;

        Ok(())
    }

    fn current_generation(&mut self) -> Result<Option<BuildId>, RuntimePublicationError<E>> {
        self.verify_lock_binding()?;
        let current = self.root.join(CURRENT_POINTER);

        let metadata = match self.directory.symlink_metadata(CURRENT_POINTER) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(io_error("inspect current pointer", &current, source).into()),
        };

        if !metadata.file_type().is_symlink() {
            return Err(unsafe_path(&current, "current pointer must be a symbolic link").into());
        }

        let pointer_identity = cap_snapshot(&metadata);
        let target = self
            .directory
            .read_link(CURRENT_POINTER)
            .map_err(|source| unsafe_path(&current, source.to_string()))?;
        let generation = parse_current_target(&current, &target)?;
        let generations_path = self.root.join(GENERATIONS_DIRECTORY);
        let generations = open_child_directory(
            &self.directory,
            GENERATIONS_DIRECTORY.as_ref(),
            &generations_path,
        )?;
        let generations_identity = directory_snapshot(&generations, &generations_path)?;
        let generation_path = self.generation_path(&generation);
        let generation_directory =
            open_child_directory(&generations, generation.as_str().as_ref(), &generation_path)?;
        let generation_identity = directory_snapshot(&generation_directory, &generation_path)?;

        let binding = CurrentGenerationBinding {
            generation: generation.clone(),
            generation_directory,
            generation_identity,
            generation_path: generation_path.clone(),
            generations,
            generations_identity,
            generations_path,
            pointer_identity,
            pointer_path: current,
            target,
        };

        binding.verify_forward(&self.directory)?;
        validate_bound_runtime_tree(&binding.generation_directory, &generation_path, true)?;
        binding.verify_reverse(&self.directory)?;

        let actual = self.validate(&generation_path)?;

        binding.verify_forward(&self.directory)?;
        validate_bound_runtime_tree(&binding.generation_directory, &generation_path, true)?;
        binding.verify_reverse(&self.directory)?;

        if actual != generation {
            return Err(unsafe_path(
                &generation_path,
                "current generation content does not match its identity",
            )
            .into());
        }

        Ok(Some(generation))
    }

    fn validate(&mut self, path: &Path) -> Result<BuildId, RuntimePublicationError<E>> {
        self.verify_root_binding()?;
        let result =
            (self.validator)(path).map_err(|source| RuntimePublicationError::Validation {
                path: path.to_path_buf(),
                source,
            })?;
        self.verify_root_binding()?;

        Ok(result)
    }

    fn switch_current(
        &self,
        transaction: &PublicationTransaction,
        generation: &BuildId,
    ) -> Result<(), RuntimePublicationStoreError> {
        transaction.verify_binding()?;

        let pending = transaction.path.join(CURRENT_POINTER);

        if cap_path_exists(&transaction.directory, CURRENT_POINTER.as_ref(), &pending)? {
            return Err(unsafe_path(
                &pending,
                "transaction current pointer must not already exist",
            ));
        }

        create_relative_pointer(
            &transaction.directory,
            CURRENT_POINTER.as_ref(),
            &pending,
            &Path::new(GENERATIONS_DIRECTORY).join(generation.as_str()),
        )?;
        sync_cap_directory(&transaction.directory, transaction.path())?;

        let current = self.root.join(CURRENT_POINTER);

        transaction
            .directory
            .rename(CURRENT_POINTER, &self.directory, CURRENT_POINTER)
            .map_err(|source| io_error("switch current generation", &current, source))?;
        sync_cap_directory(&self.directory, &self.root)
    }

    fn begin_transaction(&self) -> Result<PublicationTransaction, RuntimePublicationStoreError> {
        let transactions = self.root.join(TRANSACTIONS_DIRECTORY);
        let transactions_directory = open_child_directory(
            &self.directory,
            TRANSACTIONS_DIRECTORY.as_ref(),
            &transactions,
        )?;

        for _ in 0..128 {
            let sequence = self.paths.next();
            let name = format!(".txn-{}-{sequence}", std::process::id());
            let path = transactions.join(&name);

            match transactions_directory.create_dir(&name) {
                Ok(()) => {
                    sync_cap_directory(&transactions_directory, &transactions)?;
                    let directory =
                        open_child_directory(&transactions_directory, name.as_ref(), &path)?;

                    return Ok(PublicationTransaction {
                        directory,
                        parent: transactions_directory.try_clone().map_err(|source| {
                            io_error("clone transactions directory", &transactions, source)
                        })?,
                        name: name.into(),
                        path,
                        retained: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(io_error("create publication transaction", &path, source));
                }
            }
        }

        Err(unsafe_path(
            &transactions,
            "could not allocate a unique transaction directory",
        ))
    }

    fn generation_path(&self, generation: &BuildId) -> PathBuf {
        self.root
            .join(GENERATIONS_DIRECTORY)
            .join(generation.as_str())
    }

    fn verify_stage_ownership(
        &self,
        stage: &BuildStage,
    ) -> Result<(), RuntimePublicationStoreError> {
        let expected_parent = self.root.join(STAGING_DIRECTORY);

        if !Arc::ptr_eq(&stage.owner, &self.owner)
            || stage.path.parent() != Some(expected_parent.as_path())
            || !stage
                .path
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.starts_with(".stage-"))
        {
            return Err(unsafe_path(
                stage.path(),
                "stage was not created by this runtime generation store",
            ));
        }

        stage.verify_binding()
    }

    fn verify_lock_binding(&self) -> Result<(), RuntimePublicationStoreError> {
        self.verify_root_binding()?;
        verify_opened_file(
            &self.directory,
            LOCK_FILE.as_ref(),
            &self.root.join(LOCK_FILE),
            &self._lock,
            &self.lock_identity,
            "publication lock",
        )
    }

    fn verify_root_binding(&self) -> Result<(), RuntimePublicationStoreError> {
        let current = fs::symlink_metadata(&self.root)
            .map_err(|source| io_error("inspect publication root", &self.root, source))?;
        let opened = self
            .directory
            .dir_metadata()
            .map_err(|source| io_error("inspect opened publication root", &self.root, source))?;

        if current.file_type().is_symlink()
            || !current.is_dir()
            || !same_identity(&std_snapshot(&current), &cap_snapshot(&opened))
        {
            return Err(unsafe_path(
                &self.root,
                "publication root changed while in use",
            ));
        }

        #[cfg(windows)]
        if !crate::windows_file::path_names_opened(&self.root, &self.directory)
            .map_err(|source| io_error("inspect publication root", &self.root, source))?
        {
            return Err(unsafe_path(
                &self.root,
                "publication root changed while in use",
            ));
        }

        Ok(())
    }

    fn remove_orphan_stages(&self) -> Result<(), RuntimePublicationStoreError> {
        let staging = self.root.join(STAGING_DIRECTORY);
        let staging_directory =
            open_child_directory(&self.directory, STAGING_DIRECTORY.as_ref(), &staging)?;
        let names = read_directory_names(&staging_directory, &staging)?;

        for name in names {
            let path = staging.join(&name);
            let orphan = open_child_directory(&staging_directory, &name, &path)?;
            verify_opened_directory(
                &staging_directory,
                &name,
                &path,
                &orphan,
                "orphan runtime stage",
            )?;
            orphan
                .remove_open_dir_all()
                .map_err(|source| io_error("remove orphan runtime stage", &path, source))?;
        }

        sync_cap_directory(&staging_directory, &staging)
    }
}

/// A temporary staging directory inside `<store>/staging/` owned by a
/// [`BuildPublisher`].
///
/// Write the complete PHP runtime generation into [`Self::path`], then pass
/// this value to [`BuildPublisher::publish`] or
/// [`BuildPublisher::publish_without_activation`]. Dropping an unpublished
/// stage removes its directory automatically.
#[derive(Debug)]
pub struct BuildStage {
    directory: Dir,
    parent: Dir,
    name: OsString,
    path: PathBuf,
    owner: Arc<PublisherIdentity>,
    owned: bool,
}

impl BuildStage {
    /// Returns the directory where the caller writes the complete runtime tree.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.owned = false;
    }

    fn verify_binding(&self) -> Result<(), RuntimePublicationStoreError> {
        verify_opened_directory(
            &self.parent,
            &self.name,
            &self.path,
            &self.directory,
            "runtime generation stage",
        )
    }
}

impl Drop for BuildStage {
    fn drop(&mut self) {
        if self.owned
            && let Ok(directory) = self.directory.try_clone()
        {
            let _ = directory.remove_open_dir_all();
        }
    }
}

/// The durable record of one publication or selection.
///
/// Schema 2 carries `activate`, which is `false` for a publication that leaves
/// `current` untouched. A schema 1 intent has no `activate` field and is read as
/// activating, the only kind schema 1 expresses; the field must be absent in a
/// schema 1 intent and present in a schema 2 intent. Any other schema is refused
/// as a retained transaction.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublicationIntent {
    schema_version: u32,
    generation: String,
    previous: Option<String>,
    replace_current: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activate: Option<bool>,
}

impl PublicationIntent {
    fn activates(&self) -> bool {
        self.activate.unwrap_or(true)
    }
}

/// The `current` pointer read as text, without validating its generation.
enum CurrentPointer {
    Absent,
    Names(BuildId),
    Unusable(String),
}

impl CurrentPointer {
    fn generation(&self) -> Option<&BuildId> {
        match self {
            Self::Names(generation) => Some(generation),
            Self::Absent | Self::Unusable(_) => None,
        }
    }

    fn names(&self, generation: &BuildId) -> bool {
        self.generation() == Some(generation)
    }
}

/// Reads `current` as a symbolic link to `generations/<sha256>`.
///
/// A missing pointer is [`CurrentPointer::Absent`]; a pointer that is not such a
/// link is [`CurrentPointer::Unusable`]. The named generation is not opened.
fn read_current_pointer(
    root: &Dir,
    root_path: &Path,
) -> Result<CurrentPointer, RuntimePublicationStoreError> {
    let pointer = root_path.join(CURRENT_POINTER);
    let metadata = match root.symlink_metadata(CURRENT_POINTER) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(CurrentPointer::Absent),
        Err(source) => return Err(io_error("inspect current pointer", &pointer, source)),
    };

    if !metadata.file_type().is_symlink() {
        return Ok(CurrentPointer::Unusable(
            "current pointer must be a symbolic link".to_owned(),
        ));
    }

    let target = match read_current_link(root) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(CurrentPointer::Unusable(format!(
                "current pointer leaves the store: {error}"
            )));
        }
        Err(source) => return Err(io_error("read current pointer", &pointer, source)),
    };

    Ok(match parse_current_target(&pointer, &target) {
        Ok(generation) => CurrentPointer::Names(generation),
        Err(error) => CurrentPointer::Unusable(error.to_string()),
    })
}

/// Reads the `current` link, retrying while a switch is in flight.
///
/// On macOS, `readlink` on a link that another process is replacing by `rename`
/// returns `EINVAL` although the link never leaves the store. Measured: 32,740
/// `EINVAL` in about 33,000 switches. The error is transient, so a bounded
/// number of immediate retries settles it; a link that is not a link at all
/// still fails after the last attempt.
fn read_current_link(root: &Dir) -> io::Result<PathBuf> {
    const ATTEMPTS: u32 = 256;

    let mut attempt = 1;

    loop {
        match root.read_link(CURRENT_POINTER) {
            Err(error) if error.kind() == io::ErrorKind::InvalidInput && attempt < ATTEMPTS => {
                attempt += 1;
                std::thread::yield_now();
            }
            result => return result,
        }
    }
}

/// A generation activated by [`BuildPublisher::select_existing`].
struct Selection {
    previous: CurrentPointer,
    switched: bool,
}

/// Why a selection did not happen.
enum SelectionFailure<E> {
    Publication(RuntimePublicationError<E>),
    IdentityMismatch { actual: BuildId },
}

impl<E> From<RuntimePublicationStoreError> for SelectionFailure<E> {
    fn from(error: RuntimePublicationStoreError) -> Self {
        Self::Publication(error.into())
    }
}

impl<E> From<RuntimePublicationError<E>> for SelectionFailure<E> {
    fn from(error: RuntimePublicationError<E>) -> Self {
        Self::Publication(error)
    }
}

struct PublicationTransaction {
    directory: Dir,
    parent: Dir,
    name: OsString,
    path: PathBuf,
    retained: bool,
}

impl PublicationTransaction {
    fn path(&self) -> &Path {
        &self.path
    }

    fn record(
        &self,
        intent: &PublicationIntent,
    ) -> Result<PublicationIntentBinding, RuntimePublicationStoreError> {
        let path = self.path.join("intent.json");
        let contents = serde_json::to_vec_pretty(intent).map_err(|source| {
            RuntimePublicationStoreError::Io {
                operation: "serialize publication intent",
                path: path.clone(),
                source: io::Error::new(io::ErrorKind::InvalidData, source),
            }
        })?;

        let mut options = CapOpenOptions::new();
        options
            .create_new(true)
            .write(true)
            .follow(FollowSymlinks::No);
        let mut file = self
            .directory
            .open_with("intent.json", &options)
            .map(cap_std::fs::File::into_std)
            .map_err(|source| io_error("create publication intent", &path, source))?;

        file.write_all(&contents)
            .map_err(|source| io_error("write publication intent", &path, source))?;
        file.sync_all()
            .map_err(|source| io_error("sync publication intent", &path, source))?;
        let identity = verify_new_file(
            &self.directory,
            "intent.json".as_ref(),
            &path,
            &file,
            "publication intent",
        )?;
        sync_cap_directory(&self.directory, &self.path)?;

        Ok(PublicationIntentBinding {
            file,
            identity,
            path,
        })
    }

    fn retain(&mut self) {
        self.retained = true;
    }

    /// Whether the writer that created this directory died before recording
    /// anything: the directory is empty, or holds an empty `intent.json`.
    ///
    /// `begin_transaction` creates the directory, then `record` creates
    /// `intent.json` and writes it whole, and nothing else enters the directory
    /// until the intent is recorded. A directory in either state therefore
    /// never named a generation and has nothing to resume.
    fn is_unrecorded(&self) -> Result<bool, RuntimePublicationStoreError> {
        match read_directory_names(&self.directory, &self.path)?.as_slice() {
            [] => Ok(true),
            [name] if name == "intent.json" => Ok(open_verified_file(
                &self.directory,
                name,
                &self.path.join(name),
                "publication intent",
            )
            .is_ok_and(|(_, snapshot)| snapshot.length == 0)),
            _ => Ok(false),
        }
    }

    fn verify_binding(&self) -> Result<(), RuntimePublicationStoreError> {
        verify_opened_directory(
            &self.parent,
            &self.name,
            &self.path,
            &self.directory,
            "publication transaction",
        )
    }

    fn remove(&self, operation: &'static str) -> Result<(), RuntimePublicationStoreError> {
        self.verify_binding()?;
        self.directory
            .try_clone()
            .map_err(|source| io_error("clone publication transaction", &self.path, source))?
            .remove_open_dir_all()
            .map_err(|source| io_error(operation, &self.path, source))?;
        sync_cap_directory(
            &self.parent,
            self.path.parent().unwrap_or(self.path.as_path()),
        )
    }
}

impl Drop for PublicationTransaction {
    fn drop(&mut self) {
        if !self.retained
            && let Ok(directory) = self.directory.try_clone()
        {
            let _ = directory.remove_open_dir_all();
        }
    }
}

fn read_intent(
    directory: &Dir,
    path: &Path,
) -> Result<(PublicationIntent, PublicationIntentBinding), RuntimePublicationStoreError> {
    let intent_path = path.join("intent.json");
    let (mut file, identity) = open_verified_file(
        directory,
        "intent.json".as_ref(),
        &intent_path,
        "publication intent",
    )?;
    let mut contents = Vec::new();
    if identity.length > PUBLICATION_INTENT_BYTE_LIMIT {
        return Err(unsafe_path(
            &intent_path,
            "publication intent exceeds its byte limit",
        ));
    }
    Read::by_ref(&mut file)
        .take(PUBLICATION_INTENT_BYTE_LIMIT + 1)
        .read_to_end(&mut contents)
        .map_err(|source| io_error("read publication intent", &intent_path, source))?;
    if contents.len() as u64 > PUBLICATION_INTENT_BYTE_LIMIT {
        return Err(unsafe_path(
            &intent_path,
            "publication intent exceeds its byte limit",
        ));
    }
    verify_opened_file(
        directory,
        "intent.json".as_ref(),
        &intent_path,
        &file,
        &identity,
        "publication intent",
    )?;
    let intent = serde_json::from_slice::<PublicationIntent>(&contents).map_err(|source| {
        RuntimePublicationStoreError::Io {
            operation: "parse publication intent",
            path: intent_path.clone(),
            source: io::Error::new(io::ErrorKind::InvalidData, source),
        }
    })?;

    let schema_matches_fields = match intent.schema_version {
        IMPLICIT_ACTIVATE_INTENT_SCHEMA_VERSION => intent.activate.is_none(),
        PUBLICATION_INTENT_SCHEMA_VERSION => intent.activate.is_some(),
        _ => false,
    };

    if !schema_matches_fields {
        return Err(unsafe_path(path, "unsupported publication intent schema"));
    }

    Ok((
        intent,
        PublicationIntentBinding {
            file,
            identity,
            path: intent_path,
        },
    ))
}

struct PublicationIntentBinding {
    file: File,
    identity: FileSnapshot,
    path: PathBuf,
}

impl PublicationIntentBinding {
    fn verify(&self, directory: &Dir) -> Result<(), RuntimePublicationStoreError> {
        verify_opened_file(
            directory,
            "intent.json".as_ref(),
            &self.path,
            &self.file,
            &self.identity,
            "publication intent",
        )
    }
}

fn parse_current_target(
    pointer: &Path,
    target: &Path,
) -> Result<BuildId, RuntimePublicationStoreError> {
    let components = target.components().collect::<Vec<_>>();

    if components.len() != 2 || components[0] != Component::Normal(GENERATIONS_DIRECTORY.as_ref()) {
        return Err(unsafe_path(
            pointer,
            "current pointer must target generations/<sha256>",
        ));
    }

    let value = match components[1] {
        Component::Normal(value) => value.to_str(),
        _ => None,
    }
    .ok_or_else(|| unsafe_path(pointer, "current generation identity must be UTF-8"))?;

    BuildId::parse(value.to_owned()).map_err(|error| unsafe_path(pointer, error.to_string()))
}

struct CurrentGenerationBinding {
    generation: BuildId,
    generation_directory: Dir,
    generation_identity: FileSnapshot,
    generation_path: PathBuf,
    generations: Dir,
    generations_identity: FileSnapshot,
    generations_path: PathBuf,
    pointer_identity: FileSnapshot,
    pointer_path: PathBuf,
    target: PathBuf,
}

impl CurrentGenerationBinding {
    fn verify_forward(&self, root: &Dir) -> Result<(), RuntimePublicationStoreError> {
        self.verify_pointer(root)?;
        self.verify_generations(root)?;
        self.verify_generation()
    }

    fn verify_reverse(&self, root: &Dir) -> Result<(), RuntimePublicationStoreError> {
        self.verify_generation()?;
        self.verify_generations(root)?;
        self.verify_pointer(root)
    }

    fn verify_generation(&self) -> Result<(), RuntimePublicationStoreError> {
        verify_directory_snapshot(
            &self.generations,
            self.generation.as_str().as_ref(),
            &self.generation_path,
            &self.generation_directory,
            self.generation_identity,
            "current generation directory",
        )
    }

    fn verify_generations(&self, root: &Dir) -> Result<(), RuntimePublicationStoreError> {
        verify_directory_snapshot(
            root,
            GENERATIONS_DIRECTORY.as_ref(),
            &self.generations_path,
            &self.generations,
            self.generations_identity,
            "generations directory",
        )
    }

    fn verify_pointer(&self, root: &Dir) -> Result<(), RuntimePublicationStoreError> {
        let pointer = root
            .symlink_metadata(CURRENT_POINTER)
            .map_err(|source| io_error("reinspect current pointer", &self.pointer_path, source))?;
        let target = root
            .read_link(CURRENT_POINTER)
            .map_err(|source| io_error("reread current pointer", &self.pointer_path, source))?;

        if !pointer.file_type().is_symlink()
            || cap_snapshot(&pointer) != self.pointer_identity
            || target != self.target
        {
            return Err(unsafe_path(
                &self.pointer_path,
                "current pointer changed during validation",
            ));
        }

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileSnapshot {
    device: u64,
    inode: u64,
    length: u64,
    links: u64,
    mode: u32,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

#[cfg(unix)]
fn std_snapshot(metadata: &fs::Metadata) -> FileSnapshot {
    FileSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        mode: metadata.mode(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

#[cfg(unix)]
fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
    FileSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        mode: metadata.mode(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

/// std exposes no file id on Windows, so the identity fields stay zero and each
/// identity check compares the volume serial number and file id of two handles.
/// The attributes stand in for the mode.
#[cfg(windows)]
fn std_snapshot(metadata: &fs::Metadata) -> FileSnapshot {
    use std::os::windows::fs::MetadataExt as _;

    windows_snapshot(
        metadata.len(),
        metadata.file_attributes(),
        metadata.last_write_time(),
    )
}

#[cfg(windows)]
fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
    use cap_std::fs::MetadataExt as _;

    windows_snapshot(
        metadata.len(),
        metadata.file_attributes(),
        metadata.last_write_time(),
    )
}

#[cfg(windows)]
fn windows_snapshot(length: u64, attributes: u32, written: u64) -> FileSnapshot {
    FileSnapshot {
        device: 0,
        inode: 0,
        length,
        links: 0,
        mode: attributes,
        modified_seconds: written as i64,
        modified_nanoseconds: 0,
        changed_seconds: 0,
        changed_nanoseconds: 0,
    }
}

#[cfg(not(any(unix, windows)))]
fn std_snapshot(metadata: &fs::Metadata) -> FileSnapshot {
    FileSnapshot {
        device: 0,
        inode: 0,
        length: metadata.len(),
        links: 1,
        mode: 0,
        modified_seconds: 0,
        modified_nanoseconds: 0,
        changed_seconds: 0,
        changed_nanoseconds: 0,
    }
}

#[cfg(not(any(unix, windows)))]
fn cap_snapshot(metadata: &CapMetadata) -> FileSnapshot {
    FileSnapshot {
        device: 0,
        inode: 0,
        length: metadata.len(),
        links: 1,
        mode: 0,
        modified_seconds: 0,
        modified_nanoseconds: 0,
        changed_seconds: 0,
        changed_nanoseconds: 0,
    }
}

fn same_identity(left: &FileSnapshot, right: &FileSnapshot) -> bool {
    left.device == right.device && left.inode == right.inode
}

fn open_ambient_directory(path: &Path) -> Result<Dir, RuntimePublicationStoreError> {
    let before =
        fs::symlink_metadata(path).map_err(|source| io_error("inspect directory", path, source))?;

    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(unsafe_path(path, "directory must not be a symbolic link"));
    }

    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| io_error("open directory", path, source))?;
    let opened = directory
        .dir_metadata()
        .map_err(|source| io_error("inspect opened directory", path, source))?;
    let after =
        fs::symlink_metadata(path).map_err(|source| io_error("inspect directory", path, source))?;

    if after.file_type().is_symlink()
        || !after.is_dir()
        || !same_identity(&std_snapshot(&before), &cap_snapshot(&opened))
        || !same_identity(&cap_snapshot(&opened), &std_snapshot(&after))
    {
        return Err(unsafe_path(path, "directory changed while opening"));
    }

    #[cfg(windows)]
    if !crate::windows_file::path_names_opened(path, &directory)
        .map_err(|source| io_error("inspect directory", path, source))?
    {
        return Err(unsafe_path(path, "directory changed while opening"));
    }

    Ok(directory)
}

#[cfg(not(windows))]
fn open_child_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<Dir, RuntimePublicationStoreError> {
    let before = parent
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect directory", path, source))?;

    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(unsafe_path(path, "directory must not be a symbolic link"));
    }

    let directory = parent
        .open_dir_nofollow(name)
        .map_err(|source| io_error("open directory", path, source))?;
    verify_opened_directory(parent, name, path, &directory, "directory")?;

    Ok(directory)
}

/// Opens a child directory as the Unix version does, sharing delete access.
///
/// cap-std opens a directory without `FILE_SHARE_DELETE`, which would refuse the
/// rename of a stage and the removal of a transaction while the store holds it.
#[cfg(windows)]
fn open_child_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<Dir, RuntimePublicationStoreError> {
    let before = parent
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect directory", path, source))?;

    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(unsafe_path(path, "directory must not be a symbolic link"));
    }

    let mut options = CapOpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    let directory = parent
        .open_with(name, &options)
        .map(|file| Dir::from_std_file(file.into_std()))
        .map_err(|source| io_error("open directory", path, source))?;
    verify_opened_directory(parent, name, path, &directory, "directory")?;

    Ok(directory)
}

fn verify_opened_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    directory: &Dir,
    label: &str,
) -> Result<(), RuntimePublicationStoreError> {
    let opened = directory
        .dir_metadata()
        .map_err(|source| io_error("inspect opened directory", path, source))?;
    let current = parent
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect directory", path, source))?;

    if current.file_type().is_symlink()
        || !current.is_dir()
        || !same_identity(&cap_snapshot(&opened), &cap_snapshot(&current))
    {
        return Err(unsafe_path(path, format!("{label} changed while opening")));
    }

    #[cfg(windows)]
    if !crate::windows_file::names_opened(parent, name, directory)
        .map_err(|source| io_error("inspect directory", path, source))?
    {
        return Err(unsafe_path(path, format!("{label} changed while opening")));
    }

    Ok(())
}

fn directory_snapshot(
    directory: &Dir,
    path: &Path,
) -> Result<FileSnapshot, RuntimePublicationStoreError> {
    directory
        .dir_metadata()
        .map(|metadata| cap_snapshot(&metadata))
        .map_err(|source| io_error("inspect opened directory", path, source))
}

fn verify_directory_snapshot(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    directory: &Dir,
    expected: FileSnapshot,
    label: &str,
) -> Result<(), RuntimePublicationStoreError> {
    let opened = directory_snapshot(directory, path)?;
    let current = parent
        .symlink_metadata(name)
        .map_err(|source| io_error("reinspect directory", path, source))?;

    if current.file_type().is_symlink()
        || !current.is_dir()
        || opened != expected
        || cap_snapshot(&current) != expected
    {
        return Err(unsafe_path(
            path,
            format!("{label} changed during validation"),
        ));
    }

    #[cfg(windows)]
    if !crate::windows_file::names_opened(parent, name, directory)
        .map_err(|source| io_error("reinspect directory", path, source))?
    {
        return Err(unsafe_path(
            path,
            format!("{label} changed during validation"),
        ));
    }

    Ok(())
}

#[cfg(unix)]
fn open_verified_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    label: &str,
) -> Result<(File, FileSnapshot), RuntimePublicationStoreError> {
    let before = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect file", path, source))?;

    if before.file_type().is_symlink() || !before.is_file() || before.nlink() != 1 {
        return Err(unsafe_path(
            path,
            format!("{label} must be one non-symlink regular file"),
        ));
    }

    let mut options = CapOpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .custom_flags(libc::O_NONBLOCK);
    let file = directory
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(|source| io_error("open file", path, source))?;
    let identity = cap_snapshot(&before);

    verify_opened_file(directory, name, path, &file, &identity, label)?;

    Ok((file, identity))
}

#[cfg(windows)]
fn open_verified_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    label: &str,
) -> Result<(File, FileSnapshot), RuntimePublicationStoreError> {
    let before = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect file", path, source))?;

    if before.file_type().is_symlink() || !before.is_file() || before.nlink() != 1 {
        return Err(unsafe_path(
            path,
            format!("{label} must be one non-symlink regular file"),
        ));
    }

    let mut options = CapOpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = crate::windows_file::retry_while_held(|| directory.open_with(name, &options))
        .map(cap_std::fs::File::into_std)
        .map_err(|source| io_error("open file", path, source))?;
    let identity = cap_snapshot(&before);

    verify_opened_file(directory, name, path, &file, &identity, label)?;

    Ok((file, identity))
}

#[cfg(not(any(unix, windows)))]
fn open_verified_file(
    _directory: &Dir,
    _name: &OsStr,
    _path: &Path,
    _label: &str,
) -> Result<(File, FileSnapshot), RuntimePublicationStoreError> {
    Err(RuntimePublicationStoreError::UnsupportedPlatform)
}

fn verify_new_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    file: &File,
    label: &str,
) -> Result<FileSnapshot, RuntimePublicationStoreError> {
    let metadata = file
        .metadata()
        .map_err(|source| io_error("inspect opened file", path, source))?;
    let identity = std_snapshot(&metadata);

    verify_opened_file(directory, name, path, file, &identity, label)?;

    Ok(identity)
}

#[cfg(any(unix, windows))]
fn verify_opened_file(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    file: &File,
    expected: &FileSnapshot,
    label: &str,
) -> Result<(), RuntimePublicationStoreError> {
    let opened = file
        .metadata()
        .map_err(|source| io_error("inspect opened file", path, source))?;
    let current = directory
        .symlink_metadata(name)
        .map_err(|source| io_error("inspect file", path, source))?;

    if !opened.is_file()
        || current.file_type().is_symlink()
        || !current.is_file()
        || current.nlink() != 1
        || std_snapshot(&opened) != *expected
        || cap_snapshot(&current) != *expected
    {
        return Err(unsafe_path(path, format!("{label} changed while open")));
    }

    #[cfg(windows)]
    if !crate::windows_file::names_opened(directory, name, file)
        .map_err(|source| io_error("inspect file", path, source))?
    {
        return Err(unsafe_path(path, format!("{label} changed while open")));
    }

    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn verify_opened_file(
    _directory: &Dir,
    _name: &OsStr,
    _path: &Path,
    _file: &File,
    _expected: &FileSnapshot,
    _label: &str,
) -> Result<(), RuntimePublicationStoreError> {
    Err(RuntimePublicationStoreError::UnsupportedPlatform)
}

fn ensure_managed_directory(
    root: &Path,
    directory: &Dir,
    name: &str,
) -> Result<(), RuntimePublicationStoreError> {
    let path = root.join(name);

    match directory.symlink_metadata(name) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Err(
            unsafe_path(&path, "managed path must be a non-symlink directory"),
        ),
        Ok(_) => {
            let _ = open_child_directory(directory, name.as_ref(), &path)?;

            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            directory
                .create_dir(name)
                .map_err(|source| io_error("create directory", &path, source))?;
            sync_cap_directory(directory, root)
        }
        Err(source) => Err(io_error("inspect", &path, source)),
    }
}

fn ensure_directory(path: &Path, reason: &str) -> Result<(), RuntimePublicationStoreError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|source| io_error("inspect directory", path, source))?;

    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(unsafe_path(path, reason));
    }

    Ok(())
}

struct DirectoryObservation {
    identity: FileSnapshot,
    path: PathBuf,
    relative: PathBuf,
}

#[cfg(any(unix, windows))]
fn validate_bound_runtime_tree(
    root: &Dir,
    path: &Path,
    require_read_only: bool,
) -> Result<(), RuntimePublicationStoreError> {
    let root_identity = directory_snapshot(root, path)?;
    let mut pending = vec![(PathBuf::new(), path.to_path_buf(), 0, root_identity)];
    let mut observed = Vec::new();
    let mut entry_count = 0_usize;

    while let Some((relative, directory_path, depth, expected)) = pending.pop() {
        let directory = open_relative_directory(root, &relative, path)?;
        let current = directory_snapshot(&directory, &directory_path)?;

        if current != expected {
            return Err(unsafe_path(
                &directory_path,
                "runtime tree directory changed during traversal",
            ));
        }

        #[cfg(unix)]
        if require_read_only && current.mode & 0o222 != 0 {
            return Err(unsafe_path(
                &directory_path,
                "runtime generation must be read-only",
            ));
        }

        let entries = directory
            .entries()
            .map_err(|source| io_error("read runtime tree directory", &directory_path, source))?;

        for entry in entries {
            let name = entry
                .map_err(|source| {
                    io_error("read runtime tree directory entry", &directory_path, source)
                })?
                .file_name();
            let entry_path = directory_path.join(&name);

            entry_count = entry_count
                .checked_add(1)
                .ok_or_else(|| unsafe_path(path, "runtime tree entry count overflowed"))?;
            if entry_count > RUNTIME_TREE_ENTRY_LIMIT {
                return Err(unsafe_path(
                    path,
                    format!("runtime tree exceeds the {RUNTIME_TREE_ENTRY_LIMIT} entry limit"),
                ));
            }

            let metadata = directory
                .symlink_metadata(&name)
                .map_err(|source| io_error("inspect runtime tree entry", &entry_path, source))?;

            if metadata.file_type().is_symlink() {
                return Err(unsafe_path(
                    &entry_path,
                    "runtime tree must not contain symbolic links",
                ));
            }

            #[cfg(unix)]
            if require_read_only && metadata.mode() & 0o222 != 0 {
                return Err(unsafe_path(
                    &entry_path,
                    "runtime generation must be read-only",
                ));
            }

            if metadata.is_dir() {
                let child_depth = depth + 1;

                if child_depth > RUNTIME_TREE_DEPTH_LIMIT {
                    return Err(unsafe_path(
                        &entry_path,
                        format!(
                            "runtime tree exceeds the {RUNTIME_TREE_DEPTH_LIMIT} directory depth limit"
                        ),
                    ));
                }

                let child = open_child_directory(&directory, &name, &entry_path)?;
                let identity = directory_snapshot(&child, &entry_path)?;
                let child_relative = relative.join(&name);

                pending.push((child_relative, entry_path, child_depth, identity));
            } else if metadata.is_file() && metadata.nlink() == 1 {
                let (file, identity) =
                    open_verified_file(&directory, &name, &entry_path, "runtime tree file")?;

                #[cfg(unix)]
                if require_read_only
                    && file
                        .metadata()
                        .map_err(|source| {
                            io_error("inspect runtime tree file", &entry_path, source)
                        })?
                        .permissions()
                        .mode()
                        & 0o222
                        != 0
                {
                    return Err(unsafe_path(
                        &entry_path,
                        "runtime generation must be read-only",
                    ));
                }

                #[cfg(windows)]
                if require_read_only
                    && !file
                        .metadata()
                        .map_err(|source| {
                            io_error("inspect runtime tree file", &entry_path, source)
                        })?
                        .permissions()
                        .readonly()
                {
                    return Err(unsafe_path(
                        &entry_path,
                        "runtime generation must be read-only",
                    ));
                }

                verify_opened_file(
                    &directory,
                    &name,
                    &entry_path,
                    &file,
                    &identity,
                    "runtime tree file",
                )?;
            } else {
                return Err(unsafe_path(
                    &entry_path,
                    "runtime tree entries must be single-link regular files or directories",
                ));
            }
        }

        observed.push(DirectoryObservation {
            identity: expected,
            path: directory_path,
            relative,
        });
    }

    for observation in observed {
        let directory = open_relative_directory(root, &observation.relative, path)?;

        if directory_snapshot(&directory, &observation.path)? != observation.identity {
            return Err(unsafe_path(
                &observation.path,
                "runtime tree directory changed during traversal",
            ));
        }
    }

    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn validate_bound_runtime_tree(
    _root: &Dir,
    _path: &Path,
    _require_read_only: bool,
) -> Result<(), RuntimePublicationStoreError> {
    Err(RuntimePublicationStoreError::UnsupportedPlatform)
}

fn open_relative_directory(
    root: &Dir,
    relative: &Path,
    root_path: &Path,
) -> Result<Dir, RuntimePublicationStoreError> {
    let mut directory = root
        .try_clone()
        .map_err(|source| io_error("clone runtime tree root", root_path, source))?;
    let mut path = root_path.to_path_buf();

    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(unsafe_path(
                &path,
                "runtime tree path must contain only normal components",
            ));
        };

        path.push(name);
        directory = open_child_directory(&directory, name, &path)?;
    }

    Ok(directory)
}

fn validate_tree_shape(path: &Path) -> Result<(), RuntimePublicationStoreError> {
    let directory = open_ambient_directory(path)?;
    validate_bound_runtime_tree(&directory, path, false)?;

    directory_sync::validate_tree(path).map_err(|error| match error {
        directory_sync::DirectorySyncError::Unsafe { path, reason } => unsafe_path(&path, reason),
        directory_sync::DirectorySyncError::Io {
            operation,
            path,
            source,
        } => io_error(operation, &path, source),
    })
}

#[cfg(any(unix, windows))]
fn freeze_child_tree(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<(), RuntimePublicationStoreError> {
    let directory = open_child_directory(parent, name, path)?;
    validate_bound_runtime_tree(&directory, path, false)?;
    let mut entry_count = 0;

    freeze_directory(&directory, path, 0, &mut entry_count)
}

#[cfg(unix)]
fn freeze_directory(
    directory: &Dir,
    path: &Path,
    depth: usize,
    entry_count: &mut usize,
) -> Result<(), RuntimePublicationStoreError> {
    let names = read_directory_names(directory, path)?;

    for name in names {
        let entry_path = path.join(&name);
        *entry_count = entry_count
            .checked_add(1)
            .ok_or_else(|| unsafe_path(path, "runtime tree entry count overflowed"))?;

        if *entry_count > RUNTIME_TREE_ENTRY_LIMIT {
            return Err(unsafe_path(
                path,
                format!("runtime tree exceeds the {RUNTIME_TREE_ENTRY_LIMIT} entry limit"),
            ));
        }

        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error("inspect runtime tree entry", &entry_path, source))?;

        if metadata.file_type().is_symlink() {
            return Err(unsafe_path(
                &entry_path,
                "runtime tree must not contain symbolic links",
            ));
        }

        if metadata.is_dir() {
            let child_depth = depth + 1;

            if child_depth > RUNTIME_TREE_DEPTH_LIMIT {
                return Err(unsafe_path(
                    &entry_path,
                    format!(
                        "runtime tree exceeds the {RUNTIME_TREE_DEPTH_LIMIT} directory depth limit"
                    ),
                ));
            }

            let child = open_child_directory(directory, &name, &entry_path)?;
            freeze_directory(&child, &entry_path, child_depth, entry_count)?;
        } else if metadata.is_file() && metadata.nlink() == 1 {
            let (file, identity) =
                open_verified_file(directory, &name, &entry_path, "runtime tree file")?;
            let mode = file
                .metadata()
                .map_err(|source| io_error("inspect runtime tree file", &entry_path, source))?
                .permissions()
                .mode();
            file.set_permissions(fs::Permissions::from_mode(mode & !0o222))
                .map_err(|source| io_error("freeze runtime tree file", &entry_path, source))?;
            file.sync_all()
                .map_err(|source| io_error("sync runtime tree file", &entry_path, source))?;

            let frozen = file.metadata().map_err(|source| {
                io_error("inspect frozen runtime tree file", &entry_path, source)
            })?;
            let current = directory.symlink_metadata(&name).map_err(|source| {
                io_error("inspect frozen runtime tree file", &entry_path, source)
            })?;

            if !same_identity(&identity, &std_snapshot(&frozen))
                || !same_identity(&identity, &cap_snapshot(&current))
                || frozen.permissions().mode() & 0o222 != 0
            {
                return Err(unsafe_path(
                    &entry_path,
                    "runtime tree file changed while freezing",
                ));
            }
        } else {
            return Err(unsafe_path(
                &entry_path,
                "runtime tree entries must be single-link regular files or directories",
            ));
        }
    }

    let file = directory_sync::readable_directory(directory)
        .map_err(|source| io_error("open runtime tree directory", path, source))?;
    let mode = file
        .metadata()
        .map_err(|source| io_error("inspect runtime tree directory", path, source))?
        .permissions()
        .mode();
    file.set_permissions(fs::Permissions::from_mode(mode & !0o222))
        .map_err(|source| io_error("freeze runtime tree directory", path, source))?;
    file.sync_all()
        .map_err(|source| io_error("sync runtime tree directory", path, source))
}

/// Freezes every file under `directory` by setting `FILE_ATTRIBUTE_READONLY`.
/// Windows directories carry no frozen state.
#[cfg(windows)]
fn freeze_directory(
    directory: &Dir,
    path: &Path,
    depth: usize,
    entry_count: &mut usize,
) -> Result<(), RuntimePublicationStoreError> {
    let names = read_directory_names(directory, path)?;

    for name in names {
        let entry_path = path.join(&name);
        *entry_count = entry_count
            .checked_add(1)
            .ok_or_else(|| unsafe_path(path, "runtime tree entry count overflowed"))?;

        if *entry_count > RUNTIME_TREE_ENTRY_LIMIT {
            return Err(unsafe_path(
                path,
                format!("runtime tree exceeds the {RUNTIME_TREE_ENTRY_LIMIT} entry limit"),
            ));
        }

        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error("inspect runtime tree entry", &entry_path, source))?;

        if metadata.file_type().is_symlink() {
            return Err(unsafe_path(
                &entry_path,
                "runtime tree must not contain symbolic links",
            ));
        }

        if metadata.is_dir() {
            let child_depth = depth + 1;

            if child_depth > RUNTIME_TREE_DEPTH_LIMIT {
                return Err(unsafe_path(
                    &entry_path,
                    format!(
                        "runtime tree exceeds the {RUNTIME_TREE_DEPTH_LIMIT} directory depth limit"
                    ),
                ));
            }

            let child = open_child_directory(directory, &name, &entry_path)?;
            freeze_directory(&child, &entry_path, child_depth, entry_count)?;
        } else if metadata.is_file() && metadata.nlink() == 1 {
            if metadata.permissions().readonly() {
                continue;
            }

            let mut options = CapOpenOptions::new();
            options.read(true).write(true).follow(FollowSymlinks::No);
            let file =
                crate::windows_file::retry_while_held(|| directory.open_with(&name, &options))
                    .map(cap_std::fs::File::into_std)
                    .map_err(|source| io_error("open runtime tree file", &entry_path, source))?;
            let opened = file
                .metadata()
                .map_err(|source| io_error("inspect runtime tree file", &entry_path, source))?;

            if !crate::windows_file::names_opened(directory, &name, &file)
                .map_err(|source| io_error("inspect runtime tree file", &entry_path, source))?
            {
                return Err(unsafe_path(
                    &entry_path,
                    "runtime tree file changed while freezing",
                ));
            }

            let mut permissions = opened.permissions();
            permissions.set_readonly(true);
            file.set_permissions(permissions)
                .map_err(|source| io_error("freeze runtime tree file", &entry_path, source))?;
            file.sync_all()
                .map_err(|source| io_error("sync runtime tree file", &entry_path, source))?;

            let frozen = file.metadata().map_err(|source| {
                io_error("inspect frozen runtime tree file", &entry_path, source)
            })?;

            if !frozen.permissions().readonly() {
                return Err(unsafe_path(
                    &entry_path,
                    "runtime tree file changed while freezing",
                ));
            }

            verify_opened_file(
                directory,
                &name,
                &entry_path,
                &file,
                &std_snapshot(&frozen),
                "runtime tree file",
            )?;
        } else {
            return Err(unsafe_path(
                &entry_path,
                "runtime tree entries must be single-link regular files or directories",
            ));
        }
    }

    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn freeze_child_tree(
    _parent: &Dir,
    _name: &OsStr,
    _path: &Path,
) -> Result<(), RuntimePublicationStoreError> {
    Err(RuntimePublicationStoreError::UnsupportedPlatform)
}

#[cfg(any(unix, windows))]
fn validate_tree_frozen(path: &Path) -> Result<(), RuntimePublicationStoreError> {
    let directory = open_ambient_directory(path)?;
    validate_bound_runtime_tree(&directory, path, true)?;

    directory_sync::validate_read_only_tree(path).map_err(|error| match error {
        directory_sync::DirectorySyncError::Unsafe { path, reason } => unsafe_path(&path, reason),
        directory_sync::DirectorySyncError::Io {
            operation,
            path,
            source,
        } => io_error(operation, &path, source),
    })
}

#[cfg(not(any(unix, windows)))]
fn validate_tree_frozen(_path: &Path) -> Result<(), RuntimePublicationStoreError> {
    Err(RuntimePublicationStoreError::UnsupportedPlatform)
}

fn sync_tree(path: &Path) -> Result<(), RuntimePublicationStoreError> {
    let directory = open_ambient_directory(path)?;
    validate_bound_runtime_tree(&directory, path, false)?;

    directory_sync::sync_tree(path).map_err(|error| match error {
        directory_sync::DirectorySyncError::Unsafe { path, reason } => unsafe_path(&path, reason),
        directory_sync::DirectorySyncError::Io {
            operation,
            path,
            source,
        } => io_error(operation, &path, source),
    })
}

#[cfg(any(unix, windows))]
fn open_lock_file(
    root: &Path,
    directory: &Dir,
) -> Result<(File, FileSnapshot, bool), RuntimePublicationStoreError> {
    let path = root.join(LOCK_FILE);
    let mut create = CapOpenOptions::new();
    create
        .read(true)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);

    match directory.open_with(LOCK_FILE, &create) {
        Ok(file) => {
            let file = file.into_std();
            let identity = std_snapshot(
                &file
                    .metadata()
                    .map_err(|source| io_error("inspect publication lock", &path, source))?,
            );
            Ok((file, identity, true))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let before = directory
                .symlink_metadata(LOCK_FILE)
                .map_err(|source| io_error("inspect publication lock", &path, source))?;

            if before.file_type().is_symlink() || !before.is_file() || before.nlink() != 1 {
                return Err(unsafe_path(
                    &path,
                    "publication lock must be one regular file",
                ));
            }

            let mut open = CapOpenOptions::new();
            open.read(true).write(true).follow(FollowSymlinks::No);
            let file = directory
                .open_with(LOCK_FILE, &open)
                .map(cap_std::fs::File::into_std)
                .map_err(|source| io_error("open publication lock", &path, source))?;
            let identity = cap_snapshot(&before);
            Ok((file, identity, false))
        }
        Err(source) => Err(io_error("create publication lock", &path, source)),
    }
}

#[cfg(not(any(unix, windows)))]
fn open_lock_file(
    _root: &Path,
    _directory: &Dir,
) -> Result<(File, FileSnapshot, bool), RuntimePublicationStoreError> {
    Err(RuntimePublicationStoreError::UnsupportedPlatform)
}

/// Windows has no directory sync.
#[cfg(windows)]
fn sync_cap_directory(_directory: &Dir, _path: &Path) -> Result<(), RuntimePublicationStoreError> {
    Ok(())
}

#[cfg(not(windows))]
fn sync_cap_directory(directory: &Dir, path: &Path) -> Result<(), RuntimePublicationStoreError> {
    directory_sync::readable_directory(directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|source| io_error("sync directory", path, source))
}

/// The names in `directory`, in byte order on every filesystem.
fn read_directory_names(
    directory: &Dir,
    path: &Path,
) -> Result<Vec<OsString>, RuntimePublicationStoreError> {
    let mut names = Vec::new();
    let entries = directory
        .entries()
        .map_err(|source| io_error("read directory", path, source))?;

    for entry in entries {
        if names.len() == RUNTIME_TREE_ENTRY_LIMIT {
            return Err(unsafe_path(
                path,
                format!("managed directory exceeds the {RUNTIME_TREE_ENTRY_LIMIT} entry limit"),
            ));
        }

        names.push(
            entry
                .map_err(|source| io_error("read directory entry", path, source))?
                .file_name(),
        );
    }
    names.sort();

    Ok(names)
}

fn path_exists(path: &Path) -> Result<bool, RuntimePublicationStoreError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error("inspect", path, source)),
    }
}

fn cap_path_exists(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
) -> Result<bool, RuntimePublicationStoreError> {
    match directory.symlink_metadata(name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error("inspect", path, source)),
    }
}

#[cfg(unix)]
fn create_relative_pointer(
    directory: &Dir,
    name: &OsStr,
    path: &Path,
    target: &Path,
) -> Result<(), RuntimePublicationStoreError> {
    directory
        .symlink(target, name)
        .map_err(|source| io_error("create current pointer", path, source))
}

#[cfg(not(unix))]
fn create_relative_pointer(
    _directory: &Dir,
    _name: &OsStr,
    _path: &Path,
    _target: &Path,
) -> Result<(), RuntimePublicationStoreError> {
    Err(RuntimePublicationStoreError::UnsupportedPlatform)
}

fn unsafe_path(path: &Path, reason: impl Into<String>) -> RuntimePublicationStoreError {
    RuntimePublicationStoreError::UnsafePath {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

fn io_error(
    operation: &'static str,
    path: &Path,
    source: io::Error,
) -> RuntimePublicationStoreError {
    RuntimePublicationStoreError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}
