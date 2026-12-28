//! Nonblocking pipe reads and cancelable waits for child-process output.
//!
//! When a host spawns a child process and reads its stdout or stderr pipe on a
//! background thread, a plain blocking `read()` cannot wake up when the host
//! shuts down or cancels the reader. This module provides the Unix descriptor
//! helpers needed to build a clean, cancelable pipe reader:
//!
//! 1. Call [`set_nonblocking`] on the child's stdout/stderr pipe before moving
//!    it into a reader thread.
//! 2. Create a shared [`CancelSignal`] handle and pass each reader thread a
//!    [`CancelWatch`] obtained from [`CancelSignal::watch`].
//! 3. Whenever a nonblocking read returns [`std::io::ErrorKind::WouldBlock`],
//!    park the thread in [`wait_for_output`] until either data arrives or
//!    [`CancelSignal::signal`] wakes it.
//! 4. During shutdown, wait up to a deadline for reader threads to exit with
//!    [`wait_for_threads`].
//!
//! This module handles only the nonblocking wait and cancellation mechanics.
//! Line framing, buffer size limits, and log formatting stay in the caller
//! (for example, [`crate::process::OwnedProcessRegistry`]).
//!
//! # Example
//!
//! ```rust,no_run
//! use std::io::{self, Read};
//! use std::process::{Command, Stdio};
//! use ripht_host::child_output::{CancelSignal, OutputWait, set_nonblocking, wait_for_output};
//!
//! # fn example() -> io::Result<()> {
//! let mut child = Command::new("/bin/echo")
//!     .arg("hello from child")
//!     .stdout(Stdio::piped())
//!     .spawn()?;
//! let mut stdout = child.stdout.take().expect("piped stdout");
//! set_nonblocking(&stdout)?;
//!
//! let cancel = CancelSignal::open()?;
//! let watch = cancel.watch()?;
//! let mut buf = [0_u8; 4096];
//!
//! loop {
//!     match stdout.read(&mut buf) {
//!         Ok(0) => break,
//!         Ok(n) => println!("read {} bytes", n),
//!         Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
//!             if wait_for_output(&stdout, &watch)? == OutputWait::Canceled {
//!                 break;
//!             }
//!         }
//!         Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
//!         Err(err) => return Err(err),
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::thread;
use std::time::{Duration, Instant};

const THREAD_COMPLETION_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Switches a child-process pipe into nonblocking mode without altering its
/// other file status flags.
///
/// A standard blocking read on a pipe ignores shutdown signals until the child
/// writes or closes the pipe. Call this before moving the pipe into a reader
/// thread, then wait with [`wait_for_output`] whenever `read()` returns
/// [`std::io::ErrorKind::WouldBlock`].
///
/// # Errors
///
/// Returns an operating-system error if `fcntl` cannot read or update the
/// descriptor's flags.
pub fn set_nonblocking(output: &impl AsRawFd) -> std::io::Result<()> {
    let descriptor = output.as_raw_fd();

    // SAFETY: `descriptor` is borrowed from the live child pipe and `F_GETFL`
    // does not mutate memory or transfer ownership.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: the descriptor remains owned by `output`; this only adds the
    // nonblocking status flag.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

fn close_on_exec(descriptor: &impl AsRawFd) -> std::io::Result<()> {
    let raw = descriptor.as_raw_fd();

    // SAFETY: `raw` is borrowed from a live descriptor and `F_GETFD` neither
    // mutates memory nor transfers ownership.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: the descriptor remains owned by `descriptor`; this adds only the
    // close-on-exec flag.
    if unsafe { libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

/// A one-way cancellation signal that wakes reader threads parked in
/// [`wait_for_output`].
///
/// Once [`CancelSignal::signal`] is called (or the `Cancel` value is dropped), every
/// existing and future [`CancelWatch`] created from it immediately reports
/// [`OutputWait::Canceled`]. Under the hood this uses a close-on-exec Unix pipe
/// whose written byte is never drained, so cancellation stays latched for all
/// readers without polling or timers.
#[derive(Debug)]
pub struct CancelSignal {
    read: OwnedFd,
    write: OwnedFd,
}

/// A reader thread's handle to a shared [`CancelSignal`] signal.
///
/// Obtain one per reader thread with [`CancelSignal::watch`] and pass it to
/// [`wait_for_output`].
#[derive(Debug)]
pub struct CancelWatch {
    read: OwnedFd,
}

impl AsRawFd for CancelWatch {
    fn as_raw_fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }
}

impl CancelSignal {
    /// Creates a new close-on-exec cancellation signal that can be shared with
    /// any number of reader threads via [`CancelSignal::watch`].
    ///
    /// # Errors
    ///
    /// Returns an operating-system error if the underlying pipe cannot be
    /// created or configured.
    pub fn open() -> std::io::Result<Self> {
        let mut ends = [0 as RawFd; 2];

        // SAFETY: `pipe` writes exactly two descriptors into this two-element
        // array when it succeeds.
        if unsafe { libc::pipe(ends.as_mut_ptr()) } == -1 {
            return Err(std::io::Error::last_os_error());
        }

        // SAFETY: a successful `pipe` returns two fresh descriptors with sole
        // ownership, which transfers directly into these `OwnedFd` values.
        let (read, write) =
            unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };

        close_on_exec(&read)?;
        close_on_exec(&write)?;
        set_nonblocking(&write)?;

        Ok(Self { read, write })
    }

    /// Creates an independent [`CancelWatch`] for a reader thread.
    ///
    /// Each watch duplicates the read end of the cancellation pipe so reader
    /// threads can own their watch independently without affecting when
    /// dropping [`CancelSignal`] triggers cancellation.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error if the descriptor cannot be duplicated.
    pub fn watch(&self) -> std::io::Result<CancelWatch> {
        Ok(CancelWatch {
            read: self.read.try_clone()?,
        })
    }

    /// Triggers cancellation, immediately waking every current and future
    /// [`CancelWatch`] blocked in [`wait_for_output`].
    ///
    /// Calling this more than once is safe and leaves cancellation latched.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error if writing to the cancellation pipe
    /// fails unexpectedly.
    pub fn signal(&self) -> std::io::Result<()> {
        let notice = [0_u8];

        loop {
            // SAFETY: `write` remains owned by `self`, and `notice` is readable
            // for the stated length throughout the call.
            let written = unsafe {
                libc::write(self.write.as_raw_fd(), notice.as_ptr().cast(), notice.len())
            };
            if written == notice.len() as isize {
                return Ok(());
            }

            let error = std::io::Error::last_os_error();
            match error.kind() {
                std::io::ErrorKind::Interrupted => continue,
                // A full nonblocking pipe already represents durable
                // cancellation for every watch.
                std::io::ErrorKind::WouldBlock => return Ok(()),
                _ => return Err(error),
            }
        }
    }
}

/// Reason [`wait_for_output`] returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputWait {
    /// The child pipe has bytes available to read or reached EOF.
    Readable,
    /// [`CancelSignal::signal`] was called or the [`CancelSignal`] owner was dropped.
    Canceled,
}

/// Blocks the calling thread until `source` is ready to read or `cancel` is
/// triggered.
///
/// Uses `poll(2)` with no timeout, so an idle child process consumes zero CPU.
/// If both the child pipe and the cancellation signal are ready at the same
/// time, [`OutputWait::Canceled`] takes precedence so shutdown cannot be starved
/// by a noisy child.
///
/// # Errors
///
/// Returns an operating-system error if `poll(2)` fails (other than `EINTR`,
/// which is retried automatically).
pub fn wait_for_output(source: &impl AsRawFd, cancel: &CancelWatch) -> std::io::Result<OutputWait> {
    const SOURCE: usize = 0;
    const CANCEL: usize = 1;

    let mut watched = [
        libc::pollfd {
            fd: source.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: cancel.read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    loop {
        // SAFETY: both descriptors remain owned while this initialized array is
        // passed with its exact length. A negative timeout blocks indefinitely.
        let ready = unsafe { libc::poll(watched.as_mut_ptr(), watched.len() as libc::nfds_t, -1) };

        if ready == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }

            return Err(error);
        }
        if watched[CANCEL].revents != 0 {
            return Ok(OutputWait::Canceled);
        }
        if watched[SOURCE].revents != 0 {
            return Ok(OutputWait::Readable);
        }
    }
}

/// Outcome of waiting for reader threads in [`wait_for_threads`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadWait {
    /// Every thread in the slice finished before the deadline.
    Finished,
    /// At least one thread was still running when the deadline expired.
    DeadlineExceeded,
}

/// Waits until every thread in `threads` finishes or `deadline` passes,
/// without consuming the [`std::thread::JoinHandle`]s.
///
/// Call this during shutdown or cleanup to give reader threads a bounded grace
/// period to finish draining after the child exits or [`CancelSignal::signal`] is
/// called. Because handles are borrowed rather than consumed, any thread that
/// finishes can be joined afterward while stuck threads remain inspectable.
pub fn wait_for_threads<T>(threads: &[thread::JoinHandle<T>], deadline: Instant) -> ThreadWait {
    if threads.iter().all(thread::JoinHandle::is_finished) {
        return ThreadWait::Finished;
    }

    loop {
        if threads.iter().all(thread::JoinHandle::is_finished) {
            return ThreadWait::Finished;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());

        if remaining.is_zero() {
            return ThreadWait::DeadlineExceeded;
        }

        thread::sleep(remaining.min(THREAD_COMPLETION_POLL_INTERVAL));
    }
}
