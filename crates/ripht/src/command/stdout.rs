//! Standard output for a PHP command: each output chunk reaches fd 1 before PHP
//! continues.
//!
//! PHP output interleaves with writers that reach fd 1 without going through
//! PHP's output layer — a native writing a handle over the standard stream, a
//! child process on the inherited descriptor. `std`'s line-buffered `Stdout`
//! would hold a partial line back and let those writers overtake it, so every
//! chunk goes straight to the descriptor.
//!
//! fd 1's open file description is shared with everything else holding it, and
//! any of those holders can make it non-blocking; adopting the standard stream
//! from PHP does exactly that. A write that meets `WouldBlock` resumes from the
//! byte it reached once the descriptor is writable again, and fails only after
//! [`STALL_BOUND`] passes without progress.

use std::io::{self, Write};

/// How long one chunk may wait without a single byte going out before its write
/// fails with `TimedOut`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const STALL_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// How long one chunk waits for the stdout relay before it is written anyway.
#[cfg(all(windows, feature = "native-functions"))]
const RELAY_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// fd 1, written one whole chunk at a time.
///
/// While a script executes, host code must not write to `std`'s stdout: those
/// bytes sit in its buffer and reach fd 1 out of order with PHP output.
/// Diagnostics go to stderr.
pub(super) struct ChunkStdout(());

impl ChunkStdout {
    /// Flushes whatever `std`'s `Stdout` buffer already holds, so nothing
    /// written before this writer can land after it.
    pub(super) fn new() -> io::Result<Self> {
        io::stdout().flush()?;

        Ok(Self(()))
    }
}

impl Write for ChunkStdout {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_all(bytes)?;

        Ok(bytes.len())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        fd1::write_fully(bytes, STALL_BOUND)
    }

    /// On Windows a PHP stdout handle writes through a relay thread, so the
    /// chunk first waits for the relay to deliver what it accepted.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        #[cfg(all(windows, feature = "native-functions"))]
        crate::extension::floor::stdout_barrier(RELAY_BOUND);

        let mut stdout = io::stdout().lock();

        stdout.write_all(bytes)?;
        stdout.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fd1 {
    use std::io;
    use std::time::{Duration, Instant};

    const STDOUT: libc::c_int = libc::STDOUT_FILENO;

    /// Writes all of `bytes` to fd 1 with one `write(2)` per attempt, resuming
    /// from the byte a short or refused write reached. `EINTR` retries at once;
    /// `EAGAIN` waits for writability. The bound restarts whenever bytes go out.
    pub(super) fn write_fully(bytes: &[u8], bound: Duration) -> io::Result<()> {
        let mut offset = 0;
        let mut deadline = Instant::now() + bound;

        while offset < bytes.len() {
            match write(&bytes[offset..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    offset += written;
                    deadline = Instant::now() + bound;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "standard output did not drain within the bound",
                        ));
                    }
                    wait_writable(remaining)?;
                }
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    fn write(bytes: &[u8]) -> io::Result<usize> {
        // SAFETY: `bytes` is a live slice for the duration of the call and
        // `write(2)` reads at most `bytes.len()` bytes from it. fd 1 is not
        // owned here; an invalid descriptor surfaces as `EBADF`.
        let written = unsafe { libc::write(STDOUT, bytes.as_ptr().cast(), bytes.len()) };

        usize::try_from(written).map_err(|_| io::Error::last_os_error())
    }

    /// Waits until fd 1 is writable, errored, or `timeout` passes. A readiness
    /// report of error or hang-up returns so the next `write(2)` reports it.
    fn wait_writable(timeout: Duration) -> io::Result<()> {
        let mut poll_fd = libc::pollfd {
            fd: STDOUT,
            events: libc::POLLOUT,
            revents: 0,
        };
        let millis = libc::c_int::try_from(timeout.as_millis().max(1)).unwrap_or(libc::c_int::MAX);

        // SAFETY: `poll_fd` is one initialized `pollfd` that outlives the call,
        // and the count passed is 1.
        let ready = unsafe { libc::poll(&raw mut poll_fd, 1, millis) };

        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }

        Ok(())
    }
}
