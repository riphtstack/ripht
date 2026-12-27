//! Two-pass tree scanner used when packing an [`ApplicationBundle`](crate::ApplicationBundle).
//!
//! Computes `tree_sha256` on the first pass so `ripht-bundle.json` can be
//! written as the archive's first member, then checks that the second pass
//! archives the exact same digest.

use std::io::{self, Write};
use std::path::Path;

use cap_std::fs::Dir;

use super::archive::{self, LeadingMember, TreeArchiveIdentity};
use super::error::TreeIdentityError;
use super::path::{EntryKind, TreeEntry};
use super::{TreeLimits, scan};

/// A directory tree that was listed and digested once.
///
/// Archiving reads every file a second time and refuses to finish when the
/// bytes archived do not have the digest taken first.
pub(crate) struct ScannedTree {
    root: Dir,
    entries: Vec<TreeEntry>,
    tree_sha256: String,
    files: u64,
}

impl ScannedTree {
    /// Lists the tree at `path` under `limits`, without the `excluded` paths,
    /// and computes its canonical digest.
    pub(crate) fn open(
        path: &Path,
        excluded: &[String],
        limits: &TreeLimits,
    ) -> Result<Self, TreeIdentityError> {
        let root = scan::open_directory(path)?;
        let entries = scan::scan_tree_without(&root, excluded, limits)?;
        let tree_sha256 = archive::emit_tree::<io::Sink>(&root, &entries, None)?;
        let files = entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::File { .. }))
            .count() as u64;

        Ok(Self {
            root,
            entries,
            tree_sha256,
            files,
        })
    }

    /// Canonical digest of the tree.
    pub(crate) fn tree_sha256(&self) -> &str {
        &self.tree_sha256
    }

    /// Regular files in the tree.
    pub(crate) fn files(&self) -> u64 {
        self.files
    }

    /// Whether `path` names a regular file in the tree.
    pub(crate) fn contains_file(&self, path: &str) -> bool {
        self.entries
            .binary_search_by(|entry| entry.path.as_bytes().cmp(path.as_bytes()))
            .is_ok_and(|index| matches!(self.entries[index].kind, EntryKind::File { .. }))
    }

    /// Writes the tree as an archive that starts with `leading`.
    ///
    /// Refuses a tree that already has an entry at the leading member's path,
    /// ignoring ASCII case, and a tree that changed since it was digested.
    pub(crate) fn write_archive<W: Write>(
        &self,
        leading: &LeadingMember<'_>,
        out: W,
    ) -> Result<TreeArchiveIdentity, TreeIdentityError> {
        if let Some(reserved) = self
            .entries
            .iter()
            .find(|entry| entry.path.eq_ignore_ascii_case(leading.name))
        {
            return Err(TreeIdentityError::ReservedPath {
                path: reserved.path.clone(),
            });
        }

        let identity = archive::write_entries_after(&self.root, &self.entries, Some(leading), out)?;

        if identity.tree_sha256 == self.tree_sha256 {
            Ok(identity)
        } else {
            Err(TreeIdentityError::TreeChanged {
                expected: self.tree_sha256.clone(),
                actual: identity.tree_sha256,
            })
        }
    }
}
