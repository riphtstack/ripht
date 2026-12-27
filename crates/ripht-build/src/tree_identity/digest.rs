//! Streaming SHA-256 hasher for the `ripht.tree.v1` canonical directory digest.
//!
//! See the parent module docs for the exact field encoding.

use sha2::{Digest, Sha256};

use super::path::{EntryKind, TreeEntry};

/// Schema tag that starts every canonical digest stream.
pub(super) const TREE_SCHEMA_TAG: &[u8] = b"ripht.tree.v1";

const DIRECTORY_KIND: u8 = b'd';
const FILE_KIND: u8 = b'f';

/// Hashes entries in the order they are given; the caller sorts them.
pub(super) struct TreeHasher {
    digest: Sha256,
}

impl TreeHasher {
    pub(super) fn new() -> Self {
        let mut digest = Sha256::new();

        digest.update((TREE_SCHEMA_TAG.len() as u64).to_be_bytes());
        digest.update(TREE_SCHEMA_TAG);

        Self { digest }
    }

    /// Hashes an entry's fields. A file's `size` content bytes must follow
    /// through [`TreeHasher::content`].
    pub(super) fn begin_entry(&mut self, entry: &TreeEntry) {
        let (kind, executable, size) = match entry.kind {
            EntryKind::Directory => (DIRECTORY_KIND, false, 0),
            EntryKind::File { executable, size } => (FILE_KIND, executable, size),
        };

        self.digest.update([kind]);
        self.digest.update((entry.path.len() as u64).to_be_bytes());
        self.digest.update(entry.path.as_bytes());
        self.digest.update([u8::from(executable)]);
        self.digest.update(size.to_be_bytes());
    }

    pub(super) fn content(&mut self, bytes: &[u8]) {
        self.digest.update(bytes);
    }

    pub(super) fn finish(self) -> String {
        format!("{:x}", self.digest.finalize())
    }
}
