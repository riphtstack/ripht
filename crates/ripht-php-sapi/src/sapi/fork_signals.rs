//! Holding signals back while the process forks.

use std::cell::Cell;
use std::io;
use std::mem;
use std::ptr;

/// The signals a crash raises. macOS repeats the faulting instruction forever while
/// they are blocked.
const FAULTS: [libc::c_int; 6] = [
    libc::SIGBUS,
    libc::SIGFPE,
    libc::SIGILL,
    libc::SIGSEGV,
    libc::SIGSYS,
    libc::SIGTRAP,
];

// The signals a thread blocked before its fork began. It mirrors the signal mask the
// system keeps for each thread.
thread_local! {
    static BLOCKED: Cell<Option<libc::sigset_t>> = const { Cell::new(None) };
}

/// From now on, each fork of this process holds signals back until it is complete,
/// except [`FAULTS`]. Parent and child get them then.
///
/// A child on macOS runs before `getpid` and `raise` work in it. A handler that a
/// signal reaches there takes the child for its parent, or cannot end it. PHP's own
/// handler does too.
///
/// # Errors
///
/// The OS error when there is no memory left to register this.
pub(super) fn hold_signals_while_forking() -> io::Result<()> {
    // SAFETY: the functions exist as long as the process, take nothing, never unwind,
    // and make only async-signal-safe calls, as a child of a process with threads
    // must.
    let error = unsafe {
        libc::pthread_atfork(
            Some(hold_signals),
            Some(release_signals),
            Some(release_signals),
        )
    };

    match error {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

extern "C" fn hold_signals() {
    // SAFETY: zeroes are valid storage for a signal set, `sigfillset` fills in the
    // first one, and `pthread_sigmask` writes the second before it is read.
    unsafe {
        let mut held: libc::sigset_t = mem::zeroed();
        libc::sigfillset(&raw mut held);
        for fault in FAULTS {
            libc::sigdelset(&raw mut held, fault);
        }
        let mut blocked: libc::sigset_t = mem::zeroed();
        if libc::pthread_sigmask(
            libc::SIG_BLOCK,
            &raw const held,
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
