//! Relative-path validation and ASCII case-insensitive collision detection for
//! tree entries.

use std::collections::HashMap;

use super::error::{PathRefusal, TreeIdentityError};

/// One listed directory or regular file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TreeEntry {
    /// Relative path, `/` separated, without leading or trailing `/`.
    pub(crate) path: String,
    /// What the path names.
    pub(crate) kind: EntryKind,
}

/// Kind of a [`TreeEntry`], with the attributes that enter the digest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EntryKind {
    /// A directory.
    Directory,
    /// A regular file.
    File {
        /// Whether any execute bit (`0o111`) is set.
        executable: bool,
        /// Content length in bytes.
        size: u64,
    },
}

/// Number of components in a validated relative path.
pub(super) fn depth(path: &str) -> usize {
    path.bytes().filter(|byte| *byte == b'/').count() + 1
}

/// Validates one path component and returns it as text.
pub(super) fn validate_component(component: &[u8]) -> Result<&str, PathRefusal> {
    if component.is_empty() {
        return Err(PathRefusal::EmptyComponent);
    }

    if component == b"." {
        return Err(PathRefusal::CurrentDirectory);
    }

    if component == b".." {
        return Err(PathRefusal::ParentDirectory);
    }

    if component.contains(&0) {
        return Err(PathRefusal::Nul);
    }

    if component.contains(&b'\\') {
        return Err(PathRefusal::Backslash);
    }

    let text = std::str::from_utf8(component).map_err(|_| PathRefusal::NonUtf8)?;

    if !text.is_ascii() {
        return Err(PathRefusal::NonAscii);
    }

    Ok(text)
}

/// Validates an archive entry path and returns the normalized relative path.
///
/// One trailing `/` is accepted on directory entries only.
pub(super) fn parse_archive_path(
    bytes: &[u8],
    directory: bool,
) -> Result<String, TreeIdentityError> {
    let refuse = |reason| TreeIdentityError::InvalidPath {
        path: String::from_utf8_lossy(bytes).into_owned(),
        reason,
    };

    if bytes.is_empty() {
        return Err(refuse(PathRefusal::Empty));
    }

    if bytes[0] == b'/' {
        return Err(refuse(PathRefusal::Absolute));
    }

    let body = match bytes.strip_suffix(b"/") {
        Some(stripped) if directory => stripped,
        _ => bytes,
    };
    let mut path = String::with_capacity(body.len());

    for (index, component) in body.split(|byte| *byte == b'/').enumerate() {
        let component = validate_component(component).map_err(refuse)?;

        if index > 0 {
            path.push('/');
        }

        path.push_str(component);
    }

    Ok(path)
}

/// Every entry listed so far, keyed by ASCII-lowercased path.
///
/// Rejects duplicates, case collisions, and entries whose parent directory
/// was not listed earlier.
pub(super) struct PathRegistry {
    entries: HashMap<String, TreeEntry>,
}

impl PathRegistry {
    pub(super) fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    pub(super) fn register(&mut self, entry: TreeEntry) -> Result<(), TreeIdentityError> {
        let key = entry.path.to_ascii_lowercase();

        if let Some(existing) = self.entries.get(&key) {
            return Err(if existing.path == entry.path {
                TreeIdentityError::DuplicateEntry { path: entry.path }
            } else {
                TreeIdentityError::CaseCollision {
                    path: entry.path,
                    existing: existing.path.clone(),
                }
            });
        }

        if let Some((parent, _)) = entry.path.rsplit_once('/') {
            match self.entries.get(&parent.to_ascii_lowercase()) {
                Some(listed) if listed.path != parent => {
                    return Err(TreeIdentityError::CaseCollision {
                        path: entry.path,
                        existing: listed.path.clone(),
                    });
                }
                Some(listed) if listed.kind == EntryKind::Directory => {}
                _ => return Err(TreeIdentityError::MissingParent { path: entry.path }),
            }
        }

        self.entries.insert(key, entry);

        Ok(())
    }

    /// Entries in ascending byte-wise path order.
    pub(super) fn into_sorted(self) -> Vec<TreeEntry> {
        let mut entries: Vec<TreeEntry> = self.entries.into_values().collect();

        entries.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));

        entries
    }
}
