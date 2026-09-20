//! Descriptor and thread counts for another process, read from outside it.
//!
//! The harness reads the worker's counts through the kernel rather than from
//! inside the worker, so measuring costs the worker no descriptor and no
//! thread. On macOS that is `proc_pidinfo`; on Linux it is `/proc`, whose
//! directory handle belongs to the reader, not to the target.

use std::io;

/// Open descriptors and live threads of one process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Census {
    /// Open file descriptors.
    pub descriptors: usize,
    /// Live threads.
    pub threads: usize,
}

/// Counts descriptors and threads of process `pid`.
///
/// # Errors
///
/// The kernel refused the query, for example because the process is gone.
#[cfg(target_os = "macos")]
pub fn census(pid: u32) -> io::Result<Census> {
    let pid = libc::c_int::try_from(pid).map_err(io::Error::other)?;

    // SAFETY: a null buffer with length 0 asks the kernel only for the byte
    // length the descriptor list needs.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };

    if needed <= 0 {
        return Err(io::Error::last_os_error());
    }

    let slots = needed as usize / size_of::<libc::proc_fdinfo>() + 32;
    let mut list = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        slots
    ];
    let capacity =
        libc::c_int::try_from(slots * size_of::<libc::proc_fdinfo>()).map_err(io::Error::other)?;

    // SAFETY: `list` is a live, writable buffer of exactly `capacity` bytes
    // and `proc_fdinfo` is a plain C struct the kernel fills in place.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            list.as_mut_ptr().cast(),
            capacity,
        )
    };

    if written <= 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `proc_taskinfo` is a plain C struct of integers; all-zero is a
    // valid value and the kernel overwrites it.
    let mut task: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let task_size =
        libc::c_int::try_from(size_of::<libc::proc_taskinfo>()).map_err(io::Error::other)?;

    // SAFETY: `task` is a live, writable struct of exactly `task_size` bytes.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            std::ptr::from_mut(&mut task).cast(),
            task_size,
        )
    };

    if read != task_size {
        return Err(io::Error::last_os_error());
    }

    Ok(Census {
        descriptors: written as usize / size_of::<libc::proc_fdinfo>(),
        threads: usize::try_from(task.pti_threadnum).unwrap_or(0),
    })
}

/// Counts descriptors and threads of process `pid`.
///
/// # Errors
///
/// `/proc/<pid>` could not be read.
#[cfg(target_os = "linux")]
pub fn census(pid: u32) -> io::Result<Census> {
    let count = |directory: &str| -> io::Result<usize> {
        Ok(std::fs::read_dir(format!("/proc/{pid}/{directory}"))?.count())
    };

    Ok(Census {
        descriptors: count("fd")?,
        threads: count("task")?,
    })
}
