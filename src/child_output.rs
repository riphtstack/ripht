//! Wake-driven mechanics for reading child-process output.
//!
//! The host owns the descriptor mechanics needed by any bounded output policy:
//! child pipes become nonblocking, cancellation shares the same blocking wait
//! as output readiness, and terminal joins have an explicit deadline. Consumers
//! remain responsible for framing, byte and record limits, and presentation.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::thread;
use std::time::{Duration, Instant};

const THREAD_COMPLETION_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Makes a child pipe abandonable without changing its other status flags.
///
/// A blocking read on an inherited pipe cannot observe cancellation. Call this
/// before moving a child pipe into a reader thread, then park that reader with
/// [`wait_for_output`] whenever a read returns [`std::io::ErrorKind::WouldBlock`].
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

/// A durable cancellation that wakes readers blocked in [`wait_for_output`].
///
/// Signals coalesce as level-triggered readiness. The bytes are never drained,
/// so readers created before or after cancellation observe the same durable
/// state. Dropping the cancellation also wakes surviving watches through pipe
/// hangup.
#[derive(Debug)]
pub struct Cancel {
    read: OwnedFd,
    write: OwnedFd,
}

/// One reader's independent view of a [`Cancel`].
#[derive(Debug)]
pub struct CancelWatch {
    read: OwnedFd,
}

impl AsRawFd for CancelWatch {
    fn as_raw_fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }
}

impl Cancel {
    /// Opens one close-on-exec cancellation shared by any number of readers.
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

    /// Creates one watch without weakening the cancellation's lifetime.
    pub fn watch(&self) -> std::io::Result<CancelWatch> {
        Ok(CancelWatch {
            read: self.read.try_clone()?,
        })
    }

    /// Wakes every current and future watch.
    ///
    /// # Errors
    ///
    /// Returns an operating-system error when the cancellation descriptor can
    /// no longer record the durable signal.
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

/// What ended an output reader's blocking wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Woken {
    /// The child pipe may now be read.
    Readable,
    /// Cancellation was signalled or its owner was dropped.
    Cancelled,
}

/// Parks until a child pipe is readable or cancellation becomes observable.
///
/// Cancellation wins when both descriptors are ready. No timeout is involved,
/// so a silent child creates no cadence wakeups.
pub fn wait_for_output(source: &impl AsRawFd, cancel: &CancelWatch) -> std::io::Result<Woken> {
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
            return Ok(Woken::Cancelled);
        }
        if watched[SOURCE].revents != 0 {
            return Ok(Woken::Readable);
        }
    }
}

/// The terminal result of waiting for reader threads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadWait {
    /// Every thread finished before the deadline.
    Finished,
    /// At least one thread remained active at the deadline.
    DeadlineExceeded,
    /// The requested timeout cannot be represented by the monotonic clock.
    DeadlineOverflow,
}

/// Waits for every thread to finish without consuming its join handle.
///
/// This bounded retry is used only during terminal drain or escalation. It is
/// not an idle child-output cadence; active readers block in [`wait_for_output`].
pub fn wait_for_threads<T>(threads: &[thread::JoinHandle<T>], timeout: Duration) -> ThreadWait {
    if threads.iter().all(thread::JoinHandle::is_finished) {
        return ThreadWait::Finished;
    }

    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return ThreadWait::DeadlineOverflow;
    };

    loop {
        if threads.iter().all(thread::JoinHandle::is_finished) {
            return ThreadWait::Finished;
        }
        if Instant::now() >= deadline {
            return ThreadWait::DeadlineExceeded;
        }

        thread::sleep(THREAD_COMPLETION_POLL_INTERVAL);
    }
}
