//! Error types for packing, reading, and extracting application bundles.

use std::io;
use std::path::PathBuf;

use super::id::ApplicationBundleId;
#[cfg(unix)]
use crate::tree_identity::TreeIdentityError;

/// Errors returned while packing, inspecting, or extracting an
/// [`ApplicationBundle`](super::ApplicationBundle).
#[derive(Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum ApplicationBundleError {
    /// Application bundles need a Unix platform.
    #[displaydoc("application bundles require a Unix platform")]
    UnsupportedPlatform,

    /// A filesystem operation failed.
    #[displaydoc("failed to {operation} {path}: {source}")]
    Io {
        /// The operation that failed.
        operation: &'static str,
        /// The path the operation named.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },

    /// The application tree or the archive is refused: a hostile or unsupported
    /// path or entry kind, a duplicate, a limit, a digest mismatch, or a
    /// missing or misplaced manifest member.
    #[cfg(unix)]
    #[displaydoc("{0}")]
    Tree(TreeIdentityError),

    /// The manifest is not valid JSON of the manifest shape.
    #[displaydoc("invalid bundle manifest: {0}")]
    ManifestJson(serde_json::Error),

    /// The manifest names a schema this crate does not read.
    #[displaydoc("bundle manifest schema is `{found}`, expected `{expected}`")]
    ManifestSchemaMismatch {
        /// The schema this crate reads.
        expected: &'static str,
        /// The schema the manifest names.
        found: String,
    },

    /// The manifest's tree digest is not a lowercase SHA-256 value.
    #[displaydoc("bundle manifest tree digest `{found}` is not a lowercase SHA-256 value")]
    ManifestTreeDigest {
        /// The refused digest text.
        found: String,
    },

    /// The manifest is valid but not written in its canonical form.
    #[displaydoc("bundle manifest is not in canonical form")]
    ManifestNotCanonical,

    /// The manifest's file count differs from the extracted tree.
    #[displaydoc("bundle manifest lists {expected} files but the archive holds {actual}")]
    ManifestFileCount {
        /// The count the manifest states.
        expected: u64,
        /// The count of regular files extracted.
        actual: u64,
    },

    /// The entrypoint is not a valid relative file path.
    #[cfg(unix)]
    #[displaydoc("invalid entrypoint {entrypoint:?}: {source}")]
    InvalidEntrypoint {
        /// The refused entrypoint.
        entrypoint: String,
        /// Why the path is refused.
        source: TreeIdentityError,
    },

    /// The entrypoint is not a regular file in the application tree.
    #[displaydoc("entrypoint {entrypoint:?} is not a regular file in the application tree")]
    EntrypointMissing {
        /// The entrypoint the manifest names.
        entrypoint: String,
    },

    /// The archive digest differs from the identity the caller required.
    #[displaydoc("bundle identity mismatch: expected {expected}, found {actual}")]
    IdentityMismatch {
        /// The identity the caller required.
        expected: ApplicationBundleId,
        /// The identity of the archive bytes.
        actual: ApplicationBundleId,
    },

    /// A cache root cannot be created or written.
    #[displaydoc("cache root {path} is not usable: {source}")]
    CacheRoot {
        /// The cache root.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },

    /// The cache root is not private to the effective user.
    ///
    /// The root must be owned by the effective user and writable by neither
    /// group nor others. Another local user who can write into it could plant a
    /// directory under a bundle identity.
    #[displaydoc(
        "cache root {path} is owned by uid {owner} with mode {mode:04o}; it must be owned by uid {effective_uid} and not writable by group or others"
    )]
    CacheRootUntrusted {
        /// The cache root.
        path: PathBuf,
        /// The user id that owns the directory.
        owner: u32,
        /// The permission bits of the directory.
        mode: u32,
        /// The effective user id of this process.
        effective_uid: u32,
    },

    /// Neither the preferred nor the fallback cache root is usable.
    #[displaydoc("no usable cache root: {preferred}; {fallback}")]
    NoUsableCacheRoot {
        /// Why the preferred root failed.
        preferred: Box<ApplicationBundleError>,
        /// Why the fallback root failed.
        fallback: Box<ApplicationBundleError>,
    },

    /// A path in the cache where a bundle directory belongs is not a directory.
    #[displaydoc("cache entry {path} is not a directory")]
    CacheEntryNotDirectory {
        /// The occupied path.
        path: PathBuf,
    },

    /// A bundle directory in the cache is not private to the effective user.
    ///
    /// A cache hit is trusted by name, so a directory that is owned by another
    /// user, or that group or others can write, is refused instead of served.
    #[displaydoc(
        "cache entry {path} is owned by uid {owner} with mode {mode:04o}; it must be owned by uid {effective_uid} and not writable by group or others"
    )]
    CacheEntryUntrusted {
        /// The bundle directory.
        path: PathBuf,
        /// The user id that owns the directory.
        owner: u32,
        /// The permission bits of the directory.
        mode: u32,
        /// The effective user id of this process.
        effective_uid: u32,
    },

    /// A bundle directory changed between the trust check and the open that
    /// followed it: the directory opened is not the directory that was
    /// checked, by device and inode.
    #[displaydoc("cache entry {path} changed between the trust check and the open")]
    CacheEntryChanged {
        /// The bundle directory.
        path: PathBuf,
    },

    /// An operation failed and its partial output could not be removed.
    #[displaydoc("{cause}; removing the stage also failed: {cleanup}")]
    CleanupFailed {
        /// The failure that ended the operation.
        cause: Box<ApplicationBundleError>,
        /// The failure to remove the stage.
        cleanup: io::Error,
    },
}

impl std::error::Error for ApplicationBundleError {}

#[cfg(unix)]
impl From<TreeIdentityError> for ApplicationBundleError {
    fn from(error: TreeIdentityError) -> Self {
        Self::Tree(error)
    }
}

impl ApplicationBundleError {
    #[cfg(unix)]
    pub(super) fn io(operation: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            operation,
            path: path.into(),
            source,
        }
    }
}
