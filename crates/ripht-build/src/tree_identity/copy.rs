//! Validated directory tree copy into an empty destination directory.
//!
//! Scans the source under configured limits first, rejecting symlinks, hard
//! links, special files, and unsafe names before creating any destination file,
//! and normalizes permissions (`0755` / `0644`) so the copy preserves the
//! source's canonical tree hash.

use std::fs;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, MetadataExt, OpenOptions, OpenOptionsExt};

use super::TreeLimits;
use super::archive::{DIRECTORY_MODE, EXECUTABLE_MODE, FILE_MODE};
use super::error::TreeIdentityError;
use super::path::{EntryKind, TreeEntry};
use super::scan::{self, EXECUTE_BITS};

/// Copies the tree at `source` into the empty directory `destination`.
///
/// The source is scanned first under `limits`, so a symbolic link, hard link,
/// device, invalid name, or oversized tree is refused before anything is written.
/// Files are created with mode `0644`, or `0755` when the source is executable,
/// and directories with `0755`, so the copy has the source's canonical digest.
pub(crate) fn copy_tree(
    source: &Path,
    destination: &Path,
    limits: &TreeLimits,
) -> Result<(), TreeIdentityError> {
    let root = scan::open_directory(source)?;
    let entries = scan::scan_tree(&root, limits)?;
    let target = scan::open_directory(destination)?;
    let occupied = target
        .entries()
        .map_err(|error| TreeIdentityError::io("read", destination, error))?
        .next()
        .is_some();

    if occupied {
        return Err(TreeIdentityError::DestinationNotEmpty {
            path: destination.to_path_buf(),
        });
    }

    for entry in &entries {
        match entry.kind {
            EntryKind::Directory => {
                crate::directory_sync::create_directory(
                    &target,
                    Path::new(&entry.path),
                    DIRECTORY_MODE,
                )
                .map_err(|error| TreeIdentityError::io("create", &entry.path, error))?;
            }
            EntryKind::File { executable, size } => {
                copy_file(&root, &target, entry, executable, size)?;
            }
        }
    }

    Ok(())
}

#[cfg(unix)]
fn copy_file(
    root: &Dir,
    target: &Dir,
    entry: &TreeEntry,
    executable: bool,
    size: u64,
) -> Result<(), TreeIdentityError> {
    let changed = || TreeIdentityError::ChangedDuringRead {
        path: entry.path.clone(),
    };
    let mode = if executable {
        EXECUTABLE_MODE
    } else {
        FILE_MODE
    };
    let mut read = OpenOptions::new();

    read.read(true).follow(FollowSymlinks::No);

    let mut input = root
        .open_with(&entry.path, &read)
        .map_err(|error| TreeIdentityError::io("open", &entry.path, error))?;
    let metadata = input
        .metadata()
        .map_err(|error| TreeIdentityError::io("inspect", &entry.path, error))?;

    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.len() != size
        || (metadata.mode() & EXECUTE_BITS != 0) != executable
    {
        return Err(changed());
    }

    let mut write = OpenOptions::new();

    write
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No)
        .mode(mode);

    let mut output = target
        .open_with(&entry.path, &write)
        .map_err(|error| TreeIdentityError::io("create", &entry.path, error))?;
    let copied = io::copy(&mut Read::by_ref(&mut input).take(size), &mut output)
        .map_err(|error| TreeIdentityError::io("copy", &entry.path, error))?;
    let mut probe = [0_u8; 1];
    let grown = input
        .read(&mut probe)
        .map_err(|error| TreeIdentityError::io("read", &entry.path, error))?;

    if copied != size || grown != 0 {
        return Err(changed());
    }

    output
        .into_std()
        .set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|error| TreeIdentityError::io("chmod", &entry.path, error))
}

/// Copies one file. Windows files carry no mode, and the executable flag follows
/// the name, so the copy has the source's canonical digest without one.
#[cfg(windows)]
fn copy_file(
    root: &Dir,
    target: &Dir,
    entry: &TreeEntry,
    _executable: bool,
    size: u64,
) -> Result<(), TreeIdentityError> {
    use cap_fs_ext::MetadataExt as _;

    let changed = || TreeIdentityError::ChangedDuringRead {
        path: entry.path.clone(),
    };
    let mut read = OpenOptions::new();

    read.read(true).follow(FollowSymlinks::No);

    let mut input = crate::windows_file::retry_while_held(|| root.open_with(&entry.path, &read))
        .map_err(|error| TreeIdentityError::io("open", &entry.path, error))?;
    let metadata = input
        .metadata()
        .map_err(|error| TreeIdentityError::io("inspect", &entry.path, error))?;

    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() != size {
        return Err(changed());
    }

    let mut write = OpenOptions::new();

    write
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);

    let mut output = target
        .open_with(&entry.path, &write)
        .map_err(|error| TreeIdentityError::io("create", &entry.path, error))?;
    let copied = io::copy(&mut Read::by_ref(&mut input).take(size), &mut output)
        .map_err(|error| TreeIdentityError::io("copy", &entry.path, error))?;
    let mut probe = [0_u8; 1];
    let grown = input
        .read(&mut probe)
        .map_err(|error| TreeIdentityError::io("read", &entry.path, error))?;

    if copied != size || grown != 0 {
        return Err(changed());
    }

    Ok(())
}
