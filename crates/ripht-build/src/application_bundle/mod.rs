//! Packing a PHP application directory into one deterministic archive and
//! unpacking it into a content-addressed local cache.
//!
//! This module powers `ripht app pack` and `ripht app unpack`:
//!
//! - [`ApplicationBundleBuilder`] packs an application directory (`public/`,
//!   your PHP source, and `vendor/` after `composer install --no-dev`) into a
//!   single uncompressed tar archive ([`ApplicationBundle`]).
//! - [`ApplicationCache`] extracts a bundle once into `<cache>/<sha256>/` and
//!   reuses that directory on later unpacks.
//!
//! An application bundle contains **only your PHP application files**, never
//! the Ripht server executable. Ship the compiled server executable beside the
//! bundle (or unpack the bundle on the server and run the executable next to it).
//!
//! See [`ApplicationBundle`] for the exact archive and manifest format, and
//! [`ApplicationCache`] for extraction concurrency, ownership checks, and
//! limits.

mod builder;
mod cache;
mod error;
mod id;
mod manifest;
#[cfg(unix)]
mod stage;
#[cfg(unix)]
mod trust;

pub use builder::ApplicationBundleBuilder;
pub use cache::{ApplicationCache, ExtractedApplication, ExtractionDisposition};
pub use error::ApplicationBundleError;
pub use id::{ApplicationBundleId, ApplicationBundleIdError};
pub use manifest::{APPLICATION_BUNDLE_SCHEMA, APPLICATION_MANIFEST_MEMBER, ApplicationManifest};

/// Result of packing a PHP application directory with [`ApplicationBundleBuilder`].
///
/// An application bundle packages your PHP application's files (`public/`,
/// source files, and `vendor/`) into one deterministic uncompressed tar
/// archive—never the Ripht server executable. Ship the server executable beside
/// the bundle, and unpack the bundle on the server with [`ApplicationCache`]
/// (`ripht app unpack --cache DIR app.bundle`).
///
/// Its content hash is an [`ApplicationBundleId`], distinct from
/// [`BuildId`](crate::BuildId) (which identifies a compiled PHP runtime
/// generation), so the two can never be mixed up.
///
/// # Archive layout
///
/// Uncompressed POSIX `ustar`:
/// - First member: the JSON manifest at [`APPLICATION_MANIFEST_MEMBER`]
///   (`ripht-bundle.json`), mode `0644`.
/// - Remaining members: the application tree sorted byte-wise ascending by
///   relative path. Directories are explicit `typeflag '5'` entries with mode
///   `0755`; regular files are `typeflag '0'` with mode `0755` if executable
///   and `0644` otherwise.
/// - Every header zeroes `uid`, `gid`, `mtime`, `uname`, `gname`, and device
///   numbers, so packing the same files twice always produces byte-identical
///   output regardless of file timestamps or ownership.
/// - Paths up to 100 bytes go in the `name` field; longer paths split at `/`
///   into a prefix of at most 155 bytes and a name of at most 100 bytes. Paths
///   that cannot split that way are refused instead of emitting PAX headers.
///
/// # Identity and manifest
///
/// [`Self::id`] is the lowercase SHA-256 of the complete archive bytes
/// (including `ripht-bundle.json`).
///
/// [`ApplicationManifest::tree_sha256`] is the canonical SHA-256 of the
/// application files alone (`ripht.tree.v1`), excluding `ripht-bundle.json`, so
/// the extracted directory hashes directly to `tree_sha256`. The filename
/// `ripht-bundle.json` (in any ASCII case) is reserved and rejected if it
/// appears inside the application directory.
///
/// Manifest JSON is rendered with two-space indentation, sorted
/// `php_extensions`, and no trailing newline:
///
/// ```json
/// {
///   "schema": "ripht.application-bundle.v1",
///   "tree_sha256": "<64 lowercase hex>",
///   "file_count": 2,
///   "entrypoint": "public/index.php",
///   "php_extensions": [
///     "mbstring"
///   ]
/// }
/// ```
///
/// # What is refused
///
/// Only regular files and directories with ASCII paths are allowed. Symlinks,
/// hard links, devices, FIFOs, sockets, sparse files, absolute paths, `.` /
/// `..` segments, backslashes, NUL bytes, non-ASCII names, and sibling names
/// differing only by ASCII case are rejected. [`ApplicationBundleLimits`] caps
/// entry count, depth, single-file size, and total size.
///
/// # Platform
///
/// Application bundles are Unix-only. On non-Unix platforms, filesystem
/// operations return [`ApplicationBundleError::UnsupportedPlatform`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApplicationBundle {
    id: ApplicationBundleId,
    manifest: ApplicationManifest,
}

impl ApplicationBundle {
    #[cfg(unix)]
    pub(crate) fn new(id: ApplicationBundleId, manifest: ApplicationManifest) -> Self {
        Self { id, manifest }
    }

    /// The SHA-256 of the archive bytes.
    pub fn id(&self) -> &ApplicationBundleId {
        &self.id
    }

    /// The manifest stored as the archive's first member.
    pub fn manifest(&self) -> &ApplicationManifest {
        &self.manifest
    }
}

/// Resource limits enforced while packing or extracting an [`ApplicationBundle`].
///
/// There is intentionally no `Default` because PHP projects vary widely—a
/// Composer `vendor/` tree often holds tens of thousands of files. Choose
/// bounds sized for your application.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApplicationBundleLimits {
    /// Maximum number of entries (directories plus regular files).
    pub max_entries: usize,
    /// Maximum directory depth (number of `/` components in any path).
    pub max_depth: usize,
    /// Maximum size of any single file, in bytes.
    pub max_file_bytes: u64,
    /// Maximum combined size of all files in the bundle, in bytes.
    pub max_total_bytes: u64,
}

#[cfg(unix)]
impl ApplicationBundleLimits {
    pub(crate) fn tree_limits(&self) -> crate::tree_identity::TreeLimits {
        crate::tree_identity::TreeLimits {
            max_entries: self.max_entries,
            max_depth: self.max_depth,
            max_file_bytes: self.max_file_bytes,
            max_total_bytes: self.max_total_bytes,
        }
    }
}
