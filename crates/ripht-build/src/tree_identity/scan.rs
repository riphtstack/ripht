//! Directory scanning through capability handles.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt as StdMetadataExt;
use std::path::Path;

use cap_fs_ext::DirExt;
use cap_std::ambient_authority;
use cap_std::fs::{Dir, FileType, FileTypeExt, MetadataExt};

use super::error::{TreeIdentityError, UnsupportedKind};
use super::path::{EntryKind, PathRegistry, TreeEntry, validate_component};
use super::{Budget, TreeLimits};

/// Mask of the mode bits that make a file executable.
pub(super) const EXECUTE_BITS: u32 = 0o111;

/// Opens `path` as a plain directory, refusing a symlink or a swapped inode.
pub(super) fn open_directory(path: &Path) -> Result<Dir, TreeIdentityError> {
    let before = fs::symlink_metadata(path)
        .map_err(|source| TreeIdentityError::io("inspect", path, source))?;

    if !before.is_dir() {
        return Err(TreeIdentityError::UnsafeRoot {
            path: path.to_path_buf(),
        });
    }

    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| TreeIdentityError::io("open", path, source))?;
    let opened = directory
        .dir_metadata()
        .map_err(|source| TreeIdentityError::io("inspect", path, source))?;

    if opened.dev() != StdMetadataExt::dev(&before) || opened.ino() != StdMetadataExt::ino(&before)
    {
        return Err(TreeIdentityError::UnsafeRoot {
            path: path.to_path_buf(),
        });
    }

    Ok(directory)
}

/// Classifies a file type that is neither a regular file nor a directory.
pub(super) fn unsupported_kind(file_type: &FileType) -> UnsupportedKind {
    if file_type.is_symlink() {
        UnsupportedKind::Symlink
    } else if file_type.is_block_device() {
        UnsupportedKind::BlockDevice
    } else if file_type.is_char_device() {
        UnsupportedKind::CharacterDevice
    } else if file_type.is_fifo() {
        UnsupportedKind::Fifo
    } else if file_type.is_socket() {
        UnsupportedKind::Socket
    } else {
        UnsupportedKind::Unknown
    }
}

/// Lists every entry under `root` in ascending path order.
///
/// Accepts only directories and regular files with a single link, and
/// enforces `limits`. The root itself is not an entry.
pub(super) fn scan_tree(
    root: &Dir,
    limits: &TreeLimits,
) -> Result<Vec<TreeEntry>, TreeIdentityError> {
    let mut registry = PathRegistry::new();
    let mut budget = Budget::new(limits);
    let mut pending = vec![String::new()];

    while let Some(directory_path) = pending.pop() {
        let directory = open_scanned_directory(root, &directory_path)?;

        for name in sorted_names(&directory, &directory_path)? {
            let path = child_path(&directory_path, &name)?;
            let metadata = directory
                .symlink_metadata(&name)
                .map_err(|source| TreeIdentityError::io("inspect", &path, source))?;
            let file_type = metadata.file_type();

            if file_type.is_dir() {
                budget.admit(&path, None)?;
                registry.register(TreeEntry {
                    path: path.clone(),
                    kind: EntryKind::Directory,
                })?;
                pending.push(path);
            } else if file_type.is_file() && metadata.nlink() == 1 {
                budget.admit(&path, Some(metadata.len()))?;
                registry.register(TreeEntry {
                    path,
                    kind: EntryKind::File {
                        executable: metadata.mode() & EXECUTE_BITS != 0,
                        size: metadata.len(),
                    },
                })?;
            } else if file_type.is_file() {
                return Err(TreeIdentityError::UnsupportedEntry {
                    path,
                    kind: UnsupportedKind::HardLink,
                });
            } else {
                return Err(TreeIdentityError::UnsupportedEntry {
                    path,
                    kind: unsupported_kind(&file_type),
                });
            }
        }
    }

    Ok(registry.into_sorted())
}

fn open_scanned_directory(root: &Dir, path: &str) -> Result<Dir, TreeIdentityError> {
    let opened = if path.is_empty() {
        root.try_clone()
    } else {
        root.open_dir_nofollow(path)
    };

    opened.map_err(|source| TreeIdentityError::io("open", path, source))
}

fn sorted_names(directory: &Dir, path: &str) -> Result<Vec<OsString>, TreeIdentityError> {
    let mut names = directory
        .entries()
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(|source| TreeIdentityError::io("read", path, source))?;

    names.sort();

    Ok(names)
}

fn child_path(parent: &str, name: &OsStr) -> Result<String, TreeIdentityError> {
    match validate_component(name.as_bytes()) {
        Ok(component) if parent.is_empty() => Ok(component.to_owned()),
        Ok(component) => Ok(format!("{parent}/{component}")),
        Err(reason) => Err(TreeIdentityError::InvalidPath {
            path: if parent.is_empty() {
                name.to_string_lossy().into_owned()
            } else {
                format!("{parent}/{}", name.to_string_lossy())
            },
            reason,
        }),
    }
}
