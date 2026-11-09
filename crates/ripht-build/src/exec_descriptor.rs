//! Executables a child starts through `/proc/self/fd/<n>`.

use std::fs::File;
use std::io;

/// Keeps `file` open across `exec`. The kernel hands a `#!` script's
/// interpreter the `/proc/self/fd/<n>` path to reopen, after close-on-exec
/// would already have closed it.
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

#[cfg(not(target_os = "linux"))]
pub(crate) fn inherit_across_exec(_file: &File) -> io::Result<()> {
    Ok(())
}
