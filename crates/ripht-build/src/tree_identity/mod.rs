//! Canonical tree identity, deterministic archives, and hostile-safe extraction.
//!
//! A tree is a set of directories and regular files. Three digests over
//! file trees coexist in this crate and are not interchangeable:
//!
//! - `spc_output::hash_directory_files` resolves symlinks and ignores
//!   directories. It is pinned into the build lock and provider output checks.
//! - `spc_prefix::sync_cap_tree` hashes the full file mode, so it changes when
//!   a tree is frozen read-only. It is pinned into the prefix identity.
//! - The digest in this module covers directories and the executable bit only,
//!   so it is stable across freezing and across umask differences.
//!
//! # Canonical tree digest (`tree_sha256`)
//!
//! SHA-256, lowercase hex, over this byte stream:
//!
//! ```text
//! u64_be(13) || "ripht.tree.v1"
//! for each entry, sorted by relative path bytes (byte-wise, ascending):
//!     kind        1 byte: 'd' (0x64) directory, 'f' (0x66) regular file
//!     path_len    u64 big endian
//!     path        UTF-8 relative path, '/' separated, no leading or trailing '/'
//!     executable  1 byte: 0x01 when any of the mode bits 0o111 is set, else 0x00
//!     size        u64 big endian; 0 for directories
//!     content     `size` bytes; empty for directories
//! ```
//!
//! The root directory is not an entry. Owner, group, timestamps, and every
//! mode bit other than the executable bit are not hashed.
//!
//! Windows has no executable bit: there `executable` is 0x01 for a regular file
//! whose name ends in `.exe` in any ASCII case, and file attributes are not
//! hashed. A digest taken on Windows is never compared with one taken on Unix.
//!
//! # Archive bytes (`tar_sha256`)
//!
//! Uncompressed POSIX ustar. Entries appear in the same sorted order as the
//! digest, directories are explicit entries (`typeflag '5'`, name with a
//! trailing `/`, size 0, mode `0755`), and files are `typeflag '0'` with mode
//! `0755` when executable and `0644` otherwise. Every header carries uid 0,
//! gid 0, mtime 0, empty uname and gname, and zero device numbers. Paths up to
//! 100 bytes use the name field. A longer path is written only when a `/` splits
//! it into a prefix of at most 155 bytes and a remainder of at most 100 bytes;
//! any other path is refused. Content is padded to a 512-byte boundary and the
//! archive ends with two zero blocks. `tar_sha256` is SHA-256 over those bytes.
//!
//! # Leading member
//!
//! An archive may start with one leading member: a regular file at the archive
//! root with mode `0644`, written before the first tree entry. It is outside the
//! tree. The digest never sees it, `ScannedTree::write_archive` refuses a tree
//! that has an entry at its path in any ASCII case, and the extractor returns its
//! bytes instead of writing it to the destination, so the destination holds
//! exactly the tree that the digest describes. The archive digest still covers
//! the leading member's bytes. The application bundle keeps its manifest here.
//!
//! # Refusals
//!
//! Only regular files and directories are accepted. Symlinks, hardlinked
//! files, devices, fifos, sockets, sparse entries, non-UTF-8 names, and
//! non-ASCII names are refused, as are `.`, `..`, empty, backslash, and NUL
//! components and sibling names that differ only by ASCII case. Non-ASCII
//! names are refused because no Unicode normalization crate is a dependency,
//! so an NFC/NFD collision cannot be detected.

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
