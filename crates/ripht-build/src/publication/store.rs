//! Local store of immutable PHP build generations ([`BuildStore`]).
//!
//! Each installed PHP build lives in its own frozen, read-only directory under
//! `<root>/generations/<sha256>/`, named by the SHA-256 of its files. Human-
//! readable names (`"8.5.14"`, `"custom-gd"`) live in `names.toml`, and the
//! default build lives in `selection.toml`.
//!
//! # Store layout
//!
//! ```text
//! <root>/
//!   current                          symlink to generations/<id> (Unix)
//!   names.toml                       registered PHP build names -> generation ids
//!   selection.toml                   default build name and generation id
//!   generations/<id>/                frozen, read-only PHP runtime tree
//!   generations/.retired-<id>-<n>/   generation being deleted by gc
//!   staging/  transactions/  .publication.lock
//! ```
//!
//! Windows uses the same layout without the `current` symlink; the default
//! build is tracked solely through `selection.toml`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

pub use ripht_runtime_manifest::{BuildName, BuildNameError, BuildSelection};

#[cfg(any(unix, windows))]
use crate::tree_identity::{TreeIdentityError, TreeLimits};
#[cfg(unix)]
use crate::{BuildAssembly, RuntimeBuildError};

use super::{
    BuildId, BuildIdError, RuntimeActivationMode, RuntimePublicationOutcome,
    RuntimePublicationStoreError, io_error, unsafe_path,
};
#[cfg(unix)]
use super::{
    RUNTIME_TREE_DEPTH_LIMIT, RUNTIME_TREE_ENTRY_LIMIT, gc, lease, named, publishing, reader,
};
#[cfg(windows)]
use super::{RUNTIME_TREE_DEPTH_LIMIT, RUNTIME_TREE_ENTRY_LIMIT, named, publishing, reader};
#[cfg(windows)]
use super::{gc, lease};

/// Bounds for the tree digest that names a generation.
///
/// The entry and depth bounds match the publisher's own tree limits. A runtime
/// tree holds a few thousand small files and a few archives of tens of
/// megabytes.
#[cfg(any(unix, windows))]
pub(crate) const IDENTITY_LIMITS: TreeLimits = TreeLimits {
    max_entries: RUNTIME_TREE_ENTRY_LIMIT,
    max_depth: RUNTIME_TREE_DEPTH_LIMIT + 1,
    max_file_bytes: 4 * 1024 * 1024 * 1024,
    max_total_bytes: 16 * 1024 * 1024 * 1024,
};

/// The shortest selector, in hex characters.
const SELECTOR_MINIMUM_LENGTH: usize = 12;

/// A full 64-character [`BuildId`] or a unique prefix (at least 12 lowercase
/// hex characters) used to pick a generation in [`BuildStore::show`] or
/// [`BuildStore::select`].
///
/// # Example
///
/// ```rust
/// use ripht_build::{BuildId, BuildName, BuildSelector};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let id = BuildId::parse("a1b2c3d4e5f6".to_owned() + &"0".repeat(52))?;
/// let selector = BuildSelector::parse("a1b2c3d4e5f6")?;
/// assert!(selector.matches(&id));
///
/// let name = BuildName::parse("8.5.14")?;
/// assert_eq!(name.as_str(), "8.5.14");
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildSelector(String);

impl BuildSelector {
    /// The fewest hex characters a selector may have.
    pub const MINIMUM_LENGTH: usize = SELECTOR_MINIMUM_LENGTH;

    /// Parses 12 to 64 lowercase hex characters.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, BuildSelectorError> {
        let value = value.as_ref();

        if !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            return Err(BuildSelectorError::NotLowercaseHex {
                value: value.to_owned(),
            });
        }

        if !(SELECTOR_MINIMUM_LENGTH..=64).contains(&value.len()) {
            return Err(BuildSelectorError::Length {
                length: value.len(),
            });
        }

        Ok(Self(value.to_owned()))
    }

    /// Returns the selector text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `generation` starts with this selector.
    pub fn matches(&self, generation: &BuildId) -> bool {
        generation.as_str().starts_with(&self.0)
    }
}

impl From<&BuildId> for BuildSelector {
    fn from(generation: &BuildId) -> Self {
        Self(generation.as_str().to_owned())
    }
}

impl fmt::Display for BuildSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// An invalid generation selector.
#[derive(Debug, Error, Eq, PartialEq)]
#[non_exhaustive]
pub enum BuildSelectorError {
    /// The selector has fewer than 12 or more than 64 characters.
    #[error("generation selector must have 12 to 64 characters, got {length}")]
    Length {
        /// The selector length in bytes.
        length: usize,
    },

    /// The selector contains a character other than `0-9` and `a-f`.
    #[error("generation selector must be lowercase hex, got `{value}`")]
    NotLowercaseHex {
        /// The rejected selector.
        value: String,
    },
}

/// How much work a read does per generation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RuntimeVerification {
    /// Classify each tree from its metadata alone; hash nothing.
    #[default]
    Structural,

    /// Also run the validator on each ready generation and re-hash its tree.
    Full,
}

/// The condition of one `generations/<id>` directory.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum BuildState {
    /// The tree is well-formed and frozen read-only.
    Ready,

    /// The tree is well-formed but not frozen.
    ///
    /// A publisher moves a generation into place before it freezes it, so this is
    /// the state of a publication in progress. It is also the state of a frozen
    /// generation that someone made writable.
    Publishing,

    /// The entry is not a plain directory tree.
    Damaged {
        /// What violates the tree contract.
        reason: String,
    },
}

impl BuildState {
    /// The stable snake_case name `ripht` emits as a generation's `state`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Publishing => "publishing",
            Self::Damaged { .. } => "damaged",
        }
    }

    /// Whether the tree is well-formed and frozen.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// What violates the tree contract, when the tree is damaged.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Ready | Self::Publishing => None,
            Self::Damaged { reason } => Some(reason),
        }
    }
}

impl fmt::Display for BuildState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready => formatter.write_str("ready"),
            Self::Publishing => formatter.write_str("publishing"),
            Self::Damaged { reason } => write!(formatter, "damaged: {reason}"),
        }
    }
}

/// The outcome of re-checking one generation under [`RuntimeVerification::Full`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BuildVerification {
    /// The validator accepted the tree and its digest equals its id.
    Verified,

    /// The tree's digest differs from the directory name.
    IdentityMismatch {
        /// The canonical digest of the tree as it is on disk.
        actual: BuildId,
    },

    /// The validator or the digest refused the tree.
    Invalid {
        /// The refusal, as text.
        reason: String,
    },
}

/// One generation in the store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildEntry {
    /// The generation id, which is the directory name.
    pub id: BuildId,

    /// The generation directory.
    pub path: PathBuf,

    /// The tree's condition.
    pub state: BuildState,

    /// Whether `current` names this generation.
    pub selected: bool,

    /// The re-check outcome, present only under [`RuntimeVerification::Full`] for a
    /// ready generation.
    pub verification: Option<BuildVerification>,
}

/// The `current` pointer as the read path observes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CurrentBuild {
    /// There is no `current` pointer.
    Absent,

    /// `current` names a ready generation that exists.
    Selected(BuildId),

    /// `current` is unusable or names a generation that is missing or not ready.
    Damaged {
        /// The generation the pointer names, when it names one.
        target: Option<BuildId>,

        /// What is wrong.
        reason: String,
    },
}

/// Every generation in a store, and the state around them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildStoreListing {
    /// The `current` pointer.
    pub current: CurrentBuild,

    /// The generations, ordered by id. `.retired-*` entries are not listed.
    pub builds: Vec<BuildEntry>,

    /// `generations/` entries whose names are neither a generation id nor
    /// `.retired-*`.
    pub unrecognized: Vec<String>,

    /// Entries in `transactions/`. A publisher or selection resumes each one the
    /// next time it acquires the lock.
    pub pending_transactions: usize,
}

/// Whether [`BuildStore::select`] moved `current`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeSelectDisposition {
    /// `current` now names the generation.
    Switched,

    /// `current` already named the generation.
    AlreadyCurrent,
}

/// The result of [`BuildStore::select`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeSelectOutcome {
    /// The selected generation.
    pub build_id: BuildId,

    /// The pointer before selection, read as text. The generation it names was not
    /// revalidated, so a damaged pointer is reported as it was found.
    pub previous: CurrentBuild,

    /// Whether `current` moved.
    pub disposition: RuntimeSelectDisposition,
}

/// Options for [`BuildStore::gc`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RuntimeGcOptions {
    /// Report what a collection would do and change nothing.
    ///
    /// A dry run takes no publisher lock and runs no recovery, so it does not
    /// resume pending transactions, and a transaction that would move `current`
    /// can change what a real collection keeps. [`RuntimeGcReport::pending_transactions`]
    /// counts them.
    ///
    /// Without the publisher lock, a generation that is not yet frozen may be one
    /// a publisher is finishing, so a dry run leaves it out of the report instead
    /// of listing it as retired. To tell whether each remaining generation is in
    /// use, a dry run takes and at once releases an exclusive `flock` on its
    /// directory; a lease acquired in that instant sees the lock, waits, and
    /// retries.
    pub dry_run: bool,
}

/// Why [`BuildStore::gc`] kept a generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeGcKeepReason {
    /// The default selection or `current` names it.
    Current,

    /// A registered build name points to it.
    Named,

    /// A lease is held on it.
    ///
    /// On Windows, another program holding its folder open without sharing
    /// delete, such as Explorer, also keeps it; a later collection retries.
    Leased,

    /// The entry is not a plain directory, so it was neither locked nor removed.
    Unsafe {
        /// What is wrong with the entry.
        reason: String,
    },
}

impl RuntimeGcKeepReason {
    /// The stable snake_case name `ripht` emits as a kept generation's `reason`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Named => "named",
            Self::Leased => "leased",
            Self::Unsafe { .. } => "unsafe",
        }
    }

    /// What is wrong with the entry, when it is unsafe.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Current | Self::Named | Self::Leased => None,
            Self::Unsafe { reason } => Some(reason),
        }
    }
}

/// A generation that [`BuildStore::gc`] kept.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeGcKept {
    /// The kept generation.
    pub build_id: BuildId,

    /// Why it was kept.
    pub reason: RuntimeGcKeepReason,
}

/// What happened to a `.retired-*` entry that an earlier collection left behind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeGcLeftoverOutcome {
    /// It was thawed and deleted.
    Removed,

    /// A dry run would thaw and delete it.
    WouldRemove,

    /// A lease still holds it, so it stays.
    ///
    /// On Windows, a file in it that is still in use, such as a running
    /// `worker.exe`, or another program holding its folder open also keeps it;
    /// a later collection retries.
    Leased,
}

impl RuntimeGcLeftoverOutcome {
    /// The stable snake_case name `ripht` emits as a leftover's `outcome`.
    pub fn code(self) -> &'static str {
        match self {
            Self::Removed => "removed",
            Self::WouldRemove => "would_remove",
            Self::Leased => "leased",
        }
    }
}

/// A `.retired-*` entry left by an interrupted collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeGcLeftover {
    /// The directory name inside `generations/`.
    pub name: String,

    /// What the collection did with it.
    pub outcome: RuntimeGcLeftoverOutcome,
}

/// What [`BuildStore::gc`] did, or under a dry run would do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeGcReport {
    /// Whether nothing was changed.
    pub dry_run: bool,

    /// The `current` pointer the collection protected.
    pub current: CurrentBuild,

    /// Generations retired and deleted, or under a dry run that would be.
    pub retired: Vec<BuildId>,

    /// Generations kept, with the reason.
    pub kept: Vec<RuntimeGcKept>,

    /// `.retired-*` entries from an interrupted collection.
    pub leftovers: Vec<RuntimeGcLeftover>,

    /// Entries in `transactions/` at the time of a dry run; always 0 after a real
    /// collection, which resumes them first.
    pub pending_transactions: usize,
}

/// A shared lock on a generation directory.
///
/// While a lease is held, [`BuildStore::gc`] keeps the generation. The lock is
/// an `flock` on the directory's inode, released when the lease drops or the
/// process exits.
///
/// The descriptor is close-on-exec. The launcher can transfer a lease to
/// the selected worker during its exec.
///
/// On Windows the lease is a handle on the directory that does not share
/// delete, so Windows refuses to rename or delete the generation while it is
/// open. The handle is not inheritable, and no lease crosses into a child
/// process.
#[derive(Debug)]
pub struct BuildLease {
    _lock: File,
    generation: BuildId,
    path: PathBuf,
}

impl BuildLease {
    #[cfg(any(unix, windows))]
    pub(super) fn new(lock: File, generation: BuildId, path: PathBuf) -> Self {
        Self {
            _lock: lock,
            generation,
            path,
        }
    }

    /// Duplicates the lease descriptor for an immediate exec before starting any threads.
    #[cfg(unix)]
    pub fn descriptor_for_exec(&self) -> io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        // SAFETY: the file owns a valid descriptor. F_DUPFD returns a fresh descriptor.
        let descriptor = unsafe { libc::fcntl(self._lock.as_raw_fd(), libc::F_DUPFD, 3) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the duplicate is open and has no other owner.
        Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
    }

    /// The executable Ripht worker in this generation. A Windows worker is also
    /// its generation's PHP binary.
    pub fn worker(&self) -> PathBuf {
        self.path.join(crate::runtime_build::WORKER_FILE)
    }

    /// Creates or reuses the generation's php-named entry point.
    #[cfg(unix)]
    pub fn php_entry(&self) -> Result<PathBuf, RuntimePublicationStoreError> {
        lease::php_entry(self)
    }

    /// The leased generation.
    pub fn build_id(&self) -> &BuildId {
        &self.generation
    }

    /// The leased generation directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(all(test, unix))]
impl BuildLease {
    /// The inode the lock is held on.
    pub(super) fn locked_inode(&self) -> u64 {
        use std::os::unix::fs::MetadataExt;

        self._lock.metadata().unwrap().ino()
    }

    /// The descriptor that carries the lock.
    pub(super) fn descriptor(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;

        self._lock.as_raw_fd()
    }
}

/// A runtime store failure, preserving the caller's validation error type.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BuildStoreError<E> {
    /// Storage, transaction recovery, or the publisher lock failed.
    ///
    /// On a platform without Unix symbolic links and locks this is
    /// [`RuntimePublicationStoreError::UnsupportedPlatform`].
    #[error(transparent)]
    Storage(#[from] RuntimePublicationStoreError),

    /// The caller-supplied validator rejected a runtime tree.
    #[error("runtime generation validation failed for {path}: {source}")]
    Validation {
        /// The tree supplied to the validator.
        path: PathBuf,

        /// The caller's exact validation failure.
        source: E,
    },

    /// A tree could not be scanned or hashed.
    #[cfg(any(unix, windows))]
    #[error("runtime tree identity failed for {path}: {source}")]
    Identity {
        /// The tree that was being hashed.
        path: PathBuf,

        /// Why the scan or digest failed.
        #[source]
        source: TreeIdentityError,
    },

    /// A digest was not a valid generation id.
    #[error(transparent)]
    Digest(#[from] BuildIdError),

    /// A selector is malformed.
    #[error(transparent)]
    Selector(#[from] BuildSelectorError),

    /// No generation matches the selector.
    #[error("no runtime generation matches `{selector}`")]
    NotFound {
        /// The selector that matched nothing.
        selector: String,
    },

    /// More than one generation matches the selector.
    #[error(
        "`{selector}` matches {} runtime generations: {}",
        .candidates.len(),
        .candidates.iter().map(BuildId::as_str).collect::<Vec<_>>().join(", ")
    )]
    Ambiguous {
        /// The ambiguous selector.
        selector: String,

        /// Every generation that starts with it.
        candidates: Vec<BuildId>,
    },

    /// No registered build matches the name or PHP branch.
    #[error("PHP build `{name}` is not installed")]
    BuildNotFound {
        /// The requested name or branch.
        name: BuildName,
    },

    /// PHP branch shorthand is reserved for selecting the newest installed patch.
    #[error("PHP branch `{name}` is reserved. Register a full PHP version or a custom name.")]
    BuildNameReserved {
        /// The reserved branch name.
        name: BuildName,
    },

    /// A version-shaped build name differs from the PHP version it would select.
    #[error("PHP build name `{name}` does not match the installed PHP version")]
    BuildNameVersionMismatch {
        /// The requested build name.
        name: BuildName,
        /// The version recorded by the installed PHP prefix, if readable.
        version: Option<String>,
    },

    /// Another generation already has the requested name.
    #[error("PHP build name `{name}` is already in use")]
    BuildNameTaken {
        /// The name that is in use.
        name: BuildName,
    },

    /// A build selector changed after the caller validated its generation.
    #[error("PHP build `{name}` changed while it was being selected")]
    BuildChanged {
        /// The selector whose result changed.
        name: BuildName,
    },

    /// The selected default cannot be removed.
    #[error("PHP build `{name}` is the default")]
    BuildIsDefault {
        /// The selected name.
        name: BuildName,
    },

    /// The generation directory does not exist.
    #[error("runtime generation {build_id} does not exist")]
    BuildMissing {
        /// The missing generation.
        build_id: BuildId,
    },

    /// The generation is not a ready, frozen tree.
    #[error("runtime generation {build_id} is not ready: {state}")]
    BuildNotReady {
        /// The generation that cannot be used.
        build_id: BuildId,

        /// Its condition.
        state: BuildState,
    },

    /// A generation's tree does not hash to its directory name.
    #[error("runtime generation {build_id} has the content digest {actual}")]
    IdentityMismatch {
        /// The generation name.
        build_id: BuildId,

        /// The digest of the tree on disk.
        actual: BuildId,
    },

    /// The store has no current generation to lease.
    #[error("the runtime store has no current generation")]
    NoCurrentBuild,

    /// `current` cannot be read as a pointer to a generation.
    #[error("the current pointer is unusable: {reason}")]
    CurrentUnusable {
        /// Why the pointer is unusable.
        reason: String,
    },

    /// A lease could not be taken because the generation stayed locked or kept
    /// changing.
    ///
    /// On Windows, [`BuildStore::remove_name`] also returns it while another
    /// program holds the build's folder open.
    #[cfg_attr(unix, error("the PHP build is busy"))]
    #[cfg_attr(not(unix), error("the PHP build is in use"))]
    LeaseContended,

    /// Leases and collection need a local filesystem.
    #[error("{path} is on the network filesystem `{filesystem}`")]
    NetworkFilesystem {
        /// The directory that was checked.
        path: PathBuf,

        /// The filesystem type name.
        filesystem: String,
    },
}

impl<E> BuildStoreError<E> {
    /// Every stable error code returned by this type.
    pub const ALL_CODES: &[&'static str] = &[
        "build_changed",
        "build_is_default",
        "build_name_reserved",
        "build_name_taken",
        "build_name_version_mismatch",
        "build_not_found",
        "current_unusable",
        "runtime_identity_mismatch",
        "runtime_invalid",
        "runtime_not_found",
        "runtime_not_ready",
        "runtime_tree_invalid",
        "selector_ambiguous",
        "selector_invalid",
        "store_busy",
        "store_failed",
        "store_unsupported",
    ];

    /// The stable snake_case code `ripht` emits as `error.code`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Storage(error) => error.code(),
            Self::Validation { .. } => "runtime_invalid",
            #[cfg(any(unix, windows))]
            Self::Identity { .. } => "runtime_tree_invalid",
            Self::Digest(_) => "runtime_tree_invalid",
            Self::Selector(_) => "selector_invalid",
            Self::NotFound { .. } | Self::BuildMissing { .. } => "runtime_not_found",
            Self::BuildNotFound { .. } => "build_not_found",
            Self::BuildNameReserved { .. } => "build_name_reserved",
            Self::BuildNameTaken { .. } => "build_name_taken",
            Self::BuildNameVersionMismatch { .. } => "build_name_version_mismatch",
            Self::BuildChanged { .. } => "build_changed",
            Self::BuildIsDefault { .. } => "build_is_default",
            Self::Ambiguous { .. } => "selector_ambiguous",
            Self::BuildNotReady { .. } => "runtime_not_ready",
            Self::IdentityMismatch { .. } => "runtime_identity_mismatch",
            Self::NoCurrentBuild | Self::CurrentUnusable { .. } => "current_unusable",
            Self::LeaseContended => "store_busy",
            Self::NetworkFilesystem { .. } => "store_unsupported",
        }
    }
}

/// A local, content-addressed store of static PHP runtime generations.
///
/// `BuildStore` manages the PHP builds installed by `ripht setup`, `ripht use`,
/// `ripht add`, and `ripht builds`. Each generation is frozen read-only under
/// `<root>/generations/<sha256>/`, can be given a friendly [`BuildName`] (such
/// as `"8.5.14"`), can be leased by running workers so [`Self::gc`] never
/// deletes an in-use build, and can be swapped atomically during PHP security
/// updates.
///
/// `V` is a caller-supplied structural validator `Fn(&Path) -> Result<(), E>`
/// that checks whether a generation tree has the files the consumer expects.
/// `BuildStore` always computes the content-addressed [`BuildId`] itself by
/// hashing the tree.
///
/// # Example: opening a store and listing builds
///
/// ```rust
/// use ripht_build::{BuildName, BuildStore, CurrentBuild, RuntimeVerification};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let temp = tempfile::tempdir()?;
/// let store = BuildStore::open(
///     temp.path().join("runtimes"),
///     |_tree| -> std::io::Result<()> { Ok(()) },
/// )?;
///
/// let listing = store.list(RuntimeVerification::Structural)?;
/// assert_eq!(listing.current, CurrentBuild::Absent);
/// assert!(listing.builds.is_empty());
///
/// let version_name = BuildName::parse("8.5.14")?;
/// assert_eq!(version_name.as_str(), "8.5.14");
/// # Ok(())
/// # }
/// ```
///
/// # Security updates and build replacement
///
/// Branch names like `"8.5"` are shorthand that resolve to the newest installed
/// patch on that branch when selecting or leasing. After a PHP security release,
/// install the patched build and select it by its full version number (for
/// example `"8.5.14"`). Calling [`Self::replace_name`] updates an existing
/// build name to point at a newer generation and moves the default in
/// `selection.toml` along with it if that name was the default.
///
/// # Layout
///
/// ```text
/// <root>/
///   current                          symbolic link to generations/<id> (Unix)
///   names.toml                       registered PHP build names and generation ids
///   selection.toml                   default build name and generation id
///   generations/<id>/                frozen, read-only runtime tree
///   generations/.retired-<id>-<n>/   generation being deleted by gc
///   staging/  transactions/  .publication.lock
/// ```
///
/// # Identity
///
/// The store computes each generation's [`BuildId`] from the canonical tree
/// digest (`tree_sha256`) of the complete tree in lowercase hex. A generation
/// published directly through [`BuildPublisher`] with a different id is
/// flagged as [`BuildVerification::IdentityMismatch`] under
/// [`RuntimeVerification::Full`] and rejected by [`Self::select`].
///
/// # Windows differences
///
/// Windows has no Unix permission bits or `current` symlink:
/// - A generation is considered frozen when every file carries
///   `FILE_ATTRIBUTE_READONLY`, and `.exe` files count as executable in the
///   tree digest (so Windows and Unix [`BuildId`] values are never compared).
/// - [`Self::select`] and an activating [`Self::install`] return
///   [`RuntimePublicationStoreError::UnsupportedPlatform`]; use
///   [`Self::select_named`] and [`Self::acquire_lease`] instead.
/// - Leases open the generation directory without `FILE_SHARE_DELETE`, so
///   Windows refuses to rename or delete an in-use build.
///
/// # Locking, reads, and leases
///
/// - [`Self::list`] and [`Self::show`] never take the publisher lock or modify
///   the store; they work even while another process is installing a build.
/// - [`Self::install`] and [`Self::select`] retry a busy lock with bounded
///   backoff so concurrent callers installing or selecting the same build
///   converge cleanly. [`Self::gc`] fails fast when the lock is busy so
///   cleanup never stalls behind a slow copy.
/// - [`Self::acquire_lease`] holds a shared `flock` (on Unix) or non-delete
///   handle (on Windows) on the generation directory so [`Self::gc`] skips
///   builds that active workers are using. Leases and garbage collection
///   require a local filesystem.
/// - A worker that outlives its leasing host, for example after `SIGKILL` of
///   the host, runs without a lease, and a later collection can retire the
///   generation it was started from.
///
/// [`BuildPublisher`]: super::BuildPublisher
pub struct BuildStore<V> {
    root: PathBuf,
    validator: V,
}

impl<V> fmt::Debug for BuildStore<V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BuildStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl<V, E> BuildStore<V>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    /// Opens a store at `root` without creating or changing anything.
    ///
    /// A root that does not exist is an empty store; [`BuildStore::install`]
    /// creates it. A root that is a symbolic link or not a directory is refused.
    pub fn open(root: impl AsRef<Path>, validator: V) -> Result<Self, BuildStoreError<E>> {
        let root = root.as_ref();

        let root = match fs::symlink_metadata(root) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(unsafe_path(root, "store root must be a non-symlink directory").into());
            }
            Ok(_) => root
                .canonicalize()
                .map_err(|source| io_error("resolve", root, source))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => root.to_path_buf(),
            Err(source) => return Err(io_error("inspect", root, source).into()),
        };

        Ok(Self { root, validator })
    }

    /// Returns the store root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the directory that holds generation `id`, whether or not it exists.
    pub fn generation_path(&self, id: &BuildId) -> PathBuf {
        self.root
            .join(super::GENERATIONS_DIRECTORY)
            .join(id.as_str())
    }

    /// Lists every generation without changing the store.
    pub fn list(
        &self,
        verification: RuntimeVerification,
    ) -> Result<BuildStoreListing, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            reader::list(&self.root, &self.validator, verification)
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = verification;

            Err(unsupported())
        }
    }

    /// Shows the one generation `selector` names, without changing the store.
    pub fn show(
        &self,
        selector: &BuildSelector,
        verification: RuntimeVerification,
    ) -> Result<BuildEntry, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            reader::show(&self.root, &self.validator, selector, verification)
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (selector, verification);

            Err(unsupported())
        }
    }

    /// Publishes the runtime tree at `source` as a generation named by its digest.
    ///
    /// The tree is copied into a store-owned stage under the publisher lock,
    /// hashed, validated, frozen, and moved into `generations/`. `activation` is
    /// `None` to leave `current` untouched, so a later [`BuildStore::select`]
    /// decides. Publishing content that already exists reuses the generation.
    /// The source must be a complete tree of regular files and directories; a
    /// symbolic link, hard link, device, or non-ASCII name is refused before
    /// anything is published.
    ///
    /// The lock is taken here, after the source exists, and released on return.
    pub fn install(
        &self,
        source: &Path,
        activation: Option<RuntimeActivationMode>,
    ) -> Result<RuntimePublicationOutcome, BuildStoreError<E>> {
        #[cfg(unix)]
        {
            publishing::install(&self.root, &self.validator, source, activation)
        }

        #[cfg(windows)]
        {
            match activation {
                Some(_) => Err(unsupported()),
                None => publishing::install(&self.root, &self.validator, source, None),
            }
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (source, activation);

            Err(unsupported())
        }
    }

    /// Installs a generation and records an unused name under one store lock.
    ///
    /// The existing selection is retained until the caller selects the build.
    #[cfg(any(unix, windows))]
    pub fn install_named(
        &self,
        source: &Path,
        name: &BuildName,
    ) -> Result<RuntimePublicationOutcome, BuildStoreError<E>> {
        publishing::install_with_name(&self.root, &self.validator, source, None, Some(name))
    }

    /// Builds the generation `build` describes and publishes it as
    /// [`BuildStore::install`] does.
    ///
    /// The generation tree is assembled first, in a scratch directory outside the
    /// store, without the publisher lock and without creating the store root.
    /// Only then is the finished tree copied into the store under the lock, so
    /// [`BuildStore::select`], [`BuildStore::gc`], and [`BuildStore::list`]
    /// are not held up while the provider output is validated and the prefix is
    /// probed. A build that fails before the copy publishes nothing and leaves the
    /// store as it was. Building the same inputs again reuses the generation.
    ///
    /// The store never runs a provider. `build.provider_output` is the directory a
    /// finished provider run wrote, and `build.worker` is an executable the
    /// caller supplies; see [`BuildAssembly`].
    #[cfg(unix)]
    pub fn build(
        &self,
        build: &BuildAssembly<'_>,
        activation: Option<RuntimeActivationMode>,
    ) -> Result<RuntimePublicationOutcome, RuntimeBuildError<E>> {
        let tree = build.assemble()?;

        Ok(self.install(tree.path(), activation)?)
    }

    /// Points `current` at the generation `selector` names.
    ///
    /// This is the acquisition mode for repairing a damaged store: the outgoing
    /// generation is never revalidated, so a corrupt or tampered `current` is
    /// replaced and reported in [`RuntimeSelectOutcome::previous`]. The target
    /// must be ready and must hash to its name.
    pub fn select(
        &self,
        selector: &BuildSelector,
    ) -> Result<RuntimeSelectOutcome, BuildStoreError<E>> {
        #[cfg(unix)]
        {
            publishing::select(&self.root, &self.validator, selector)
        }

        #[cfg(not(unix))]
        {
            let _ = selector;

            Err(unsupported())
        }
    }

    /// Takes a shared lease on the current generation.
    ///
    /// The generation is frozen and is the one `current` names when the lease is
    /// returned. It is not revalidated: pass [`BuildLease::path`] to the
    /// consumer's own validator.
    pub fn acquire_lease(&self) -> Result<BuildLease, BuildStoreError<E>> {
        #[cfg(unix)]
        {
            lease::acquire_current(&self.root)
        }

        #[cfg(windows)]
        {
            named::acquire_default(&self.root, lease::LeaseCheck::Tree)?
                .ok_or(BuildStoreError::NoCurrentBuild)
        }

        #[cfg(not(any(unix, windows)))]
        {
            Err(unsupported())
        }
    }

    /// Lists the build names and their generation ids without changing the store.
    pub fn named_builds(&self) -> Result<BTreeMap<BuildName, BuildId>, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            named::list(&self.root)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(unsupported())
        }
    }

    /// Registers `name` for a ready generation. Repeating the same registration is safe.
    pub fn name_build(
        &self,
        name: &BuildName,
        generation: &BuildId,
    ) -> Result<(), BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            named::register(&self.root, name, generation)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (name, generation);
            Err(unsupported())
        }
    }

    /// Points `name` at `replacement` if it still names `expected`. A default
    /// that selected `expected` through `name` follows it. Returns whether that
    /// default points at `replacement`, including when a retry completes the
    /// name update after the default has moved.
    pub fn replace_name(
        &self,
        name: &BuildName,
        expected: &BuildId,
        replacement: &BuildId,
    ) -> Result<bool, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            named::replace(&self.root, name, expected, replacement)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (name, expected, replacement);
            Err(unsupported())
        }
    }

    /// Removes a build name. Collection removes the generation when nothing uses it.
    ///
    /// On Windows, another program holding the build's folder open without
    /// sharing delete, such as Explorer, refuses the removal as in use.
    pub fn remove_name(&self, name: &BuildName) -> Result<BuildId, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            named::remove(&self.root, name)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = name;
            Err(unsupported())
        }
    }

    /// Reads the default PHP build without changing the store.
    pub fn default_build(&self) -> Result<Option<BuildSelection>, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            named::default_build(&self.root)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(unsupported())
        }
    }

    /// Selects the probed generation if `name` still resolves to it.
    pub fn select_named(
        &self,
        name: &BuildName,
        expected: &BuildId,
    ) -> Result<BuildSelection, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            named::select(&self.root, name, expected, false).map(|(selection, _)| selection)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (name, expected);
            Err(unsupported())
        }
    }

    /// Sets the default only when no default is recorded, returning whether it changed.
    pub fn select_named_if_unset(
        &self,
        name: &BuildName,
        expected: &BuildId,
    ) -> Result<bool, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            named::select(&self.root, name, expected, true).map(|(_, changed)| changed)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (name, expected);
            Err(unsupported())
        }
    }

    /// Leases a build by exact name or by PHP branch, such as `8.5`.
    pub fn acquire_named(&self, name: &BuildName) -> Result<BuildLease, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            named::acquire(&self.root, name, lease::LeaseCheck::Tree)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = name;
            Err(unsupported())
        }
    }

    /// Leases one immutable generation by its full content id.
    pub fn acquire_build(&self, id: &BuildId) -> Result<BuildLease, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            lease::acquire_build(&self.root, id, lease::LeaseCheck::Tree)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = id;
            Err(unsupported())
        }
    }

    /// Leases the named default build after validating its frozen tree.
    #[cfg(any(unix, windows))]
    pub fn acquire_default(&self) -> Result<Option<BuildLease>, BuildStoreError<E>> {
        named::acquire_default(&self.root, lease::LeaseCheck::Tree)
    }

    /// Leases the default worker, checking the frozen root and executable.
    #[cfg(any(unix, windows))]
    pub fn lease_default_worker(&self) -> Result<Option<BuildLease>, BuildStoreError<E>> {
        named::acquire_default(&self.root, lease::LeaseCheck::Worker)
    }

    /// Leases a named worker, checking the frozen root and executable.
    #[cfg(any(unix, windows))]
    pub fn lease_named_worker(&self, name: &BuildName) -> Result<BuildLease, BuildStoreError<E>> {
        named::acquire(&self.root, name, lease::LeaseCheck::Worker)
    }

    /// Leases one generation's worker, checking the frozen root and executable.
    #[cfg(any(unix, windows))]
    pub fn lease_worker(&self, id: &BuildId) -> Result<BuildLease, BuildStoreError<E>> {
        lease::acquire_build(&self.root, id, lease::LeaseCheck::Worker)
    }

    /// Adopts a close-on-exec descriptor if it locks this generation's directory.
    #[cfg(unix)]
    pub fn adopt_worker_lease(
        &self,
        id: &BuildId,
        descriptor: std::os::fd::OwnedFd,
    ) -> Result<Option<BuildLease>, BuildStoreError<E>> {
        lease::adopt_worker(&self.root, id, descriptor)
    }

    /// Retires generations that have no name, default selection, current pointer or lease.
    ///
    /// A real collection takes the publisher lock, finishes pending transactions,
    /// then retires each candidate by renaming it to
    /// `generations/.retired-<id>-<n>`, thaws it, and deletes it. It also
    /// finishes any `.retired-*` entry an interrupted collection left. It never
    /// touches the generation `current` names, even when that generation is
    /// damaged, and never touches a generation whose lease is held. A pending
    /// transaction that cannot be resumed stops the collection with the storage
    /// error. A `current` that is not a pointer to any generation stops it with
    /// [`BuildStoreError::CurrentUnusable`]; [`BuildStore::select`] repairs it.
    ///
    /// On Windows, another program holding a generation's folder open without
    /// sharing delete, such as Explorer, keeps it as
    /// [`RuntimeGcKeepReason::Leased`], and a retired directory whose files are
    /// still in use, such as a running `worker.exe`, stays for a later
    /// collection. Neither stops the collection.
    pub fn gc(&self, options: RuntimeGcOptions) -> Result<RuntimeGcReport, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            gc::collect(&self.root, &self.validator, options)
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = options;

            Err(unsupported())
        }
    }
}

#[cfg(not(unix))]
fn unsupported<E>() -> BuildStoreError<E> {
    RuntimePublicationStoreError::UnsupportedPlatform.into()
}
