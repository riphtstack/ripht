//! Deterministic application bundles and their content-addressed extraction.
//!
//! The public documentation lives on [`ApplicationBundle`] (archive layout,
//! identity, refusals) and [`ApplicationCache`] (extraction protocol, limits).
//! This module owns the bundle values and errors; `stage` holds the stage
//! directories, their sidecar locks, and the sweep; `trust` decides whether the
//! cache root and its entries are private to the effective user; the canonical
//! tree digest, ustar writer, and hostile-safe extractor come from
//! `tree_identity`.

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

/// An application bundle that was written: its identity and its manifest.
///
/// A bundle packs an application's file tree into one uncompressed archive. It
/// is not a `ripht::RuntimeBundle`: that type is a validated PHP runtime
/// generation (libphp, worker, and profile) owned by the host, while an
/// application bundle carries the application's own files. The identities are
/// separate types, [`ApplicationBundleId`] and
/// [`RuntimeGenerationId`](crate::RuntimeGenerationId).
///
/// # Archive
///
/// Uncompressed POSIX ustar. The first member is the manifest, a regular file
/// named [`APPLICATION_MANIFEST_MEMBER`] with mode `0644`. The remaining members
/// are the application tree, sorted by path bytes, byte-wise ascending. Every
/// directory is an explicit entry (`typeflag '5'`, name with a trailing `/`,
/// size 0, mode `0755`) and every file is `typeflag '0'` with mode `0755` when
/// any execute bit is set and `0644` otherwise. Every header carries uid 0,
/// gid 0, mtime 0, empty uname and gname, and zero device numbers. A path of at
/// most 100 bytes uses the name field. A longer path is written only when a `/`
/// splits it into a prefix of at most 155 bytes and a remainder of at most 100
/// bytes; a path with no such `/`, including any path with a component longer
/// than 100 bytes, is refused. Content is padded to a 512-byte boundary and the
/// archive ends with two zero blocks.
///
/// Two builds of the same tree and description are byte-identical whatever
/// order the files were created in and whatever their timestamps, owners, or
/// non-executable permission bits are.
///
/// # Identity
///
/// The bundle identity is the SHA-256 of the archive bytes, manifest member
/// included.
///
/// The manifest stores the canonical digest of the application tree. That
/// digest is SHA-256 over `u64_be(13) || "ripht.tree.v1"` followed, for each
/// tree entry in the sorted order above, by the kind byte (`d` or `f`), the path
/// length as `u64` big endian, the UTF-8 path with `/` separators, one byte that
/// is `0x01` for an executable file and `0x00` otherwise, the size as `u64` big
/// endian (0 for directories), and the content bytes. The root directory is not
/// an entry.
///
/// The manifest is excluded from that digest by construction. The writer emits
/// it directly into the archive and the digest pass never sees it, and the
/// extractor returns its bytes instead of writing it. The extracted directory is
/// therefore exactly the application tree, and its digest equals the manifest's.
/// The manifest path is reserved: a tree with an entry at that path, in any
/// ASCII case, cannot be bundled, and an archive with a second entry there is
/// refused.
///
/// # Manifest
///
/// Canonical JSON in the field order below, indented by two spaces, with the
/// extension names sorted and no trailing newline. Parsing accepts only that
/// rendering.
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
/// # Refusals
///
/// Only regular files and directories are bundled. Symlinks, hard links,
/// devices, fifos, sockets, and sparse entries are refused, as are absolute
/// paths, `.` and `..` components, backslashes, NUL bytes, and sibling names
/// that differ only by ASCII case. Two limits of the format are refusals, not
/// silent changes:
///
/// - Every path component must be ASCII. Other names are refused because no
///   Unicode normalization is available to detect names that differ only by
///   normalization form.
/// - A path that does not fit the ustar name and prefix fields, as described in
///   the archive layout above, is refused. Long names are not encoded as PAX
///   records because the archive identity depends on the header format.
///
/// The [`ApplicationBundleLimits`] passed to the builder and the cache bound
/// entry count, path depth, file size, and total size.
///
/// # Platform
///
/// Bundles are Unix only. Elsewhere every operation that touches the
/// filesystem returns [`ApplicationBundleError::UnsupportedPlatform`].
///
/// Building reads every file twice, once for the tree digest the manifest
/// records and once for the archive, and refuses a tree that changes between
/// the two passes.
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

/// Bounds enforced while building or extracting a bundle.
///
/// There is deliberately no `Default`: the right bounds depend on the
/// application. A Composer `vendor/` directory routinely holds tens of
/// thousands of files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApplicationBundleLimits {
    /// Most entries, counting directories and files.
    pub max_entries: usize,
    /// Most path components in any entry path.
    pub max_depth: usize,
    /// Largest single file, in bytes.
    pub max_file_bytes: u64,
    /// Largest sum of file sizes, in bytes.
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
