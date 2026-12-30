//! Local store of immutable PHP build generations ([`BuildStore`]).
//!
//! Each installed PHP build lives in its own frozen, read-only directory under
//! `<root>/by-id/<sha256>/`, named by the SHA-256 of its files. Human-
//! readable names (`"8.5.14"`, `"custom-gd"`) live in `names.toml`, and the
//! default build lives in `selection.toml`.
//!
//! # Store layout
//!
//! ```text
//! <root>/
//!   current                          symlink to by-id/<id> (Unix)
//!   names.toml                       registered PHP build names -> generation ids
//!   selection.toml                   default build name and generation id
//!   by-id/<id>/                      frozen, read-only PHP runtime tree
//!   by-id/.retired-<id>-<n>/         generation being deleted by gc
//!   php/<id>/php                     link to the generation's `worker` (Unix)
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
use super::BuildActivationMode;
use super::{
    BuildId, BuildIdError, BuildPublicationOutcome, BuildPublicationStoreError, io_error,
    unsafe_path,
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
/// hex characters) used to pick a generation in [`BuildStore::select`].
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

/// An invalid build selector.
#[derive(Debug, Error, Eq, PartialEq)]
#[non_exhaustive]
pub enum BuildSelectorError {
    /// The selector has fewer than 12 or more than 64 characters.
    #[error("build selector must have 12 to 64 characters, got {length}")]
    Length {
        /// The selector length in bytes.
        length: usize,
    },

    /// The selector contains a character other than `0-9` and `a-f`.
    #[error("build selector must be lowercase hex, got `{value}`")]
    NotLowercaseHex {
        /// The rejected selector.
        value: String,
    },
}

/// How much work a read does per generation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BuildVerificationMode {
    /// Classify each tree from its metadata alone; hash nothing.
    #[default]
    Structural,

    /// Also run the validator on each ready generation and re-hash its tree.
    Full,
}

/// The condition of one `by-id/<id>` directory.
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

/// The outcome of re-checking one generation under [`BuildVerificationMode::Full`].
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

    /// The re-check outcome, present only under [`BuildVerificationMode::Full`] for a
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

    /// Entries of `by-id/`, `staging/` and `transactions/` that the store
    /// did not create, such as a `.DS_Store`, relative to its root. The store
    /// leaves them alone.
    pub unrecognized: Vec<String>,

    /// Transactions in `transactions/`. A publisher or selection resumes each one
    /// the next time it acquires the lock.
    pub pending_transactions: usize,
}

/// Whether [`BuildStore::select`] moved `current`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuildSelectDisposition {
    /// `current` now names the generation.
    Switched,

    /// `current` already named the generation.
    AlreadyCurrent,
}

/// The result of [`BuildStore::select`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildSelectOutcome {
    /// The selected generation.
    pub build_id: BuildId,

    /// The pointer before selection, read as text. The generation it names was not
    /// revalidated, so a damaged pointer is reported as it was found.
    pub previous: CurrentBuild,

    /// Whether `current` moved.
    pub disposition: BuildSelectDisposition,
}

/// Options for [`BuildStore::clean`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BuildCleanMode {
    /// Apply deletions and finish pending transactions.
    #[default]
    Apply,

    /// Report what a collection would do and change nothing.
    ///
    /// A dry run takes no publisher lock and runs no recovery, so it does not
    /// resume pending transactions, and a transaction that would move `current`
    /// can change what a real collection keeps. [`BuildCleanReport::pending_transactions`]
    /// counts them.
    ///
    /// Without the publisher lock, a generation that is not yet frozen may be one
    /// a publisher is finishing, so a dry run leaves it out of the report instead
    /// of listing it as removed. To tell whether each remaining generation is in
    /// use, a dry run takes and at once releases an exclusive `flock` on its
    /// directory; a lease acquired in that instant sees the lock, waits, and
    /// retries.
    DryRun,
}

impl BuildCleanMode {
    /// Returns `true` when this mode previews deletions without modifying the store.
    pub const fn is_dry_run(self) -> bool {
        matches!(self, Self::DryRun)
    }
}

/// Why [`BuildStore::clean`] kept a generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BuildKeepReason {
    /// The default selection or `current` names it.
    Current,

    /// A registered build name points to it.
    Named,

    /// A lease is held on it.
    ///
    /// On Windows, another program holding its directory open without sharing
    /// delete, such as Explorer, also keeps it; a later collection retries.
    Leased,

    /// The entry is not a plain directory, so it was neither locked nor removed.
    Unsafe {
        /// What is wrong with the entry.
        reason: String,
    },
}

impl BuildKeepReason {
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

/// A generation that [`BuildStore::clean`] kept.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeptBuild {
    /// The kept generation.
    pub build_id: BuildId,

    /// Why it was kept.
    pub reason: BuildKeepReason,
}

/// What happened to an entry whose build is gone.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CleanLeftoverOutcome {
    /// It was thawed and deleted.
    Removed,

    /// A dry run would thaw and delete it.
    WouldRemove,

    /// A lease still holds it, so it stays.
    ///
    /// On Windows, a file in it that is still in use, such as a running
    /// `worker.exe`, or another program holding its directory open also keeps it;
    /// a later collection retries.
    Leased,

    /// The operating system refused to remove it. A later collection retries.
    NotRemoved {
        /// What the operating system answered.
        reason: String,
    },
}

impl CleanLeftoverOutcome {
    /// The stable snake_case name `ripht` emits as a leftover's `outcome`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Removed => "removed",
            Self::WouldRemove => "would_remove",
            Self::Leased => "leased",
            Self::NotRemoved { .. } => "not_removed",
        }
    }

    /// Why the entry could not be removed.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Removed | Self::WouldRemove | Self::Leased => None,
            Self::NotRemoved { reason } => Some(reason),
        }
    }
}

/// An entry whose build is gone: a `.retired-*` directory left by an
/// interrupted collection, or a PHP link that could not be removed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CleanLeftover {
    /// The directory name inside `by-id/`, or `php/<id>` for a PHP link.
    pub name: String,

    /// What the collection did with it.
    pub outcome: CleanLeftoverOutcome,
}

/// What [`BuildStore::clean`] did, or under a dry run would do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildCleanReport {
    /// Whether changes were applied or only previewed.
    pub mode: BuildCleanMode,

    /// The `current` pointer the collection protected.
    pub current: CurrentBuild,

    /// Builds removed, or under a dry run that would be.
    pub removed: Vec<BuildId>,

    /// Generations kept, with the reason.
    pub kept: Vec<KeptBuild>,

    /// `.retired-*` entries from an interrupted collection, and PHP links that
    /// could not be removed.
    pub leftovers: Vec<CleanLeftover>,

    /// Transactions in `transactions/` at the time of a dry run; always 0 after a real
    /// collection, which resumes them first.
    pub pending_transactions: usize,
}

impl BuildCleanReport {
    /// Returns `true` when nothing was changed on disk.
    pub const fn is_dry_run(&self) -> bool {
        self.mode.is_dry_run()
    }
}

/// A shared lock on a generation directory.
///
/// While a lease is held, [`BuildStore::clean`] keeps the generation. The lock is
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
    pub fn php_entry(&self) -> Result<PathBuf, BuildPublicationStoreError> {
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

/// A build store failure, preserving the caller's validation error type.
#[derive(Debug)]
#[non_exhaustive]
pub enum BuildStoreError<E> {
    /// Storage, transaction recovery, or the publisher lock failed.
    ///
    /// On a platform without Unix symbolic links and locks this is
    /// [`BuildPublicationStoreError::UnsupportedPlatform`].
    Storage(BuildPublicationStoreError),

    /// The caller-supplied validator rejected a runtime tree.
    Validation {
        /// The tree supplied to the validator.
        path: PathBuf,

        /// The caller's exact validation failure.
        source: E,
    },

    /// A tree could not be scanned or hashed.
    #[cfg(any(unix, windows))]
    Identity {
        /// The tree that was being hashed.
        path: PathBuf,

        /// Why the scan or digest failed.
        source: TreeIdentityError,
    },

    /// A digest was not a valid generation id.
    Digest(BuildIdError),

    /// No generation matches the selector.
    NotFound {
        /// The selector that matched nothing.
        selector: String,
    },

    /// More than one generation matches the selector.
    Ambiguous {
        /// The ambiguous selector.
        selector: String,

        /// Every generation that starts with it.
        candidates: Vec<BuildId>,
    },

    /// No registered build matches the name or PHP branch.
    BuildNotFound {
        /// The requested name or branch.
        name: BuildName,
    },

    /// PHP branch shorthand is reserved for selecting the newest installed patch.
    BuildNameReserved {
        /// The reserved branch name.
        name: BuildName,
    },

    /// A version-shaped build name differs from the PHP version it would select.
    BuildNameVersionMismatch {
        /// The requested build name.
        name: BuildName,
        /// The version recorded by the installed PHP prefix, if readable.
        version: Option<String>,
    },

    /// Another generation already has the requested name.
    BuildNameTaken {
        /// The name that is in use.
        name: BuildName,
    },

    /// A build selector changed after the caller validated its generation.
    BuildChanged {
        /// The selector whose result changed.
        name: BuildName,
    },

    /// The selected default cannot be removed.
    BuildIsDefault {
        /// The selected name.
        name: BuildName,
    },

    /// The generation directory does not exist.
    BuildMissing {
        /// The missing generation.
        build_id: BuildId,
    },

    /// The generation is not a ready, frozen tree.
    BuildNotReady {
        /// The generation that cannot be used.
        build_id: BuildId,

        /// Its condition.
        state: BuildState,
    },

    /// A generation's tree does not hash to its directory name.
    IdentityMismatch {
        /// The generation name.
        build_id: BuildId,

        /// The digest of the tree on disk.
        actual: BuildId,
    },

    /// The store has no current generation to lease.
    NoCurrentBuild,

    /// `current` cannot be read as a pointer to a generation.
    CurrentUnusable {
        /// Why the pointer is unusable.
        reason: String,
    },

    /// A lease could not be taken because the generation stayed locked or kept
    /// changing.
    ///
    /// On Windows, [`BuildStore::remove_name`] also returns it while another
    /// program holds the build's directory open.
    LeaseContended,

    /// Leases and collection need a local filesystem.
    NetworkFilesystem {
        /// The directory that was checked.
        path: PathBuf,

        /// The filesystem type name.
        filesystem: String,
    },
}

impl<E> From<BuildPublicationStoreError> for BuildStoreError<E> {
    fn from(error: BuildPublicationStoreError) -> Self {
        Self::Storage(error)
    }
}

impl<E> From<BuildIdError> for BuildStoreError<E> {
    fn from(error: BuildIdError) -> Self {
        Self::Digest(error)
    }
}

impl<E: std::error::Error> std::error::Error for BuildStoreError<E> {}

impl<E: fmt::Display> fmt::Display for BuildStoreError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => error.fmt(f),
            Self::Digest(error) => error.fmt(f),
            Self::Validation { path, source } => write!(
                f,
                "PHP build validation failed for {}: {source}",
                path.display()
            ),
            #[cfg(any(unix, windows))]
            Self::Identity { path, source } => write!(
                f,
                "runtime tree identity failed for {}: {source}",
                path.display()
            ),
            Self::NotFound { selector } => write!(f, "no PHP build matches `{selector}`"),
            Self::Ambiguous {
                selector,
                candidates,
            } => write!(
                f,
                "`{selector}` matches {} PHP builds: {}",
                candidates.len(),
                candidates
                    .iter()
                    .map(BuildId::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::BuildNotFound { name } => write!(f, "PHP build `{name}` is not installed"),
            Self::BuildNameReserved { name } => write!(
                f,
                "PHP branch `{name}` is reserved. Register a full PHP version or a custom name."
            ),
            Self::BuildNameVersionMismatch { name, .. } => write!(
                f,
                "PHP build name `{name}` does not match the installed PHP version"
            ),
            Self::BuildNameTaken { name } => write!(f, "PHP build name `{name}` is already in use"),
            Self::BuildChanged { name } => {
                write!(f, "PHP build `{name}` changed while it was being selected")
            }
            Self::BuildIsDefault { name } => write!(f, "PHP build `{name}` is the default"),
            Self::BuildMissing { build_id } => write!(f, "PHP build {build_id} does not exist"),
            Self::BuildNotReady { build_id, state } => {
                write!(f, "PHP build {build_id} is not ready: {state}")
            }
            Self::IdentityMismatch { build_id, actual } => {
                write!(f, "PHP build {build_id} has the content digest {actual}")
            }
            Self::NoCurrentBuild => f.write_str("the build store has no current generation"),
            Self::CurrentUnusable { reason } => {
                write!(f, "the current pointer is unusable: {reason}")
            }
            #[cfg(unix)]
            Self::LeaseContended => f.write_str("the PHP build is busy"),
            #[cfg(not(unix))]
            Self::LeaseContended => f.write_str("the PHP build is in use"),
            Self::NetworkFilesystem { path, filesystem } => write!(
                f,
                "{} is on the network filesystem `{filesystem}`",
                path.display()
            ),
        }
    }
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
        "build_identity_mismatch",
        "build_invalid",
        "build_not_ready",
        "build_tree_invalid",
        "selector_ambiguous",
        "store_busy",
        "store_failed",
        "store_unsupported",
    ];

    /// The stable snake_case code `ripht` emits as `error.code`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Storage(error) => error.code(),
            Self::Validation { .. } => "build_invalid",
            #[cfg(any(unix, windows))]
            Self::Identity { .. } => "build_tree_invalid",
            Self::Digest(_) => "build_tree_invalid",
            Self::NotFound { .. } | Self::BuildMissing { .. } | Self::BuildNotFound { .. } => {
                "build_not_found"
            }
            Self::BuildNameReserved { .. } => "build_name_reserved",
            Self::BuildNameTaken { .. } => "build_name_taken",
            Self::BuildNameVersionMismatch { .. } => "build_name_version_mismatch",
            Self::BuildChanged { .. } => "build_changed",
            Self::BuildIsDefault { .. } => "build_is_default",
            Self::Ambiguous { .. } => "selector_ambiguous",
            Self::BuildNotReady { .. } => "build_not_ready",
            Self::IdentityMismatch { .. } => "build_identity_mismatch",
            Self::NoCurrentBuild | Self::CurrentUnusable { .. } => "current_unusable",
            Self::LeaseContended => "store_busy",
            Self::NetworkFilesystem { .. } => "store_unsupported",
        }
    }
}

/// A local, content-addressed store of static PHP builds.
///
/// `BuildStore` manages the PHP builds installed by `ripht setup`, `ripht use`,
/// `ripht add`, and `ripht builds`. Each generation is frozen read-only under
/// `<root>/by-id/<sha256>/`, can be given a friendly [`BuildName`] (such
/// as `"8.5.14"`), can be leased by running workers so [`Self::clean`] never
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
/// use ripht_build::{BuildName, BuildStore, CurrentBuild, BuildVerificationMode};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let temp = tempfile::tempdir()?;
/// let store = BuildStore::open(
///     temp.path().join("runtimes"),
///     |_tree| -> std::io::Result<()> { Ok(()) },
/// )?;
///
/// let listing = store.list(BuildVerificationMode::Structural)?;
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
///   current                          symbolic link to by-id/<id> (Unix)
///   names.toml                       registered PHP build names and generation ids
///   selection.toml                   default build name and generation id
///   by-id/<id>/                      frozen, read-only runtime tree
///   by-id/.retired-<id>-<n>/         generation being deleted by gc
///   php/<id>/php                     link to the generation's `worker` (Unix)
///   staging/  transactions/  .publication.lock
/// ```
///
/// # Identity
///
/// The store computes each generation's [`BuildId`] from the canonical tree
/// digest (`tree_sha256`) of the complete tree in lowercase hex. A generation
/// whose directory carries a different id is flagged as
/// [`BuildVerification::IdentityMismatch`] under [`BuildVerificationMode::Full`]
/// and rejected by [`Self::select`].
///
/// # Windows differences
///
/// Windows has no Unix permission bits or `current` symlink:
/// - A generation is considered frozen when every file carries
///   `FILE_ATTRIBUTE_READONLY`, and `.exe` files count as executable in the
///   tree digest (so Windows and Unix [`BuildId`] values are never compared).
/// - [`Self::select`] and `Self::install_and_activate` return
///   [`BuildPublicationStoreError::UnsupportedPlatform`] on Windows; use
///   [`Self::select_named`] and [`Self::lease_current`] instead.
/// - Leases open the generation directory without `FILE_SHARE_DELETE`, so
///   Windows refuses to rename or delete an in-use build.
///
/// # Locking, reads, and leases
///
/// - Listing, looking up and leasing builds never takes the publisher lock or
///   modifies the store, so it works while another process installs a build.
/// - Installing, selecting and naming a build waits, without a time limit, until
///   no other process writes to the store. A second install of the same build
///   then reuses the first one's. The validator runs under the lock, so it must
///   not write to the same store.
/// - [`Self::clean`] doesn't wait: it returns
///   [`BuildPublicationStoreError::PublisherBusy`] while another process writes.
/// - [`Self::lease_current`] holds a shared `flock` (on Unix) or non-delete
///   handle (on Windows) on the generation directory so [`Self::clean`] skips
///   builds that active workers are using. Leases and garbage collection
///   require a local filesystem.
/// - A worker that outlives its leasing host, for example after `SIGKILL` of
///   the host, runs without a lease, and a later collection can retire the
///   generation it was started from.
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
    pub fn build_path(&self, id: &BuildId) -> PathBuf {
        self.root
            .join(super::builds_by_id(&self.root))
            .join(id.as_str())
    }

    /// Lists every generation without changing the store.
    pub fn list(
        &self,
        verification: BuildVerificationMode,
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

    /// Publishes the runtime tree at `source` as a generation named by its digest.
    ///
    /// The tree is copied into a store-owned stage under the publisher lock,
    /// hashed, validated, frozen, and moved into `by-id/`. `current` stays
    /// as it is until [`BuildStore::select`] changes it. Publishing content that
    /// already exists reuses the generation, and makes it read-only again if it
    /// is writable. The source must be a complete tree of regular files and
    /// directories; a symbolic link, hard link, device, or non-ASCII name is
    /// refused before anything is published.
    ///
    /// The lock is taken here, after the source exists, and released on return.
    /// While another process writes to the store, this call waits for it.
    pub fn install(&self, source: &Path) -> Result<BuildPublicationOutcome, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            publishing::install(&self.root, &self.validator, source, None)
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = source;

            Err(unsupported())
        }
    }

    /// Installs a build and activates it as `current` under one store lock.
    #[cfg(unix)]
    pub fn install_and_activate(
        &self,
        source: &Path,
        mode: BuildActivationMode,
    ) -> Result<BuildPublicationOutcome, BuildStoreError<E>> {
        publishing::install(&self.root, &self.validator, source, Some(mode))
    }

    /// Installs a generation and records an unused name under one store lock.
    ///
    /// The existing selection is retained until the caller selects the build.
    #[cfg(any(unix, windows))]
    pub fn install_named(
        &self,
        source: &Path,
        name: &BuildName,
    ) -> Result<BuildPublicationOutcome, BuildStoreError<E>> {
        publishing::install_with_name(&self.root, &self.validator, source, None, Some(name), false)
    }

    /// Installs a release and sets aside a damaged copy of that exact build.
    /// A different build keeps its files and any name it already holds.
    #[cfg(any(unix, windows))]
    pub fn install_release(
        &self,
        source: &Path,
        name: Option<&BuildName>,
    ) -> Result<BuildPublicationOutcome, BuildStoreError<E>> {
        publishing::install_with_name(&self.root, &self.validator, source, None, name, true)
    }

    /// Points `current` at the generation `selector` names.
    ///
    /// This is the acquisition mode for repairing a damaged store: the outgoing
    /// generation is never revalidated, so a corrupt or tampered `current` is
    /// replaced and reported in [`BuildSelectOutcome::previous`]. The target
    /// must be ready and must hash to its name.
    pub fn select(
        &self,
        selector: &BuildSelector,
    ) -> Result<BuildSelectOutcome, BuildStoreError<E>> {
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
    pub fn lease_current(&self) -> Result<BuildLease, BuildStoreError<E>> {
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
    /// On Windows, another program holding the build's directory open without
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
    pub fn lease_named(&self, name: &BuildName) -> Result<BuildLease, BuildStoreError<E>> {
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
    pub fn lease_build(&self, id: &BuildId) -> Result<BuildLease, BuildStoreError<E>> {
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
    pub fn lease_default(&self) -> Result<Option<BuildLease>, BuildStoreError<E>> {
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
    pub fn lease_build_worker(&self, id: &BuildId) -> Result<BuildLease, BuildStoreError<E>> {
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
    /// `by-id/.retired-<id>-<n>`, thaws it, and deletes it. It also
    /// finishes any `.retired-*` entry an interrupted collection left, and
    /// removes the `php/<id>` link of every generation that is gone. It never
    /// touches the generation `current` names, even when that generation is
    /// damaged, and never touches a generation whose lease is held. A pending
    /// transaction that cannot be resumed stops the collection with the storage
    /// error. A `current` that is not a pointer to any generation stops it with
    /// [`BuildStoreError::CurrentUnusable`]; [`BuildStore::select`] repairs it.
    ///
    /// On Windows, another program holding a generation's directory open without
    /// sharing delete, such as Explorer, keeps it as
    /// [`BuildKeepReason::Leased`], and a retired directory whose files are
    /// still in use, such as a running `worker.exe`, stays for a later
    /// collection. Neither stops the collection.
    pub fn clean(&self, mode: BuildCleanMode) -> Result<BuildCleanReport, BuildStoreError<E>> {
        #[cfg(any(unix, windows))]
        {
            gc::collect(&self.root, &self.validator, mode)
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = mode;

            Err(unsupported())
        }
    }
}

#[cfg(not(unix))]
fn unsupported<E>() -> BuildStoreError<E> {
    BuildPublicationStoreError::UnsupportedPlatform.into()
}
