//! Keeping open file descriptors alive across `exec` on Linux so child
//! processes can open verified files through `/proc/self/fd/<n>`.

use std::fs::File;
use std::io;

/// Clears close-on-exec on `file`, so `/proc/self/fd/<n>` still names it after
/// `exec`: a `#!` interpreter reopens its script by that path, and a child
/// opens a staged directory's files through `/proc/self/fd/<n>/<name>`.
#[cfg(target_os = "linux")]
pub(crate) fn inherit_across_exec(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let descriptor = file.as_raw_fd();
    // SAFETY: `descriptor` belongs to the live borrowed `File`; F_GETFD does not modify memory.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor stays owned by `file`; this only clears its close-on-exec flag.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Does nothing: other platforms hand the child real paths.
#[cfg(not(target_os = "linux"))]
pub(crate) fn inherit_across_exec(_file: &File) -> io::Result<()> {
    Ok(())
}
