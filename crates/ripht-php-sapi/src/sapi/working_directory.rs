//! The directory the process is in between requests.

use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

/// Opens a directory to enter it, which needs no permission to list it.
#[cfg(target_os = "macos")]
const ENTER_ONLY: libc::c_int = libc::O_SEARCH;
#[cfg(target_os = "linux")]
const ENTER_ONLY: libc::c_int = libc::O_PATH | libc::O_DIRECTORY;

// winnt.h and winbase.h.
#[cfg(windows)]
const FILE_TRAVERSE: u32 = 0x20;
#[cfg(windows)]
const FILE_SHARE_READ_AND_WRITE: u32 = 0x1 | 0x2;
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

/// A directory held open, so that the process can go back to it.
///
/// On Unix the open directory is the way back, whatever happens to its path. On
/// Windows it goes by path, and the open directory keeps the path valid: opened
/// without `FILE_SHARE_DELETE`, it cannot be renamed or deleted. Windows itself
/// holds only the current directory that way, which a script's directory replaces.
pub(crate) struct WorkingDirectory {
    #[cfg_attr(windows, expect(dead_code, reason = "held open"))]
    directory: File,
    #[cfg(windows)]
    path: std::path::PathBuf,
}

impl WorkingDirectory {
    /// The directory the process is in.
    ///
    /// # Errors
    ///
    /// Returns the system's error when the process could not enter the directory
    /// again.
    pub(crate) fn current() -> io::Result<Self> {
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        options
            .read(true)
            .custom_flags(ENTER_ONLY);
        #[cfg(windows)]
        options
            .access_mode(FILE_TRAVERSE)
            .share_mode(FILE_SHARE_READ_AND_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);

        Ok(Self {
            directory: options.open(".")?,
            #[cfg(windows)]
            path: std::env::current_dir()?,
        })
    }

    /// Puts the process in this directory.
    ///
    /// # Errors
    ///
    /// Returns the system's error, as when the directory's permissions changed.
    pub(crate) fn enter(&self) -> io::Result<()> {
        #[cfg(unix)]
        // SAFETY: `directory` is an open descriptor.
        if unsafe { libc::fchdir(self.directory.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        #[cfg(windows)]
        std::env::set_current_dir(&self.path)?;

        Ok(())
    }
}
