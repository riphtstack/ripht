//! Direct standard-output writer for CLI PHP commands and PHP children.
//!
//! Each PHP output chunk is delivered to fd 1 before PHP continues executing.
//! PHP output can interleave with writers that bypass PHP's output layer —
//! such as a native handle writing directly to standard output or a child
//! process inheriting fd 1 — so skipping `std`'s line-buffered `Stdout` keeps
//! partial lines from falling behind those writers.
//!
//! Because fd 1's open file description is shared, another holder (including a
//! PHP standard-stream handle) may switch it to non-blocking mode. On Linux and
//! macOS, `WouldBlock` waits for writability and resumes from the byte reached,
//! failing with `TimedOut` once [`STALL_BOUND`] passes with zero progress, unless
//! the writer is [`ChunkStdout::without_timeout`].

use std::io::{self, Write};
use std::time::Duration;

/// How long one chunk may wait without a single byte going out before its write
/// fails with `TimedOut`.
const STALL_BOUND: Duration = Duration::from_secs(30);

/// How long one chunk waits for the stdout relay before it is written anyway.
#[cfg(all(windows, feature = "native"))]
const RELAY_BOUND: Duration = Duration::from_secs(2);

/// fd 1, written one whole chunk at a time.
///
/// While a script executes, host code must not write to `std`'s stdout: those
/// bytes sit in its buffer and reach fd 1 out of order with PHP output.
/// Diagnostics go to stderr.
pub(crate) struct ChunkStdout {
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        expect(dead_code, reason = "a write there blocks without a limit")
    )]
    stall_bound: Option<Duration>,
}

impl ChunkStdout {
    pub(crate) fn new() -> io::Result<Self> {
        Self::after_std(Some(STALL_BOUND))
    }

    /// [`new`](Self::new), but waits for a reader as long as php-cli does.
    pub(crate) fn without_timeout() -> io::Result<Self> {
        Self::after_std(None)
    }

    /// Flushes whatever `std`'s `Stdout` buffer already holds, so nothing
    /// written before this writer can land after it.
    fn after_std(stall_bound: Option<Duration>) -> io::Result<Self> {
        io::stdout().flush()?;

        Ok(Self { stall_bound })
    }
}

impl Write for ChunkStdout {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_all(bytes)?;

        Ok(bytes.len())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        fd1::write_fully(bytes, self.stall_bound)
    }

    /// On Windows a PHP stdout handle writes through a relay thread, so the
    /// chunk first waits for the relay to deliver what it accepted.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        #[cfg(all(windows, feature = "native"))]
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
    /// `EAGAIN` waits for writability, without a limit when there is no `bound`.
    /// The bound restarts whenever bytes go out.
    pub(super) fn write_fully(bytes: &[u8], bound: Option<Duration>) -> io::Result<()> {
        let mut offset = 0;
        let mut progress = Instant::now();

        while offset < bytes.len() {
            match write(&bytes[offset..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    offset += written;
                    progress = Instant::now();
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = bound.map(|bound| bound.saturating_sub(progress.elapsed()));
                    if remaining == Some(Duration::ZERO) {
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
    fn wait_writable(timeout: Option<Duration>) -> io::Result<()> {
        let mut poll_fd = libc::pollfd {
            fd: STDOUT,
            events: libc::POLLOUT,
            revents: 0,
        };
        let millis = timeout.map_or(-1, |timeout| {
            libc::c_int::try_from(timeout.as_millis().max(1)).unwrap_or(libc::c_int::MAX)
        });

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
