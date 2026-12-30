//! Reading how this process answers a signal, and holding signals back while it
//! forks.

use std::cell::Cell;
use std::io;
use std::mem;
use std::ptr;
use std::sync::OnceLock;

/// The signals Ripht handles.
const HANDLED: [libc::c_int; 4] =
    [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];

// The signals a thread blocked before its fork began. It mirrors the signal mask the
// system keeps for each thread.
thread_local! {
    static BLOCKED: Cell<Option<libc::sigset_t>> = const { Cell::new(None) };
}

/// The action this process takes on `signal`.
///
/// # Errors
///
/// The OS error for a `signal` that does not exist.
#[doc(hidden)]
pub fn signal_action(signal: libc::c_int) -> io::Result<libc::sigaction> {
    // SAFETY: zeroes are a valid action, and without a new one `sigaction` only
    // writes the current one there.
    unsafe {
        let mut current: libc::sigaction = mem::zeroed();
        if libc::sigaction(signal, ptr::null(), &raw mut current) != 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(current)
    }
}

/// Holds the signals Ripht handles back while this process forks, for the rest of
/// its life. Parent and child get them once the fork is complete.
///
/// A child on macOS runs before `getpid` and `raise` work in it. A handler that a
/// signal reaches there takes the child for its parent, or cannot end it.
///
/// # Errors
///
/// The OS error when there is no memory left to register this.
#[doc(hidden)]
pub fn hold_signals_while_forking() -> io::Result<()> {
    /// What `pthread_atfork` returned. It mirrors the process's one list of fork
    /// handlers, which nothing is ever removed from.
    static REGISTERED: OnceLock<libc::c_int> = OnceLock::new();

    let error = *REGISTERED.get_or_init(|| {
        // SAFETY: the functions exist as long as the process, take nothing, never
        // unwind, and make only async-signal-safe calls, as a child of a process
        // with threads must.
        unsafe {
            libc::pthread_atfork(
                Some(hold_signals),
                Some(release_signals),
                Some(release_signals),
            )
        }
    });

    match error {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

extern "C" fn hold_signals() {
    // SAFETY: zeroes are valid storage for a signal set, `sigemptyset` fills in the
    // first one, and `pthread_sigmask` writes the second before it is read.
    unsafe {
        let mut handled: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&raw mut handled);
        for signal in HANDLED {
            libc::sigaddset(&raw mut handled, signal);
        }
        let mut blocked: libc::sigset_t = mem::zeroed();
        if libc::pthread_sigmask(
            libc::SIG_BLOCK,
            &raw const handled,
            &raw mut blocked,
        ) == 0
        {
            BLOCKED.set(Some(blocked));
        }
    }
}

extern "C" fn release_signals() {
    if let Some(blocked) = BLOCKED.take() {
        // SAFETY: `blocked` is the set `hold_signals` got on this thread.
        unsafe {
            libc::pthread_sigmask(
                libc::SIG_SETMASK,
                &raw const blocked,
                ptr::null_mut(),
            );
        }
    }
}
