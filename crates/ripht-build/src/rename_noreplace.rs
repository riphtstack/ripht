//! Atomic directory rename that fails instead of overwriting an existing target.
//!
//! Used by [`ApplicationCache`](crate::ApplicationCache) and static PHP prefix
//! materialization so concurrent writers racing to publish the same hash never
//! clobber each other.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Renames `source` to `destination`, failing when `destination` exists.
///
/// Linux uses `renameat2(RENAME_NOREPLACE)` and macOS uses
/// `renamex_np(RENAME_EXCL)`. A caller that loses a race sees
/// [`io::ErrorKind::AlreadyExists`] or [`io::ErrorKind::DirectoryNotEmpty`]
/// and the destination keeps the winner's content.
pub(crate) fn rename_directory_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains NUL"))?;
    let destination = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "destination path contains NUL")
    })?;

    #[cfg(target_os = "linux")]
    let result = {
        // SAFETY: Both pointers refer to live NUL-terminated path buffers for this call.
        unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
    };
    #[cfg(target_os = "macos")]
    let result = {
        // SAFETY: Both pointers refer to live NUL-terminated path buffers for this call.
        unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) }
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let result = -1;

    if result == 0 {
        Ok(())
    } else {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace directory publication requires Linux or macOS",
        ));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Err(io::Error::last_os_error())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;

    fn is_lost_race(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
        )
    }

    #[test]
    fn renames_into_an_absent_destination() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("file"), b"payload").unwrap();

        rename_directory_noreplace(&source, &destination).unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read(destination.join("file")).unwrap(), b"payload");
    }

    #[test]
    fn loser_keeps_its_source_and_the_winner_keeps_the_destination() {
        let root = tempfile::tempdir().unwrap();
        let winner = root.path().join("winner");
        let loser = root.path().join("loser");
        let destination = root.path().join("destination");
        fs::create_dir(&winner).unwrap();
        fs::write(winner.join("file"), b"winner").unwrap();
        fs::create_dir(&loser).unwrap();
        fs::write(loser.join("file"), b"loser").unwrap();

        rename_directory_noreplace(&winner, &destination).unwrap();
        let error = rename_directory_noreplace(&loser, &destination).unwrap_err();

        assert!(is_lost_race(&error), "{error:?}");
        assert_eq!(fs::read(loser.join("file")).unwrap(), b"loser");
        assert_eq!(fs::read(destination.join("file")).unwrap(), b"winner");
    }

    #[test]
    fn refuses_an_empty_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let destination = root.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();

        let error = rename_directory_noreplace(&source, &destination).unwrap_err();

        assert!(is_lost_race(&error), "{error:?}");
        assert!(source.exists());
    }

    #[test]
    fn rejects_paths_containing_nul() {
        let error = rename_directory_noreplace(Path::new("a\0b"), Path::new("c")).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
