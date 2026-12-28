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
use cap_std::fs::{Dir, File, Metadata, MetadataExt as _, OpenOptions, OpenOptionsExt as _};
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
    Ok(file_id(&open_for_identity(parent, name)?)? == file_id(opened)?)
}

fn open_for_identity(parent: &Dir, name: impl AsRef<Path>) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .access_mode(0)
        .follow(FollowSymlinks::No)
        .custom_flags(IDENTITY_FLAGS);

    parent.open_with(name, &options)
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

/// Opens `name` in `parent`, trying again while another program holds the file.
/// A file this user may not open is refused at once.
pub(crate) fn open_file(
    parent: &Dir,
    name: impl AsRef<Path>,
    options: &OpenOptions,
) -> io::Result<File> {
    let name = name.as_ref();

    for _ in 1..HELD_ATTEMPTS {
        match parent.open_with(name, options) {
            Err(error) if is_held(&error) && !is_refused(parent, name, options) => {
                thread::sleep(HELD_BACKOFF);
            }
            result => return result,
        }
    }

    parent.open_with(name, options)
}

/// Whether this user may not open `name`. Windows reports a file that is being
/// deleted with the same error, but then refuses to open it for its identity too.
fn is_refused(parent: &Dir, name: &Path, options: &OpenOptions) -> bool {
    let Ok(file) = open_for_identity(parent, name) else {
        return false;
    };

    parent
        .open_with(name, options)
        .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        && names_opened(parent, name, &file).unwrap_or(false)
}

/// Renames `from` to `to` in `directory`, trying again while another program
/// holds either file.
pub(crate) fn rename_file(directory: &Dir, from: &str, to: &str) -> io::Result<()> {
    for _ in 1..HELD_ATTEMPTS {
        match directory.rename(from, directory, to) {
            Err(error) if is_held(&error) => thread::sleep(HELD_BACKOFF),
            result => return result,
        }
    }

    directory.rename(from, directory, to)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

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

    #[test]
    fn a_file_the_user_may_not_open_is_refused_at_once() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("worker.exe");
        fs::write(&path, "worker").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions.clone()).unwrap();
        let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        let started = Instant::now();

        let error = open_file(&parent, "worker.exe", OpenOptions::new().write(true)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(started.elapsed() < HELD_BACKOFF * HELD_ATTEMPTS / 2);

        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "the test removes its read-only file"
        )]
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).unwrap();
    }

    #[test]
    fn a_file_another_program_holds_opens_once_it_is_released() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("worker.exe");
        fs::write(&path, "worker").unwrap();
        let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let mut options = OpenOptions::new();
        options.read(true);
        assert!(is_held(
            &parent.open_with("worker.exe", &options).unwrap_err()
        ));

        thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(HELD_BACKOFF * 2);
                drop(held);
            });

            open_file(&parent, "worker.exe", &options).unwrap();
        });
    }
}
