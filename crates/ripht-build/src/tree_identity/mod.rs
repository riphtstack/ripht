//! Deterministic directory hashing, tar packing, and safe extraction shared by
//! [`BuildStore`](crate::BuildStore) and [`ApplicationBundle`](crate::ApplicationBundle).
//!
//! This crate uses three distinct directory digests for different jobs:
//!
//! - `spc_output::hash_directory_files` resolves symlinks and hashes file
//!   contents only; used when locking downloaded `static-php-cli` sources.
//! - `spc_prefix::sync_cap_tree` hashes full permission bits (so it changes
//!   when a prefix is frozen read-only); used for prefix activation checks.
//! - This module hashes directories and the executable bit only, so the digest
//!   stays identical across read-only freezing and different `umask` settings.
//!
//! # Canonical tree digest (`tree_sha256`)
//!
//! Lowercase SHA-256 over:
//!
//! ```text
//! u64_be(13) || "ripht.tree.v1"
//! for each entry, sorted by relative path bytes (ascending):
//!     kind        1 byte: 'd' (0x64) directory, 'f' (0x66) regular file
//!     path_len    u64 big endian
//!     path        UTF-8 relative path, '/' separated, no leading or trailing '/'
//!     executable  1 byte: 0x01 if any 0o111 bit is set (or .exe on Windows), else 0x00
//!     size        u64 big endian (0 for directories)
//!     content     `size` bytes (empty for directories)
//! ```
//!
//! The root directory itself is not included. Owners, timestamps, and
//! non-executable permission bits are ignored. On Windows, `.exe` files (in
//! any ASCII case) count as executable, so Windows and Unix digests are never
//! compared across platforms.
//!
//! # Deterministic tar archives (`tar_sha256`)
//!
//! Uncompressed POSIX `ustar` with entries in the same sorted order, mode
//! `0755` for directories and executable files, `0644` for regular files, and
//! zeroed uid/gid/mtime/owner/device fields. Paths over 100 bytes split at `/`
//! into a prefix (at most 155 bytes) and name (at most 100 bytes); paths that
//! cannot split are rejected.
//!
//! An optional leading member (used for `ripht-bundle.json`) is written before
//! the tree entries, excluded from `tree_sha256`, and returned directly to the
//! caller during extraction rather than written into the destination directory.
//!
//! # Safety refusals
//!
//! Only regular single-link files and directories with ASCII paths are allowed.
//! Symlinks, hard links, devices, FIFOs, sockets, sparse files, `.` / `..`,
//! backslashes, NUL bytes, non-ASCII names, and ASCII case collisions between
//! siblings are rejected.

mod archive;
mod copy;
mod digest;
mod error;
#[cfg(unix)]
mod extract;
mod parent;
mod path;
mod scan;
mod scanned;

#[cfg(unix)]
#[cfg(test)]
mod tests;

use std::io;
#[cfg(test)]
use std::io::Write;
use std::path::Path;

use cap_std::fs::Dir;

pub(crate) use archive::LeadingMember;
#[cfg(test)]
pub(crate) use archive::TreeArchiveIdentity;
pub(crate) use copy::copy_tree;
pub use error::{PathRefusal, TreeIdentityError, TreeLimit, UnarchivableReason, UnsupportedKind};
#[cfg(unix)]
#[cfg(test)]
pub(crate) use extract::{ExtractedTree, extract_archive, extract_archive_expecting};
#[cfg(unix)]
pub(crate) use extract::{LeadingSpec, extract_archive_with_leading, read_leading_member};
#[cfg(test)]
pub(crate) use path::{EntryKind, TreeEntry};
pub(crate) use scanned::ScannedTree;

/// Bounds enforced while scanning a directory or extracting an archive.
///
/// There is deliberately no `Default`: the right bounds depend on the tree
/// being processed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TreeLimits {
    /// Most entries, counting directories and files.
    pub(crate) max_entries: usize,
    /// Most path components in any entry path.
    pub(crate) max_depth: usize,
    /// Largest single file, in bytes.
    pub(crate) max_file_bytes: u64,
    /// Largest sum of file sizes, in bytes.
    pub(crate) max_total_bytes: u64,
}

/// Running counts checked against [`TreeLimits`].
pub(super) struct Budget<'a> {
    limits: &'a TreeLimits,
    entries: usize,
    total_bytes: u64,
}

impl<'a> Budget<'a> {
    pub(super) fn new(limits: &'a TreeLimits) -> Self {
        Self {
            limits,
            entries: 0,
            total_bytes: 0,
        }
    }

    /// Counts one more entry. `file_size` is `Some` for regular files.
    pub(super) fn admit(
        &mut self,
        path: &str,
        file_size: Option<u64>,
    ) -> Result<(), TreeIdentityError> {
        let exceeded = |limit, maximum: u64| TreeIdentityError::LimitExceeded {
            limit,
            maximum,
            path: path.to_owned(),
        };

        if self.entries >= self.limits.max_entries {
            return Err(exceeded(TreeLimit::Entries, self.limits.max_entries as u64));
        }

        if path::depth(path) > self.limits.max_depth {
            return Err(exceeded(TreeLimit::Depth, self.limits.max_depth as u64));
        }

        if let Some(size) = file_size {
            if size > self.limits.max_file_bytes {
                return Err(exceeded(TreeLimit::FileBytes, self.limits.max_file_bytes));
            }

            self.total_bytes = self
                .total_bytes
                .checked_add(size)
                .filter(|total| *total <= self.limits.max_total_bytes)
                .ok_or_else(|| exceeded(TreeLimit::TotalBytes, self.limits.max_total_bytes))?;
        }

        self.entries += 1;

        Ok(())
    }
}

/// Validates `path` as a relative file path inside a tree and returns it.
pub(crate) fn validate_file_path(path: &str) -> Result<String, TreeIdentityError> {
    path::parse_archive_path(path.as_bytes(), false)
}

/// Canonical digest of the tree rooted at `root`.
pub(crate) fn tree_sha256(root: &Path, limits: &TreeLimits) -> Result<String, TreeIdentityError> {
    let root = scan::open_directory(root)?;

    digest_directory(&root, limits)
}

/// Canonical digest of an already opened directory.
pub(super) fn digest_directory(
    root: &Dir,
    limits: &TreeLimits,
) -> Result<String, TreeIdentityError> {
    let entries = scan::scan_tree(root, limits)?;

    archive::emit_tree::<io::Sink>(root, &entries, None)
}

/// Writes the deterministic archive of the tree rooted at `root` to `out`.
///
/// Returns the archive digest, the canonical tree digest, and the entry
/// count. Both digests are computed from the same bytes that were read.
///
/// Production callers hold a [`ScannedTree`] and write through it; this is the
/// one-call form the tests use.
#[cfg(test)]
pub(crate) fn write_archive<W: Write>(
    root: &Path,
    limits: &TreeLimits,
    out: W,
) -> Result<TreeArchiveIdentity, TreeIdentityError> {
    let root = scan::open_directory(root)?;
    let entries = scan::scan_tree(&root, limits)?;

    archive::write_entries(&root, &entries, out)
}
