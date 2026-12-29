//! Prevents spawned child processes from accidentally inheriting unrelated
//! open file descriptors.
//!
//! On macOS, creating a socket or pipe and setting `FD_CLOEXEC` are two
//! separate calls, so a concurrent `fork` in between can leak the descriptor
//! into a child and keep a client connection open indefinitely. On any Unix,
//! third-party libraries or `dup` calls can also leave descriptors without
//! close-on-exec. [`ChildDescriptors`] snapshots descriptor storage before
//! `fork` and marks every descriptor above the child's stdio close-on-exec
//! right before `exec`, using only async-signal-safe system calls.
//!
//! A server raises its limit of open files for its connections.
//! [`restore_open_file_limit`] gives a child the limit from before.
//!
//! A server that answers `SIGHUP` no longer ignores it, as `nohup` made it do.
//! [`restore_ignored_hangup`] has its workers ignore the signal again.

use std::os::fd::RawFd;
use std::sync::OnceLock;
#[cfg(feature = "http")]
use std::sync::atomic::{AtomicBool, Ordering};

/// The limit of open files when this process started to serve: mirrors the one
/// limit the operating system keeps per process.
static OPEN_FILE_LIMIT: OnceLock<libc::rlimit> = OnceLock::new();

/// Keeps `limit` for the children. Only the first one counts.
#[cfg(feature = "http")]
pub(crate) fn keep_open_file_limit(limit: libc::rlimit) {
    let _ = OPEN_FILE_LIMIT.set(limit);
}

/// Gives a child the limit that [`keep_open_file_limit`] kept.
///
/// Runs between fork and exec, after [`ChildDescriptors::close_on_exec_above`],
/// which may count up to the limit. It reads a value set before the fork and
/// makes one system call.
pub(crate) fn restore_open_file_limit() {
    if let Some(limit) = OPEN_FILE_LIMIT.get() {
        // SAFETY: `limit` is a live `rlimit`.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, limit) };
    }
}

/// Whether this process ignored `SIGHUP` until it began to answer it: mirrors
/// the one action the operating system keeps per process and signal.
#[cfg(feature = "http")]
static HANGUP_WAS_IGNORED: AtomicBool = AtomicBool::new(false);

/// Has the workers this process starts ignore `SIGHUP`. Call it before a handler
/// replaces the ignored signal.
#[cfg(feature = "http")]
pub fn keep_hangup_ignored() {
    HANGUP_WAS_IGNORED.store(true, Ordering::Relaxed);
}

/// Has a child ignore `SIGHUP` after [`keep_hangup_ignored`].
///
/// Runs between fork and exec. It reads a value set before the fork and makes
/// one async-signal-safe call.
#[cfg(feature = "http")]
pub(crate) fn restore_ignored_hangup() {
    if HANGUP_WAS_IGNORED.load(Ordering::Relaxed) {
        // SAFETY: `SIG_IGN` is not a handler.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }
}

/// What marking descriptors close-on-exec after fork needs, allocated before it.
pub(crate) struct ChildDescriptors {
    #[cfg(target_os = "macos")]
    listing: Vec<libc::proc_fdinfo>,
}

impl ChildDescriptors {
    /// Descriptors the parent may open between `prepare` and fork.
    #[cfg(target_os = "macos")]
    const ROOM: usize = 1024;
    #[cfg(target_os = "macos")]
    const ENTRY: usize = std::mem::size_of::<libc::proc_fdinfo>();

    /// Sizes the macOS listing for every descriptor open now plus
    /// [`Self::ROOM`].
    pub(crate) fn prepare() -> Self {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: a null buffer of length 0 asks only for the byte length.
            let bytes = unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDLISTFDS,
                    0,
                    std::ptr::null_mut(),
                    0,
                )
            };
            let open = usize::try_from(bytes).unwrap_or(0) / Self::ENTRY;
            let empty = libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0,
            };

            Self {
                listing: vec![empty; open + Self::ROOM],
            }
        }
        #[cfg(not(target_os = "macos"))]
        Self {}
    }

    /// Marks every descriptor above `highest` close-on-exec.
    ///
    /// Runs between fork and exec and makes only system calls that do not
    /// allocate. The descriptor that reports a failed exec to the parent is
    /// already close-on-exec and stays open until exec.
    pub(crate) fn close_on_exec_above(&mut self, highest: RawFd) {
        #[cfg(target_os = "macos")]
        self.mark_listed_above(highest);

        #[cfg(target_os = "linux")]
        {
            // SAFETY: close_range takes plain integers and changes only this
            // process's descriptor flags.
            let marked = unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    highest + 1,
                    std::ffi::c_uint::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                )
            };
            if marked != 0 {
                mark_without_close_range(highest);
            }
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        mark_every_number_above(highest);
    }

    /// Marks each descriptor `proc_pidinfo` lists. A full listing may have
    /// left descriptors out, so every number above the last one listed is
    /// marked too.
    #[cfg(target_os = "macos")]
    fn mark_listed_above(&mut self, highest: RawFd) {
        let capacity = std::ffi::c_int::try_from(self.listing.len() * Self::ENTRY)
            .unwrap_or(std::ffi::c_int::MAX);
        // SAFETY: the buffer is live and writable for at least `capacity` bytes.
        let bytes = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                self.listing.as_mut_ptr().cast(),
                capacity,
            )
        };
        let bytes = match usize::try_from(bytes) {
            Ok(bytes) if bytes > 0 => bytes,
            _ => {
                mark_every_number_above(highest);
                return;
            }
        };
        let listed = &self.listing[..bytes / Self::ENTRY];

        for entry in listed {
            if entry.proc_fd > highest {
                mark_close_on_exec(entry.proc_fd);
            }
        }

        if listed.len() == self.listing.len() {
            let last = listed.last().map_or(highest, |entry| entry.proc_fd);
            mark_every_number_above(last.max(highest));
        }
    }
}

/// The Linux path for a kernel that refuses `CLOSE_RANGE_CLOEXEC`: 5.11 added
/// the flag and 5.9 the call. Reads `/proc/self/fd` with `getdents64` into a
/// stack buffer, and marks every number when `/proc` cannot be read.
#[cfg(target_os = "linux")]
fn mark_without_close_range(highest: RawFd) {
    // SAFETY: the path is a NUL-terminated literal.
    let directory = unsafe {
        libc::open(
            c"/proc/self/fd".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if directory < 0 {
        mark_every_number_above(highest);
        return;
    }

    let mut buffer = [0_u8; 4096];
    let complete = loop {
        // SAFETY: `buffer` is live and writable for its length.
        let read = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                directory,
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        };
        let Ok(read) = usize::try_from(read) else {
            break false;
        };
        if read == 0 {
            break true;
        }

        if !mark_entries_above(&buffer[..read], highest, directory) {
            break false;
        }
    };

    // SAFETY: `directory` was opened above and nothing else owns it.
    unsafe { libc::close(directory) };

    if !complete {
        mark_every_number_above(highest);
    }
}

/// Marks the descriptors named by one `getdents64` batch of `linux_dirent64`
/// records: `d_ino` (8 bytes), `d_off` (8), `d_reclen` (2), `d_type` (1), then
/// the NUL-terminated name. Returns false for a malformed batch.
#[cfg(target_os = "linux")]
fn mark_entries_above(mut batch: &[u8], highest: RawFd, directory: RawFd) -> bool {
    const NAME: usize = 19;

    while !batch.is_empty() {
        let Some(&[low, high]) = batch.get(16..18) else {
            return false;
        };
        let length = usize::from(u16::from_ne_bytes([low, high]));
        let Some(name) = batch.get(NAME..length) else {
            return false;
        };
        if let Some(descriptor) = descriptor_number(name)
            && descriptor > highest
            && descriptor != directory
        {
            mark_close_on_exec(descriptor);
        }
        batch = &batch[length..];
    }

    true
}

/// Parses a `/proc/self/fd` entry name; `.` and `..` are not descriptors.
#[cfg(target_os = "linux")]
fn descriptor_number(name: &[u8]) -> Option<RawFd> {
    let digits = name.split(|&byte| byte == 0).next()?;
    if digits.is_empty() {
        return None;
    }

    digits.iter().try_fold(0, |number: RawFd, &byte| {
        let digit = RawFd::from(byte.checked_sub(b'0').filter(|digit| *digit <= 9)?);
        number.checked_mul(10)?.checked_add(digit)
    })
}

/// Marks every descriptor number above `highest` up to the table size.
fn mark_every_number_above(highest: RawFd) {
    // SAFETY: getdtablesize reads a process limit.
    let table = unsafe { libc::getdtablesize() };

    for descriptor in highest.saturating_add(1)..table {
        mark_close_on_exec(descriptor);
    }
}

fn mark_close_on_exec(descriptor: RawFd) {
    // SAFETY: F_SETFD changes the flags of `descriptor` and fails harmlessly
    // when it is not open.
    unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    /// A connected pair whose second end is open without close-on-exec, as a
    /// descriptor caught between `accept` and its close-on-exec call is.
    pub(crate) fn stray_descriptor() -> (UnixStream, UnixStream) {
        let (peer, stray) = UnixStream::pair().expect("stray pair");
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        // SAFETY: F_SETFD with 0 clears the flags of the live descriptor
        // `stray` owns.
        assert_eq!(
            unsafe { libc::fcntl(stray.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );

        (peer, stray)
    }

    /// Asserts that no process holds the stray end once the test drops its
    /// own: the peer reads end of file instead of timing out.
    pub(crate) fn assert_stray_released(mut peer: UnixStream) {
        let read = peer.read(&mut [0_u8; 1]);

        assert_eq!(
            read.expect("a child holds a copy of the stray descriptor"),
            0
        );
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    use super::test_support::{assert_stray_released, stray_descriptor};
    use super::*;

    fn spawn_sleeper(mut mark: impl FnMut(RawFd) + Send + Sync + 'static) -> std::process::Child {
        let mut command = Command::new("/bin/sleep");
        command
            .arg("5")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: every `mark` passed here makes only system calls that do not
        // allocate.
        unsafe {
            command.pre_exec(move || {
                mark(2);
                Ok(())
            });
        }

        command.spawn().expect("child process")
    }

    fn released_by(mark: impl FnMut(RawFd) + Send + Sync + 'static) {
        let (peer, stray) = stray_descriptor();
        let mut child = spawn_sleeper(mark);
        drop(stray);

        let released = std::panic::catch_unwind(|| assert_stray_released(peer));
        child.kill().expect("stop the child");
        child.wait().expect("reap the child");
        if let Err(panic) = released {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn a_child_inherits_no_descriptor_above_its_stdio() {
        let mut descriptors = ChildDescriptors::prepare();
        released_by(move |highest| descriptors.close_on_exec_above(highest));
    }

    #[test]
    fn marking_every_number_reaches_a_stray_descriptor() {
        released_by(mark_every_number_above);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_kernel_without_close_range_still_marks_every_descriptor() {
        released_by(mark_without_close_range);
    }
}
