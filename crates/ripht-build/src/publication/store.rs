//! `RuntimeStore`: content-addressed runtime generations with a read path,
//! selection, installation, leases, and garbage collection.
//!
//! # Layout
//!
//! ```text
//! <root>/
//!   current                      symbolic link to generations/<id>
//!   generations/<id>/            frozen, read-only runtime tree
//!   generations/.retired-<id>-<n>/   generation being collected
//!   staging/  transactions/  .publication.lock
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

#[cfg(unix)]
use crate::tree_identity::{TreeIdentityError, TreeLimits};
#[cfg(unix)]
use crate::{RuntimeBuildError, RuntimeGenerationBuild};

#[cfg(unix)]
use super::{
    RUNTIME_TREE_DEPTH_LIMIT, RUNTIME_TREE_ENTRY_LIMIT, gc, lease, named, publishing, reader,
};
use super::{
    RuntimeActivationMode, RuntimeGenerationId, RuntimeGenerationIdError,
    RuntimePublicationOutcome, RuntimePublicationStoreError, io_error, unsafe_path,
};

/// Bounds for the tree digest that names a generation.
///
/// The entry and depth bounds match the publisher's own tree limits. A runtime
/// tree holds a few thousand small files and a few archives of tens of
/// megabytes.
#[cfg(unix)]
pub(super) const IDENTITY_LIMITS: TreeLimits = TreeLimits {
    max_entries: RUNTIME_TREE_ENTRY_LIMIT,
    max_depth: RUNTIME_TREE_DEPTH_LIMIT + 1,
    max_file_bytes: 4 * 1024 * 1024 * 1024,
    max_total_bytes: 16 * 1024 * 1024 * 1024,
};

/// A registered name for a PHP build.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RuntimeBuildName(String);

impl RuntimeBuildName {
    /// Parses up to 64 ASCII letters, digits, dots, dashes or underscores.
    ///
    /// The first character must be a letter or digit. `builtin` is reserved.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, RuntimeBuildNameError> {
        let value = value.as_ref();
        if value == "builtin"
            || value.len() > 64
            || !value
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(RuntimeBuildNameError);
        }

        Ok(Self(value.to_owned()))
    }

    /// Returns the registered name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RuntimeBuildName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A build name that cannot be registered.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error(
    "a PHP build name must start with a letter or digit and have at most 64 ASCII letters, digits, dots, dashes or underscores. builtin is reserved"
)]
pub struct RuntimeBuildNameError;

/// The default PHP build recorded in `selection.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeBuildSelection {
    /// Exact registered name, after resolving a PHP branch such as `8.5`.
    pub name: RuntimeBuildName,

    /// The selected generation's content id.
    pub generation: RuntimeGenerationId,
}

/// The shortest selector, in hex characters.
const SELECTOR_MINIMUM_LENGTH: usize = 12;

/// A content id, or a unique prefix of one, naming a generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeGenerationSelector(String);

impl RuntimeGenerationSelector {
    /// The fewest hex characters a selector may have.
    pub const MINIMUM_LENGTH: usize = SELECTOR_MINIMUM_LENGTH;

    /// Parses 12 to 64 lowercase hex characters.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, RuntimeGenerationSelectorError> {
        let value = value.as_ref();

        if !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            return Err(RuntimeGenerationSelectorError::NotLowercaseHex {
                value: value.to_owned(),
            });
        }

        if !(SELECTOR_MINIMUM_LENGTH..=64).contains(&value.len()) {
            return Err(RuntimeGenerationSelectorError::Length {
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
    pub fn matches(&self, generation: &RuntimeGenerationId) -> bool {
        generation.as_str().starts_with(&self.0)
    }
}

impl From<&RuntimeGenerationId> for RuntimeGenerationSelector {
    fn from(generation: &RuntimeGenerationId) -> Self {
        Self(generation.as_str().to_owned())
    }
}

impl fmt::Display for RuntimeGenerationSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// An invalid generation selector.
#[derive(Debug, Error, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuntimeGenerationSelectorError {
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
pub enum RuntimeGenerationState {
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

impl RuntimeGenerationState {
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

impl fmt::Display for RuntimeGenerationState {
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
pub enum RuntimeGenerationVerification {
    /// The validator accepted the tree and its digest equals its id.
    Verified,

    /// The tree's digest differs from the directory name.
    IdentityMismatch {
        /// The canonical digest of the tree as it is on disk.
        actual: RuntimeGenerationId,
    },

    /// The validator or the digest refused the tree.
    Invalid {
        /// The refusal, as text.
        reason: String,
    },
}

/// One generation in the store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeGenerationEntry {
    /// The generation id, which is the directory name.
    pub id: RuntimeGenerationId,

    /// The generation directory.
    pub path: PathBuf,

    /// The tree's condition.
    pub state: RuntimeGenerationState,

    /// Whether `current` names this generation.
    pub selected: bool,

    /// The re-check outcome, present only under [`RuntimeVerification::Full`] for a
    /// ready generation.
    pub verification: Option<RuntimeGenerationVerification>,
}

/// The `current` pointer as the read path observes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeCurrentPointer {
    /// There is no `current` pointer.
    Absent,

    /// `current` names a ready generation that exists.
    Selected(RuntimeGenerationId),

    /// `current` is unusable or names a generation that is missing or not ready.
    Damaged {
        /// The generation the pointer names, when it names one.
        target: Option<RuntimeGenerationId>,

        /// What is wrong.
        reason: String,
    },
}

/// Every generation in a store, and the state around them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeStoreListing {
    /// The `current` pointer.
    pub current: RuntimeCurrentPointer,

    /// The generations, ordered by id. `.retired-*` entries are not listed.
    pub generations: Vec<RuntimeGenerationEntry>,

    /// `generations/` entries whose names are neither a generation id nor
    /// `.retired-*`.
    pub unrecognized: Vec<String>,

    /// Entries in `transactions/`. A publisher or selection resumes each one the
    /// next time it acquires the lock.
    pub pending_transactions: usize,
}

/// Whether [`RuntimeStore::select`] moved `current`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeSelectDisposition {
    /// `current` now names the generation.
    Switched,

    /// `current` already named the generation.
    AlreadyCurrent,
}

/// The result of [`RuntimeStore::select`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeSelectOutcome {
    /// The selected generation.
    pub generation: RuntimeGenerationId,

    /// The pointer before selection, read as text. The generation it names was not
    /// revalidated, so a damaged pointer is reported as it was found.
    pub previous: RuntimeCurrentPointer,

    /// Whether `current` moved.
    pub disposition: RuntimeSelectDisposition,
}

/// Options for [`RuntimeStore::gc`].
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

/// Why [`RuntimeStore::gc`] kept a generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeGcKeepReason {
    /// The default selection or `current` names it.
    Current,

    /// A registered build name points to it.
    Named,

    /// A lease is held on it.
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

/// A generation that [`RuntimeStore::gc`] kept.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeGcKept {
    /// The kept generation.
    pub generation: RuntimeGenerationId,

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

/// What [`RuntimeStore::gc`] did, or under a dry run would do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeGcReport {
    /// Whether nothing was changed.
    pub dry_run: bool,

    /// The `current` pointer the collection protected.
    pub current: RuntimeCurrentPointer,

    /// Generations retired and deleted, or under a dry run that would be.
    pub retired: Vec<RuntimeGenerationId>,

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
/// While a lease is held, [`RuntimeStore::gc`] keeps the generation. The lock is
/// an `flock` on the directory's inode, released when the lease drops or the
/// process exits.
///
/// The descriptor is close-on-exec. The launcher can transfer a lease to
/// the selected worker during its exec.
#[derive(Debug)]
pub struct GenerationLease {
    _lock: File,
    generation: RuntimeGenerationId,
    path: PathBuf,
}

impl GenerationLease {
    #[cfg(unix)]
    pub(super) fn new(lock: File, generation: RuntimeGenerationId, path: PathBuf) -> Self {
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

    /// The executable Ripht worker in this generation.
    #[cfg(unix)]
    pub fn worker(&self) -> PathBuf {
        self.path.join(crate::runtime_build::WORKER_FILE)
    }

    /// Creates or reuses the generation's php-named entry point.
    #[cfg(unix)]
    pub fn php_entry(&self) -> Result<PathBuf, RuntimePublicationStoreError> {
        lease::php_entry(self)
    }

    /// The leased generation.
    pub fn generation(&self) -> &RuntimeGenerationId {
        &self.generation
    }

    /// The leased generation directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(all(test, unix))]
impl GenerationLease {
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
pub enum RuntimeStoreError<E> {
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
    #[cfg(unix)]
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
    Digest(#[from] RuntimeGenerationIdError),

    /// A selector is malformed.
    #[error(transparent)]
    Selector(#[from] RuntimeGenerationSelectorError),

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
        .candidates.iter().map(RuntimeGenerationId::as_str).collect::<Vec<_>>().join(", ")
    )]
    Ambiguous {
        /// The ambiguous selector.
        selector: String,

        /// Every generation that starts with it.
        candidates: Vec<RuntimeGenerationId>,
    },

    /// No registered build matches the name or PHP branch.
    #[error("PHP build `{name}` is not installed")]
    BuildNotFound {
        /// The requested name or branch.
        name: RuntimeBuildName,
    },

    /// PHP branch shorthand is reserved for selecting the newest installed patch.
    #[error("PHP branch `{name}` is reserved. Register a full PHP version or a custom name.")]
    BuildNameReserved {
        /// The reserved branch name.
        name: RuntimeBuildName,
    },

    /// A version-shaped build name differs from the PHP version it would select.
    #[error("PHP build name `{name}` does not match the installed PHP version")]
    BuildNameVersionMismatch {
        /// The requested build name.
        name: RuntimeBuildName,
        /// The version recorded by the installed PHP prefix, if readable.
        version: Option<String>,
    },

    /// Another generation already has the requested name.
    #[error("PHP build name `{name}` is already in use")]
    BuildNameTaken {
        /// The name that is in use.
        name: RuntimeBuildName,
    },

    /// A build selector changed after the caller validated its generation.
    #[error("PHP build `{name}` changed while it was being selected")]
    BuildChanged {
        /// The selector whose result changed.
        name: RuntimeBuildName,
    },

    /// The selected default cannot be removed.
    #[error("PHP build `{name}` is the default")]
    BuildIsDefault {
        /// The selected name.
        name: RuntimeBuildName,
    },

    /// The generation directory does not exist.
    #[error("runtime generation {generation} does not exist")]
    GenerationMissing {
        /// The missing generation.
        generation: RuntimeGenerationId,
    },

    /// The generation is not a ready, frozen tree.
    #[error("runtime generation {generation} is not ready: {state}")]
    GenerationNotReady {
        /// The generation that cannot be used.
        generation: RuntimeGenerationId,

        /// Its condition.
        state: RuntimeGenerationState,
    },

    /// A generation's tree does not hash to its directory name.
    #[error("runtime generation {generation} has the content digest {actual}")]
    IdentityMismatch {
        /// The generation name.
        generation: RuntimeGenerationId,

        /// The digest of the tree on disk.
        actual: RuntimeGenerationId,
    },

    /// The store has no current generation to lease.
    #[error("the runtime store has no current generation")]
    NoCurrentGeneration,

    /// `current` cannot be read as a pointer to a generation.
    #[error("the current pointer is unusable: {reason}")]
    CurrentUnusable {
        /// Why the pointer is unusable.
        reason: String,
    },

    /// A lease could not be taken because the generation stayed locked or kept
    /// changing.
    #[error("the PHP build is busy")]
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

impl<E> RuntimeStoreError<E> {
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
            #[cfg(unix)]
            Self::Identity { .. } => "runtime_tree_invalid",
            Self::Digest(_) => "runtime_tree_invalid",
            Self::Selector(_) => "selector_invalid",
            Self::NotFound { .. } | Self::GenerationMissing { .. } => "runtime_not_found",
            Self::BuildNotFound { .. } => "build_not_found",
            Self::BuildNameReserved { .. } => "build_name_reserved",
            Self::BuildNameTaken { .. } => "build_name_taken",
            Self::BuildNameVersionMismatch { .. } => "build_name_version_mismatch",
            Self::BuildChanged { .. } => "build_changed",
            Self::BuildIsDefault { .. } => "build_is_default",
            Self::Ambiguous { .. } => "selector_ambiguous",
            Self::GenerationNotReady { .. } => "runtime_not_ready",
            Self::IdentityMismatch { .. } => "runtime_identity_mismatch",
            Self::NoCurrentGeneration | Self::CurrentUnusable { .. } => "current_unusable",
            Self::LeaseContended => "store_busy",
            Self::NetworkFilesystem { .. } => "store_unsupported",
        }
    }
}

/// A content-addressed store of runtime generations.
///
/// `V` is the structural validator. It receives a runtime tree and returns
/// `Ok(())` when the tree has the shape its consumer needs. It must not be
/// relied on for identity: the store hashes every tree itself.
///
/// # Layout
///
/// ```text
/// <root>/
///   current                          symbolic link to generations/<id>
///   names.toml                      registered PHP build names and generation ids
///   selection.toml                  default build name and generation id
///   generations/<id>/                frozen, read-only runtime tree
///   generations/.retired-<id>-<n>/   generation being collected
///   staging/  transactions/  .publication.lock
/// ```
///
/// # Identity
///
/// The store computes each generation's id itself: the canonical tree digest
/// (`tree_sha256`) of the complete tree, lowercase hex. The caller's validator
/// checks structure only and returns nothing. A generation published through
/// [`RuntimeGenerationPublisher`] with an identity-returning validator may carry
/// a different id, because the publisher takes whatever identity the validator
/// returns. [`RuntimeStore::list`] and [`RuntimeStore::show`] with
/// [`RuntimeVerification::Full`] report the disagreement as
/// [`RuntimeGenerationVerification::IdentityMismatch`], and
/// [`RuntimeStore::select`] refuses such a generation.
///
/// # Reading
///
/// [`RuntimeStore::list`] and [`RuntimeStore::show`] never take the publisher
/// lock, never run recovery, never delete an orphan stage, and never create a
/// directory. They work while a publisher holds the lock. A `generations/`
/// entry that is not frozen is reported as
/// [`RuntimeGenerationState::Publishing`], and `.retired-*` entries are hidden.
/// [`RuntimeVerification::Structural`] walks each tree without hashing it.
/// [`RuntimeVerification::Full`] additionally runs the validator and re-hashes.
///
/// # Publisher lock
///
/// [`RuntimeStore::install`] takes an already-built directory and holds the
/// publisher lock only while it copies that directory into a stage and publishes
/// it. Constructing the directory, which can take minutes, happens outside the
/// store and outside the lock, so [`RuntimeStore::select`] and
/// [`RuntimeStore::gc`] are busy only for the copy.
///
/// [`RuntimeStore::install`] and [`RuntimeStore::select`] retry a contended
/// lock with bounded backoff, so two callers racing to publish or activate the
/// same generation converge on one that does the work and one that reuses the
/// result, instead of the loser failing at once. [`RuntimeStore::gc`] takes one
/// non-blocking attempt and fails fast instead: collection must not block
/// behind an install or a select that can run for minutes while it copies a
/// runtime tree. [`RuntimeStore::list`] and [`RuntimeStore::show`] never take
/// the lock at all.
///
/// # Leases and collection
///
/// [`RuntimeStore::acquire_lease`] takes a shared `flock` on the current
/// generation's directory inode, and [`RuntimeStore::gc`] tries an exclusive
/// `flock` on each candidate's inode. Measured on macOS: a shared lock on a
/// directory descriptor blocks an exclusive try-lock from a second open of the
/// same directory, two shared locks coexist, the lock survives an in-place
/// rename of the directory, an in-place rename of a read-only directory inside a
/// writable parent succeeds, and a cross-parent rename of a read-only directory
/// fails with `EACCES`. Linux is unmeasured. Retirement is therefore a rename
/// inside `generations/`.
///
/// The lock lives on the open file description of a descriptor that std opens
/// with `O_CLOEXEC`, so a child process never inherits it. A worker that outlives
/// its leasing host, for example after `SIGKILL` of the host, runs without a
/// lease, and a later collection can retire the generation it was started from.
/// Leases and collection are refused on network filesystems, where `flock` on a
/// directory is not reliable.
///
/// A lease needs only read access: `generations/` need not be writable for
/// [`RuntimeStore::acquire_lease`], [`RuntimeStore::list`], or
/// [`RuntimeStore::show`]. Collection, selection, and installation need it.
///
/// [`RuntimeGenerationPublisher`]: super::RuntimeGenerationPublisher
pub struct RuntimeStore<V> {
    root: PathBuf,
    validator: V,
}

impl<V> fmt::Debug for RuntimeStore<V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl<V, E> RuntimeStore<V>
where
    V: Fn(&Path) -> Result<(), E>,
    E: fmt::Display,
{
    /// Opens a store at `root` without creating or changing anything.
    ///
    /// A root that does not exist is an empty store; [`RuntimeStore::install`]
    /// creates it. A root that is a symbolic link or not a directory is refused.
    pub fn open(root: impl AsRef<Path>, validator: V) -> Result<Self, RuntimeStoreError<E>> {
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

    /// Lists every generation without changing the store.
    pub fn list(
        &self,
        verification: RuntimeVerification,
    ) -> Result<RuntimeStoreListing, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            reader::list(&self.root, &self.validator, verification)
        }

        #[cfg(not(unix))]
        {
            let _ = verification;

            Err(unsupported())
        }
    }

    /// Shows the one generation `selector` names, without changing the store.
    pub fn show(
        &self,
        selector: &RuntimeGenerationSelector,
        verification: RuntimeVerification,
    ) -> Result<RuntimeGenerationEntry, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            reader::show(&self.root, &self.validator, selector, verification)
        }

        #[cfg(not(unix))]
        {
            let _ = (selector, verification);

            Err(unsupported())
        }
    }

    /// Publishes the runtime tree at `source` as a generation named by its digest.
    ///
    /// The tree is copied into a store-owned stage under the publisher lock,
    /// hashed, validated, frozen, and moved into `generations/`. `activation` is
    /// `None` to leave `current` untouched, so a later [`RuntimeStore::select`]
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
    ) -> Result<RuntimePublicationOutcome, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            publishing::install(&self.root, &self.validator, source, activation)
        }

        #[cfg(not(unix))]
        {
            let _ = (source, activation);

            Err(unsupported())
        }
    }

    /// Builds the generation `build` describes and publishes it as
    /// [`RuntimeStore::install`] does.
    ///
    /// The generation tree is assembled first, in a scratch directory outside the
    /// store, without the publisher lock and without creating the store root.
    /// Only then is the finished tree copied into the store under the lock, so
    /// [`RuntimeStore::select`], [`RuntimeStore::gc`], and [`RuntimeStore::list`]
    /// are not held up while the provider output is validated and the prefix is
    /// probed. A build that fails before the copy publishes nothing and leaves the
    /// store as it was. Building the same inputs again reuses the generation.
    ///
    /// The store never runs a provider. `build.provider_output` is the directory a
    /// finished provider run wrote, and `build.worker` is an executable the
    /// caller supplies; see [`RuntimeGenerationBuild`].
    #[cfg(unix)]
    pub fn build(
        &self,
        build: &RuntimeGenerationBuild<'_>,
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
        selector: &RuntimeGenerationSelector,
    ) -> Result<RuntimeSelectOutcome, RuntimeStoreError<E>> {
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
    /// returned. It is not revalidated: pass [`GenerationLease::path`] to the
    /// consumer's own validator.
    pub fn acquire_lease(&self) -> Result<GenerationLease, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            lease::acquire_current(&self.root)
        }

        #[cfg(not(unix))]
        {
            Err(unsupported())
        }
    }

    /// Lists the build names and their generation ids without changing the store.
    pub fn named_builds(
        &self,
    ) -> Result<BTreeMap<RuntimeBuildName, RuntimeGenerationId>, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            named::list(&self.root)
        }
        #[cfg(not(unix))]
        {
            Err(unsupported())
        }
    }

    /// Registers `name` for a ready generation. Repeating the same registration is safe.
    pub fn name_generation(
        &self,
        name: &RuntimeBuildName,
        generation: &RuntimeGenerationId,
    ) -> Result<(), RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            named::register(&self.root, name, generation)
        }
        #[cfg(not(unix))]
        {
            let _ = (name, generation);
            Err(unsupported())
        }
    }

    /// Removes a build name. Collection removes the generation when nothing uses it.
    pub fn remove_name(
        &self,
        name: &RuntimeBuildName,
    ) -> Result<RuntimeGenerationId, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            named::remove(&self.root, name)
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(unsupported())
        }
    }

    /// Reads the default PHP build without changing the store.
    pub fn default_build(&self) -> Result<Option<RuntimeBuildSelection>, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            named::default_build(&self.root)
        }
        #[cfg(not(unix))]
        {
            Err(unsupported())
        }
    }

    /// Selects the probed generation if `name` still resolves to it.
    pub fn select_named(
        &self,
        name: &RuntimeBuildName,
        expected: &RuntimeGenerationId,
    ) -> Result<RuntimeBuildSelection, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            named::select(&self.root, name, expected, false).map(|(selection, _)| selection)
        }
        #[cfg(not(unix))]
        {
            let _ = (name, expected);
            Err(unsupported())
        }
    }

    /// Sets the default only when no default is recorded, returning whether it changed.
    pub fn select_named_if_unset(
        &self,
        name: &RuntimeBuildName,
        expected: &RuntimeGenerationId,
    ) -> Result<bool, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            named::select(&self.root, name, expected, true).map(|(_, changed)| changed)
        }
        #[cfg(not(unix))]
        {
            let _ = (name, expected);
            Err(unsupported())
        }
    }

    /// Leases a build by exact name or by PHP branch, such as `8.5`.
    pub fn acquire_named(
        &self,
        name: &RuntimeBuildName,
    ) -> Result<GenerationLease, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            named::acquire(&self.root, name, lease::LeaseCheck::Tree)
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(unsupported())
        }
    }

    /// Leases one immutable generation by its full content id.
    pub fn acquire_generation(
        &self,
        id: &RuntimeGenerationId,
    ) -> Result<GenerationLease, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            lease::acquire_generation(&self.root, id, lease::LeaseCheck::Tree)
        }
        #[cfg(not(unix))]
        {
            let _ = id;
            Err(unsupported())
        }
    }

    /// Leases the default worker, checking the frozen root and executable.
    #[cfg(unix)]
    pub fn lease_default_worker(&self) -> Result<Option<GenerationLease>, RuntimeStoreError<E>> {
        named::acquire_default_worker(&self.root)
    }

    /// Leases a named worker, checking the frozen root and executable.
    #[cfg(unix)]
    pub fn lease_named_worker(
        &self,
        name: &RuntimeBuildName,
    ) -> Result<GenerationLease, RuntimeStoreError<E>> {
        named::acquire(&self.root, name, lease::LeaseCheck::Worker)
    }

    /// Leases one generation's worker, checking the frozen root and executable.
    #[cfg(unix)]
    pub fn lease_worker(
        &self,
        id: &RuntimeGenerationId,
    ) -> Result<GenerationLease, RuntimeStoreError<E>> {
        lease::acquire_generation(&self.root, id, lease::LeaseCheck::Worker)
    }

    /// Adopts a close-on-exec descriptor if it locks this generation's directory.
    #[cfg(unix)]
    pub fn adopt_worker_lease(
        &self,
        id: &RuntimeGenerationId,
        descriptor: std::os::fd::OwnedFd,
    ) -> Result<Option<GenerationLease>, RuntimeStoreError<E>> {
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
    /// [`RuntimeStoreError::CurrentUnusable`]; [`RuntimeStore::select`] repairs it.
    pub fn gc(&self, options: RuntimeGcOptions) -> Result<RuntimeGcReport, RuntimeStoreError<E>> {
        #[cfg(unix)]
        {
            gc::collect(&self.root, &self.validator, options)
        }

        #[cfg(not(unix))]
        {
            let _ = options;

            Err(unsupported())
        }
    }
}

#[cfg(not(unix))]
fn unsupported<E>() -> RuntimeStoreError<E> {
    RuntimePublicationStoreError::UnsupportedPlatform.into()
}
