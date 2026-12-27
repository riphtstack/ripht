//! Directory traversal using `cap-std` directory handles without following
//! symlinks or reparse points.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as StdMetadataExt;
use std::path::Path;

#[cfg(windows)]
use super::error::PathRefusal;
use cap_fs_ext::DirExt;
use cap_std::ambient_authority;
#[cfg(windows)]
use cap_std::fs::{Dir, FileType};
#[cfg(unix)]
use cap_std::fs::{Dir, FileType, FileTypeExt, MetadataExt};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt as _;
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use super::error::{TreeIdentityError, UnsupportedKind};
use super::parent::ParentDirectory;
use super::path::{EntryKind, PathRegistry, TreeEntry, validate_component};
use super::{Budget, TreeLimits};

/// Mask of the mode bits that make a file executable.
pub(super) const EXECUTE_BITS: u32 = 0o111;

/// Opens `path` as a plain directory, refusing a symlink or a swapped inode.
#[cfg(unix)]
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

/// Opens `path` as a plain directory, refusing a link, a reparse point, or a
/// directory swapped while it was opened.
#[cfg(windows)]
pub(super) fn open_directory(path: &Path) -> Result<Dir, TreeIdentityError> {
    let before = fs::symlink_metadata(path)
        .map_err(|source| TreeIdentityError::io("inspect", path, source))?;

    if !before.is_dir() || is_reparse_point(before.file_attributes()) {
        return Err(TreeIdentityError::UnsafeRoot {
            path: path.to_path_buf(),
        });
    }

    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| TreeIdentityError::io("open", path, source))?;

    if !crate::windows_file::path_names_opened(path, &directory)
        .map_err(|source| TreeIdentityError::io("inspect", path, source))?
    {
        return Err(TreeIdentityError::UnsafeRoot {
            path: path.to_path_buf(),
        });
    }

    Ok(directory)
}

#[cfg(windows)]
fn is_reparse_point(attributes: u32) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Whether Windows treats the file at `path` as executable.
#[cfg(windows)]
fn is_windows_executable(path: &str) -> bool {
    path.len() >= 4 && path.as_bytes()[path.len() - 4..].eq_ignore_ascii_case(b".exe")
}

/// Classifies a file type that is neither a regular file nor a directory.
#[cfg(unix)]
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

/// Classifies a file type that is neither a regular file nor a directory.
#[cfg(windows)]
pub(super) fn unsupported_kind(file_type: &FileType) -> UnsupportedKind {
    if file_type.is_symlink() {
        UnsupportedKind::Symlink
    } else {
        UnsupportedKind::Unknown
    }
}

/// Lists every entry under `root` in ascending path order.
pub(super) fn scan_tree(
    root: &Dir,
    limits: &TreeLimits,
) -> Result<Vec<TreeEntry>, TreeIdentityError> {
    scan_tree_without(root, &[], limits)
}

/// Lists the entries under `root` in ascending path order, leaving out each
/// `excluded` path and everything under it.
///
/// Accepts only directories and regular files with a single link, and
/// enforces `limits`. The root itself is not an entry.
#[cfg(unix)]
pub(super) fn scan_tree_without(
    root: &Dir,
    excluded: &[String],
    limits: &TreeLimits,
) -> Result<Vec<TreeEntry>, TreeIdentityError> {
    let mut registry = PathRegistry::new();
    let mut budget = Budget::new(limits);
    let mut parents = ParentDirectory::under(root);
    let mut pending = vec![String::new()];

    while let Some(directory_path) = pending.pop() {
        let directory = open_scanned_directory(root, &mut parents, &directory_path)?;

        for name in sorted_names(&directory, &directory_path)? {
            let path = child_path(&directory_path, &name)?;

            if excluded.contains(&path) {
                continue;
            }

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

/// Lists the entries under `root` in ascending path order, leaving out each
/// `excluded` path and everything under it.
///
/// Accepts only directories and regular files with a single link and no
/// reparse point, and enforces `limits`. A file is executable when its name
/// ends in `.exe`. The root itself is not an entry.
#[cfg(windows)]
pub(super) fn scan_tree_without(
    root: &Dir,
    excluded: &[String],
    limits: &TreeLimits,
) -> Result<Vec<TreeEntry>, TreeIdentityError> {
    use cap_fs_ext::MetadataExt as _;
    use cap_std::fs::MetadataExt as _;

    let mut registry = PathRegistry::new();
    let mut budget = Budget::new(limits);
    let mut parents = ParentDirectory::under(root);
    let mut pending = vec![String::new()];

    while let Some(directory_path) = pending.pop() {
        let directory = open_scanned_directory(root, &mut parents, &directory_path)?;

        for name in sorted_names(&directory, &directory_path)? {
            let path = child_path(&directory_path, &name)?;

            if excluded.contains(&path) {
                continue;
            }

            let metadata = directory
                .symlink_metadata(&name)
                .map_err(|source| TreeIdentityError::io("inspect", &path, source))?;
            let file_type = metadata.file_type();

            if is_reparse_point(metadata.file_attributes()) {
                return Err(TreeIdentityError::UnsupportedEntry {
                    path,
                    kind: unsupported_kind(&file_type),
                });
            } else if file_type.is_dir() {
                budget.admit(&path, None)?;
                registry.register(TreeEntry {
                    path: path.clone(),
                    kind: EntryKind::Directory,
                })?;
                pending.push(path);
            } else if file_type.is_file() && metadata.nlink() == 1 {
                budget.admit(&path, Some(metadata.len()))?;
                let executable = is_windows_executable(&path);
                registry.register(TreeEntry {
                    path,
                    kind: EntryKind::File {
                        executable,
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

fn open_scanned_directory(
    root: &Dir,
    parents: &mut ParentDirectory<'_>,
    path: &str,
) -> Result<Dir, TreeIdentityError> {
    let opened = if path.is_empty() {
        root.try_clone()
    } else {
        parents
            .of(path)
            .and_then(|(parent, name)| parent.open_dir_nofollow(name))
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

#[cfg(unix)]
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

#[cfg(windows)]
fn child_path(parent: &str, name: &OsStr) -> Result<String, TreeIdentityError> {
    let validated = match name.to_str() {
        Some(text) => validate_component(text.as_bytes()),
        None => Err(PathRefusal::NonUtf8),
    };

    match validated {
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
