//! Safe directory creation, recursive `fsync`, and read-only tree validation
//! without following symlinks or hard links.
//!
//! Used by [`BuildStore`](crate::BuildStore), license ingestion, and static PHP
//! prefix materialization to flush newly written files to disk and verify that
//! a directory tree contains only plain directories and single-link regular
//! files.

use std::ffi::OsStr;
#[cfg(unix)]
use std::fs::OpenOptions as StdOpenOptions;
use std::fs::{self, File};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[cfg(windows)]
use cap_fs_ext::MetadataExt as _;
#[cfg(any(unix, windows))]
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
#[cfg(unix)]
use cap_std::fs::MetadataExt as _;
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt as _;
use cap_std::fs::{Dir, Metadata, OpenOptions};
#[cfg(unix)]
use cap_std::fs::{DirBuilder, DirBuilderExt};
use thiserror::Error;

const MAX_TREE_DEPTH: usize = 256;
const MAX_TREE_ENTRIES: usize = 250_000;

#[derive(Debug, Error)]
pub(crate) enum DirectorySyncError {
    #[error("unsafe directory tree entry {path}: {reason}")]
    Unsafe { path: PathBuf, reason: &'static str },

    #[error("failed to {operation} {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Snapshot {
    device: u64,
    inode: u64,
    length: u64,
    links: u64,
    mode: u32,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

/// A read-only descriptor of `directory` itself. Linux opens a cap-std
/// directory `O_PATH`, which `fsync`, `fchmod` and `flock` refuse.
#[cfg(not(windows))]
pub(crate) fn readable_directory(directory: &Dir) -> io::Result<File> {
    directory
        .open_with(".", OpenOptions::new().read(true))
        .map(cap_std::fs::File::into_std)
}

/// A duplicate of `directory`'s own handle.
#[cfg(windows)]
pub(crate) fn readable_directory(directory: &Dir) -> io::Result<File> {
    directory.try_clone().map(Dir::into_std_file)
}

/// Creates `path` beneath `parent` as a directory whose mode is exactly `mode`.
///
/// The mode is set through a descriptor opened from `parent` for reading,
/// without following a symlink at `path`. Opening needs owner read on the new
/// directory, not search, so a umask that removes owner read refuses the
/// directory. Linux's `O_PATH` needs no permission, but `fchmod` refuses it and
/// `fchmodat` cannot refuse a symlink.
#[cfg(unix)]
pub(crate) fn create_directory(parent: &Dir, path: &Path, mode: u32) -> io::Result<()> {
    parent.create_dir_with(path, DirBuilder::new().mode(mode))?;
    // `mkdir` narrows the mode by the umask.
    set_directory_mode(parent, path, mode)
}

/// Creates `path` beneath `parent`. Windows directories carry no mode.
#[cfg(windows)]
pub(crate) fn create_directory(parent: &Dir, path: &Path, _mode: u32) -> io::Result<()> {
    parent.create_dir(path)
}

#[cfg(unix)]
fn set_directory_mode(parent: &Dir, path: &Path, mode: u32) -> io::Result<()> {
    parent
        .open_with(
            path,
            OpenOptions::new()
                .read(true)
                .follow(FollowSymlinks::No)
                .custom_flags(libc::O_DIRECTORY),
        )?
        .into_std()
        .set_permissions(fs::Permissions::from_mode(mode))
}

pub(crate) fn open_syncable_directory(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        StdOpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    }

    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

#[cfg(not(windows))]
pub(crate) fn sync_directory(directory: &Dir, path: &Path) -> Result<(), DirectorySyncError> {
    let expected = snapshot(
        &directory
            .dir_metadata()
            .map_err(|source| io_error("inspect opened directory", path, source))?,
    );
    let name = path
        .file_name()
        .ok_or_else(|| unsafe_entry(path, "directory must have a normal final component"))?;
    let parent_path = path
        .parent()
        .ok_or_else(|| unsafe_entry(path, "directory must have a parent"))?;
    let parent = Dir::open_ambient_dir(parent_path, ambient_authority())
        .map_err(|source| io_error("open parent directory", parent_path, source))?;
    verify_directory(&parent, name, path, expected)?;

    let syncable = open_syncable_directory(path)
        .map_err(|source| io_error("open syncable directory", path, source))?;
    let opened = syncable
        .metadata()
        .map_err(|source| io_error("inspect syncable directory", path, source))?;
    if !opened.is_dir() || snapshot_std(&opened) != expected {
        return Err(unsafe_entry(
            path,
            "directory changed while opening it for synchronization",
        ));
    }
    syncable
        .sync_all()
        .map_err(|source| io_error("sync directory", path, source))?;
    let synchronized = syncable
        .metadata()
        .map_err(|source| io_error("reinspect synchronized directory", path, source))?;
    if !synchronized.is_dir() || snapshot_std(&synchronized) != expected {
        return Err(unsafe_entry(path, "directory changed while synchronizing"));
    }
    verify_directory(&parent, name, path, expected)
}

/// Windows has no directory sync.
#[cfg(windows)]
pub(crate) fn sync_directory(_directory: &Dir, _path: &Path) -> Result<(), DirectorySyncError> {
    Ok(())
}

pub(crate) fn sync_tree(path: &Path) -> Result<(), DirectorySyncError> {
    walk_tree(path, true, false)
}

pub(crate) fn ensure_safe_tree(path: &Path) -> Result<(), DirectorySyncError> {
    walk_tree(path, false, false)
}

#[cfg(any(unix, windows))]
pub(crate) fn ensure_read_only_tree(path: &Path) -> Result<(), DirectorySyncError> {
    walk_tree(path, false, true)
}

fn walk_tree(
    path: &Path,
    synchronize: bool,
    require_read_only: bool,
) -> Result<(), DirectorySyncError> {
    walk_tree_with_limits(
        path,
        synchronize,
        require_read_only,
        MAX_TREE_ENTRIES,
        MAX_TREE_DEPTH,
    )
}

fn walk_tree_with_limits(
    path: &Path,
    synchronize: bool,
    require_read_only: bool,
    max_entries: usize,
    max_depth: usize,
) -> Result<(), DirectorySyncError> {
    let before =
        fs::symlink_metadata(path).map_err(|source| io_error("inspect directory", path, source))?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(unsafe_entry(path, "root must be a non-symlink directory"));
    }

    let directory = Dir::open_ambient_dir(path, ambient_authority())
        .map_err(|source| io_error("open directory", path, source))?;
    let expected = snapshot(
        &directory
            .dir_metadata()
            .map_err(|source| io_error("inspect opened directory", path, source))?,
    );
    #[cfg(unix)]
    if require_read_only && before.mode() & 0o222 != 0 {
        return Err(unsafe_entry(path, "directory must be read-only"));
    }
    let after = fs::symlink_metadata(path)
        .map_err(|source| io_error("reinspect directory", path, source))?;
    if after.file_type().is_symlink()
        || !after.is_dir()
        || snapshot_std(&before) != expected
        || snapshot_std(&after) != expected
    {
        return Err(unsafe_entry(path, "root changed while opening"));
    }
    #[cfg(windows)]
    if !crate::windows_file::path_names_opened(path, &directory)
        .map_err(|source| io_error("reinspect directory", path, source))?
    {
        return Err(unsafe_entry(path, "root changed while opening"));
    }

    let mut budget = TreeBudget {
        remaining_entries: max_entries,
        max_depth,
    };
    walk_open_tree(
        &directory,
        path,
        synchronize,
        require_read_only,
        0,
        &mut budget,
    )?;

    let current = fs::symlink_metadata(path)
        .map_err(|source| io_error("reinspect directory", path, source))?;
    if current.file_type().is_symlink() || snapshot_std(&current) != expected {
        return Err(unsafe_entry(path, "root changed while synchronizing"));
    }
    #[cfg(windows)]
    if !crate::windows_file::path_names_opened(path, &directory)
        .map_err(|source| io_error("reinspect directory", path, source))?
    {
        return Err(unsafe_entry(path, "root changed while synchronizing"));
    }

    Ok(())
}

#[cfg(unix)]
fn walk_open_tree(
    directory: &Dir,
    path: &Path,
    synchronize: bool,
    require_read_only: bool,
    depth: usize,
    budget: &mut TreeBudget,
) -> Result<(), DirectorySyncError> {
    if depth > budget.max_depth {
        return Err(unsafe_entry(path, "directory tree exceeds the depth limit"));
    }
    let mut names = Vec::new();
    for entry in directory
        .entries()
        .map_err(|source| io_error("read directory", path, source))?
    {
        if budget.remaining_entries == 0 {
            return Err(unsafe_entry(path, "directory tree exceeds the entry limit"));
        }
        budget.remaining_entries -= 1;
        names.push(
            entry
                .map_err(|source| io_error("read directory entry", path, source))?
                .file_name(),
        );
    }
    names.sort();

    for name in names {
        let child_path = path.join(&name);
        let before = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error("inspect entry", &child_path, source))?;
        if before.file_type().is_symlink() {
            return Err(unsafe_entry(&child_path, "symbolic links are not allowed"));
        }
        #[cfg(unix)]
        if require_read_only && before.mode() & 0o222 != 0 {
            return Err(unsafe_entry(&child_path, "entry must be read-only"));
        }

        if before.is_dir() {
            let child = directory
                .open_dir_nofollow(&name)
                .map_err(|source| io_error("open directory", &child_path, source))?;
            let expected = snapshot(
                &child
                    .dir_metadata()
                    .map_err(|source| io_error("inspect opened directory", &child_path, source))?,
            );
            verify_directory(directory, &name, &child_path, expected)?;
            walk_open_tree(
                &child,
                &child_path,
                synchronize,
                require_read_only,
                depth + 1,
                budget,
            )?;
            verify_directory(directory, &name, &child_path, expected)?;
        } else if before.is_file() && before.nlink() == 1 {
            let expected = snapshot(&before);
            let mut options = OpenOptions::new();
            options.read(true).follow(FollowSymlinks::No);
            #[cfg(unix)]
            options.custom_flags(libc::O_NONBLOCK);
            let file = directory
                .open_with(&name, &options)
                .map(cap_std::fs::File::into_std)
                .map_err(|source| io_error("open file", &child_path, source))?;
            verify_file(directory, &name, &child_path, &file, expected)?;
            if synchronize {
                file.sync_all()
                    .map_err(|source| io_error("sync file", &child_path, source))?;
            }
            verify_file(directory, &name, &child_path, &file, expected)?;
        } else {
            return Err(unsafe_entry(
                &child_path,
                "entry must be a directory or single-link regular file",
            ));
        }
    }

    if synchronize {
        sync_directory(directory, path)
    } else {
        Ok(())
    }
}

/// Walks the tree as the Unix walk does. Directories carry no read-only state,
/// and a file is synced through a handle opened for writing, which
/// `FlushFileBuffers` requires.
#[cfg(windows)]
fn walk_open_tree(
    directory: &Dir,
    path: &Path,
    synchronize: bool,
    require_read_only: bool,
    depth: usize,
    budget: &mut TreeBudget,
) -> Result<(), DirectorySyncError> {
    if depth > budget.max_depth {
        return Err(unsafe_entry(path, "directory tree exceeds the depth limit"));
    }
    let mut names = Vec::new();
    for entry in directory
        .entries()
        .map_err(|source| io_error("read directory", path, source))?
    {
        if budget.remaining_entries == 0 {
            return Err(unsafe_entry(path, "directory tree exceeds the entry limit"));
        }
        budget.remaining_entries -= 1;
        names.push(
            entry
                .map_err(|source| io_error("read directory entry", path, source))?
                .file_name(),
        );
    }
    names.sort();

    for name in names {
        let child_path = path.join(&name);
        let before = directory
            .symlink_metadata(&name)
            .map_err(|source| io_error("inspect entry", &child_path, source))?;
        if before.file_type().is_symlink() || is_reparse_point(&before) {
            return Err(unsafe_entry(&child_path, "symbolic links are not allowed"));
        }

        if before.is_dir() {
            let child = directory
                .open_dir_nofollow(&name)
                .map_err(|source| io_error("open directory", &child_path, source))?;
            let expected = snapshot(
                &child
                    .dir_metadata()
                    .map_err(|source| io_error("inspect opened directory", &child_path, source))?,
            );
            verify_directory(directory, &name, &child_path, expected)?;
            verify_directory_id(directory, &name, &child_path, &child)?;
            walk_open_tree(
                &child,
                &child_path,
                synchronize,
                require_read_only,
                depth + 1,
                budget,
            )?;
            verify_directory(directory, &name, &child_path, expected)?;
            verify_directory_id(directory, &name, &child_path, &child)?;
        } else if before.is_file() && before.nlink() == 1 {
            if require_read_only && !before.permissions().readonly() {
                return Err(unsafe_entry(&child_path, "entry must be read-only"));
            }
            let expected = snapshot(&before);
            let mut options = OpenOptions::new();
            options
                .read(true)
                .write(synchronize)
                .follow(FollowSymlinks::No);
            let file =
                crate::windows_file::retry_while_held(|| directory.open_with(&name, &options))
                    .map(cap_std::fs::File::into_std)
                    .map_err(|source| io_error("open file", &child_path, source))?;
            verify_file(directory, &name, &child_path, &file, expected)?;
            if synchronize {
                file.sync_all()
                    .map_err(|source| io_error("sync file", &child_path, source))?;
            }
            verify_file(directory, &name, &child_path, &file, expected)?;
        } else {
            return Err(unsafe_entry(
                &child_path,
                "entry must be a directory or single-link regular file",
            ));
        }
    }

    Ok(())
}

#[cfg(windows)]
fn verify_directory_id(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    directory: &Dir,
) -> Result<(), DirectorySyncError> {
    if crate::windows_file::names_opened(parent, name, directory)
        .map_err(|source| io_error("reinspect directory", path, source))?
    {
        Ok(())
    } else {
        Err(unsafe_entry(path, "directory changed while synchronizing"))
    }
}

#[cfg(windows)]
fn is_reparse_point(metadata: &Metadata) -> bool {
    use cap_std::fs::MetadataExt as _;

    metadata.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
}

#[cfg(not(any(unix, windows)))]
fn walk_open_tree(
    _directory: &Dir,
    path: &Path,
    _synchronize: bool,
    _require_read_only: bool,
    _depth: usize,
    _budget: &mut TreeBudget,
) -> Result<(), DirectorySyncError> {
    Err(io_error(
        "walk directory tree",
        path,
        io::Error::from(io::ErrorKind::Unsupported),
    ))
}

struct TreeBudget {
    remaining_entries: usize,
    max_depth: usize,
}

fn verify_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    expected: Snapshot,
) -> Result<(), DirectorySyncError> {
    let current = parent
        .symlink_metadata(name)
        .map_err(|source| io_error("reinspect directory", path, source))?;
    if current.file_type().is_symlink() || !current.is_dir() || snapshot(&current) != expected {
        return Err(unsafe_entry(path, "directory changed while synchronizing"));
    }

    Ok(())
}

#[cfg(any(unix, windows))]
fn verify_file(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    file: &File,
    expected: Snapshot,
) -> Result<(), DirectorySyncError> {
    let opened = file
        .metadata()
        .map_err(|source| io_error("inspect opened file", path, source))?;
    let current = parent
        .symlink_metadata(name)
        .map_err(|source| io_error("reinspect file", path, source))?;
    if !opened.is_file()
        || current.file_type().is_symlink()
        || !current.is_file()
        || current.nlink() != 1
        || snapshot_std(&opened) != expected
        || snapshot(&current) != expected
    {
        return Err(unsafe_entry(path, "file changed while synchronizing"));
    }
    #[cfg(windows)]
    if !crate::windows_file::names_opened(parent, name, file)
        .map_err(|source| io_error("reinspect file", path, source))?
    {
        return Err(unsafe_entry(path, "file changed while synchronizing"));
    }

    Ok(())
}

#[cfg(unix)]
fn snapshot(metadata: &Metadata) -> Snapshot {
    Snapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        mode: metadata.mode(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

#[cfg(unix)]
fn snapshot_std(metadata: &fs::Metadata) -> Snapshot {
    Snapshot {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        links: metadata.nlink(),
        mode: metadata.mode(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

/// std exposes no file id on Windows, so the identity fields stay zero and each
/// identity check compares the volume serial number and file id of two handles.
/// The attributes stand in for the mode.
#[cfg(windows)]
fn snapshot(metadata: &Metadata) -> Snapshot {
    use cap_std::fs::MetadataExt as _;

    windows_snapshot(
        metadata.len(),
        metadata.file_attributes(),
        metadata.last_write_time(),
    )
}

#[cfg(windows)]
fn snapshot_std(metadata: &fs::Metadata) -> Snapshot {
    use std::os::windows::fs::MetadataExt as _;

    windows_snapshot(
        metadata.len(),
        metadata.file_attributes(),
        metadata.last_write_time(),
    )
}

#[cfg(windows)]
fn windows_snapshot(length: u64, attributes: u32, written: u64) -> Snapshot {
    Snapshot {
        device: 0,
        inode: 0,
        length,
        links: 0,
        mode: attributes,
        modified_seconds: written as i64,
        modified_nanoseconds: 0,
        changed_seconds: 0,
        changed_nanoseconds: 0,
    }
}

#[cfg(not(any(unix, windows)))]
fn snapshot(metadata: &Metadata) -> Snapshot {
    Snapshot {
        device: 0,
        inode: 0,
        length: metadata.len(),
        links: 1,
        mode: 0,
        modified_seconds: 0,
        modified_nanoseconds: 0,
        changed_seconds: 0,
        changed_nanoseconds: 0,
    }
}

#[cfg(not(any(unix, windows)))]
fn snapshot_std(metadata: &fs::Metadata) -> Snapshot {
    Snapshot {
        device: 0,
        inode: 0,
        length: metadata.len(),
        links: 1,
        mode: 0,
        modified_seconds: 0,
        modified_nanoseconds: 0,
        changed_seconds: 0,
        changed_nanoseconds: 0,
    }
}

fn unsafe_entry(path: &Path, reason: &'static str) -> DirectorySyncError {
    DirectorySyncError::Unsafe {
        path: path.to_path_buf(),
        reason,
    }
}

fn io_error(operation: &'static str, path: &Path, source: io::Error) -> DirectorySyncError {
    DirectorySyncError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    use tempfile::tempdir;

    use super::*;

    const UMASK_CHILD: &str = "RIPHT_BUILD_UMASK_CHILD";

    #[test]
    fn a_created_directory_ends_at_its_mode_under_a_umask_without_owner_search() {
        if std::env::var_os(UMASK_CHILD).is_none() {
            // The umask is process-wide, so the body runs alone in a child process.
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "directory_sync::tests::a_created_directory_ends_at_its_mode_under_a_umask_without_owner_search",
                    "--test-threads=1",
                ])
                .env(UMASK_CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);

            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&child.stderr)
            );

            return;
        }

        let root = tempdir().unwrap();
        let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        // SAFETY: `umask` only replaces the process file-creation mask.
        unsafe { libc::umask(0o177) };

        create_directory(&parent, Path::new("made"), 0o755).unwrap();

        let mode = fs::symlink_metadata(root.path().join("made"))
            .unwrap()
            .mode();

        assert_eq!(mode & 0o7777, 0o755);
    }

    #[test]
    fn setting_a_directory_mode_refuses_a_symlink_in_its_place() {
        let root = tempdir().unwrap();
        let real = root.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        symlink("real", root.path().join("link")).unwrap();
        let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();

        assert!(set_directory_mode(&parent, Path::new("link"), 0o755).is_err());
        assert_eq!(fs::metadata(&real).unwrap().mode() & 0o7777, 0o700);
    }

    #[test]
    fn synchronization_rejects_a_symlink() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("file"), b"safe").unwrap();
        symlink("file", root.path().join("alias")).unwrap();

        assert!(matches!(
            sync_tree(root.path()),
            Err(DirectorySyncError::Unsafe { .. })
        ));
    }

    #[test]
    fn synchronization_flushes_a_directory_tree() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("nested")).unwrap();
        fs::write(root.path().join("nested/file"), b"safe").unwrap();

        sync_tree(root.path()).unwrap();
    }

    #[test]
    fn synchronization_rejects_a_hard_link() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("file"), b"safe").unwrap();
        fs::hard_link(root.path().join("file"), root.path().join("alias")).unwrap();

        assert!(matches!(
            sync_tree(root.path()),
            Err(DirectorySyncError::Unsafe { .. })
        ));
    }

    #[test]
    fn synchronization_rejects_a_fifo_without_blocking() {
        let root = tempdir().unwrap();
        let fifo = root.path().join("fifo");
        let fifo_name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_name` is a live, NUL-terminated path and the mode is valid.
        assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);

        assert!(matches!(
            sync_tree(root.path()),
            Err(DirectorySyncError::Unsafe { .. })
        ));
    }

    #[test]
    fn traversal_rejects_more_entries_than_the_budget() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("one"), b"one").unwrap();
        fs::write(root.path().join("two"), b"two").unwrap();

        let error = walk_tree_with_limits(root.path(), false, false, 1, 8).unwrap_err();

        assert!(matches!(
            error,
            DirectorySyncError::Unsafe {
                reason: "directory tree exceeds the entry limit",
                ..
            }
        ));
    }

    #[test]
    fn traversal_rejects_more_levels_than_the_budget() {
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("one/two")).unwrap();

        let error = walk_tree_with_limits(root.path(), false, false, 8, 1).unwrap_err();

        assert!(matches!(
            error,
            DirectorySyncError::Unsafe {
                reason: "directory tree exceeds the depth limit",
                ..
            }
        ));
    }
}
