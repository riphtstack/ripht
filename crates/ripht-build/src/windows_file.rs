//! Windows file-identity helpers (`FILE_ID_INFO`) and short retries when
//! antivirus or another handle briefly holds a freshly copied file.

use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::thread;
use std::time::Duration;

use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
use cap_std::fs::{Dir, Metadata, MetadataExt as _, OpenOptions, OpenOptionsExt as _};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FileIdInfo,
    GetFileInformationByHandleEx,
};

/// Opens a file or directory for its identity alone, without following a
/// reparse point.
const IDENTITY_FLAGS: u32 = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;

/// Attempts at an operation Windows refuses while another program holds the file.
///
/// Measured on Windows 11 with Defender real-time protection on: a freshly
/// copied 35 MB executable was never refused across 72 opens and renames, and
/// the scan held the first exclusive open for 320 to 430 ms. 50 attempts 100 ms
/// apart cover ten times the longest hold.
const HELD_ATTEMPTS: u32 = 50;
const HELD_BACKOFF: Duration = Duration::from_millis(100);

/// What one file's metadata records at a moment: its volume serial number and
/// file index, which stand for a device and an inode, its size, link count,
/// attributes and last write time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileSnapshot {
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) length: u64,
    links: u64,
    attributes: u32,
    last_write: u64,
}

/// The snapshot of `metadata`, which must have been read through an open handle.
pub(crate) fn snapshot(metadata: &Metadata) -> FileSnapshot {
    FileSnapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        attributes: metadata.file_attributes(),
        last_write: metadata.last_write_time(),
    }
}

/// The metadata of `path` itself, a reparse point included.
pub(crate) fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(IDENTITY_FLAGS)
        .open(path)?;

    Metadata::from_file(&file)
}

/// The metadata of the file `file` is open on, with its volume serial number,
/// file index and link count.
pub(crate) fn file_metadata(file: &fs::File) -> io::Result<Metadata> {
    Metadata::from_file(file)
}

/// Opens `path` for reading without following a reparse point it names.
pub(crate) fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Whether `metadata` describes a regular file with one link.
pub(crate) fn is_single_regular_file(metadata: &Metadata) -> bool {
    metadata.is_file() && !metadata.file_type().is_symlink() && metadata.nlink() == 1
}

/// The volume serial number and 128-bit file id that name one file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileId {
    volume: u64,
    file: [u8; 16],
}

/// The identity of the file or directory `handle` is open on.
pub(crate) fn file_id(handle: &impl AsRawHandle) -> io::Result<FileId> {
    let mut info = MaybeUninit::<FILE_ID_INFO>::uninit();

    // SAFETY: `handle` stays open for the call, and `info` is writable storage
    // of the size passed.
    let succeeded = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            FileIdInfo,
            info.as_mut_ptr().cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };

    if succeeded == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: the call succeeded, so it filled every field of `info`.
    let info = unsafe { info.assume_init() };

    Ok(FileId {
        volume: info.VolumeSerialNumber,
        file: info.FileId.Identifier,
    })
}

/// Whether `name` in `parent` is the file or directory `opened` holds.
pub(crate) fn names_opened(
    parent: &Dir,
    name: impl AsRef<Path>,
    opened: &impl AsRawHandle,
) -> io::Result<bool> {
    let mut options = OpenOptions::new();
    options
        .access_mode(0)
        .follow(FollowSymlinks::No)
        .custom_flags(IDENTITY_FLAGS);
    let named = parent.open_with(name, &options)?;

    Ok(file_id(&named)? == file_id(opened)?)
}

/// Whether `path` names the file or directory `opened` holds.
pub(crate) fn path_names_opened(path: &Path, opened: &impl AsRawHandle) -> io::Result<bool> {
    let named = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(IDENTITY_FLAGS)
        .open(path)?;

    Ok(file_id(&named)? == file_id(opened)?)
}

/// Whether Windows refused an operation because another handle holds the file:
/// `ERROR_ACCESS_DENIED` or `ERROR_SHARING_VIOLATION`.
pub(crate) fn is_held(error: &io::Error) -> bool {
    matches!(
        error
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok()),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
    )
}

/// Runs `operation`, trying again while another program holds the file.
pub(crate) fn retry_while_held<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 1..HELD_ATTEMPTS {
        match operation() {
            Err(error) if is_held(&error) => thread::sleep(HELD_BACKOFF),
            result => return result,
        }
    }

    operation()
}

#[cfg(test)]
mod tests {
    use cap_std::ambient_authority;

    use super::*;

    #[test]
    fn a_name_matches_only_the_directory_its_handle_holds() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("first")).unwrap();
        fs::create_dir(root.path().join("second")).unwrap();
        let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        let first = parent.open_dir("first").unwrap();

        assert!(names_opened(&parent, "first", &first).unwrap());
        assert!(!names_opened(&parent, "second", &first).unwrap());
        assert!(path_names_opened(&root.path().join("first"), &first).unwrap());
        assert!(!path_names_opened(&root.path().join("second"), &first).unwrap());
    }
}
