//! Keeps what an application prints apart from the report of `ripht doctor`.

use std::io;

/// Sends standard output to standard error until dropped, also for each process
/// started in that time.
#[cfg(unix)]
pub(super) struct RedirectedStdout(std::os::fd::OwnedFd);

#[cfg(unix)]
impl RedirectedStdout {
    pub(super) fn new() -> io::Result<Self> {
        use std::os::fd::AsFd;

        let stdout = io::stdout().as_fd().try_clone_to_owned()?;
        rustix::stdio::dup2_stdout(io::stderr())?;

        Ok(Self(stdout))
    }
}

#[cfg(unix)]
impl Drop for RedirectedStdout {
    fn drop(&mut self) {
        let _ = rustix::stdio::dup2_stdout(&self.0);
    }
}

/// Sends standard output to standard error until dropped, also for each process
/// started in that time.
#[cfg(windows)]
pub(super) struct RedirectedStdout(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl RedirectedStdout {
    pub(super) fn new() -> io::Result<Self> {
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };

        // SAFETY: these calls read and change only the process's table of standard
        // handles, and no handle in it is closed.
        unsafe {
            let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
            if SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE)) == 0 {
                return Err(io::Error::last_os_error());
            }

            Ok(Self(stdout))
        }
    }
}

#[cfg(windows)]
impl Drop for RedirectedStdout {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console::{STD_OUTPUT_HANDLE, SetStdHandle};

        // SAFETY: the handle was this process's standard output, which stays open.
        unsafe { SetStdHandle(STD_OUTPUT_HANDLE, self.0) };
    }
}
