//! Helper for spawning background worker threads with Unix signals masked.
//!
//! Background threads (the input reader and the Unix template lifeline watcher)
//! block all asynchronous Unix signals so process-directed signals are always
//! delivered to PHP's execution thread rather than swallowed by a helper thread.

use std::io;
use std::thread;

/// Spawns a thread that blocks every Unix signal except synchronous hardware
/// faults (`SIGBUS`, `SIGFPE`, `SIGILL`, `SIGSEGV`, `SIGSYS`, `SIGTRAP`).
///
/// Without masking, the kernel may route a process-level signal (`SIGTERM`,
/// `SIGINT`, `SIGHUP`, etc.) to this helper thread instead of the PHP thread,
/// breaking PHP signal handlers and `pcntl_sigwaitinfo`. Temporarily swaps the
/// calling thread's signal mask across `spawn` so the new thread inherits the
/// masked set, then restores the caller's original mask before returning.
#[cfg(unix)]
pub(crate) fn spawn_masked<T: Send + 'static>(
    builder: thread::Builder,
    body: impl FnOnce() -> T + Send + 'static,
) -> io::Result<thread::JoinHandle<T>> {
    use nix::sys::signal::{SigSet, SigmaskHow, Signal};

    let mut blocked = SigSet::all();

    for fault in [
        Signal::SIGBUS,
        Signal::SIGFPE,
        Signal::SIGILL,
        Signal::SIGSEGV,
        Signal::SIGSYS,
        Signal::SIGTRAP,
    ] {
        blocked.remove(fault);
    }

    let prior = blocked.thread_swap_mask(SigmaskHow::SIG_SETMASK)?;
    let spawned = builder.spawn(body);

    // `pthread_sigmask` fails only for an unknown `how`.
    let _ = prior.thread_set_mask();

    spawned
}

/// Spawns a background thread on Windows (where Unix signal masks do not apply).
#[cfg(windows)]
pub(crate) fn spawn_masked<T: Send + 'static>(
    builder: thread::Builder,
    body: impl FnOnce() -> T + Send + 'static,
) -> io::Result<thread::JoinHandle<T>> {
    builder.spawn(body)
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use nix::sys::signal::{SigSet, Signal};

    use super::spawn_masked;

    #[test]
    fn a_masked_thread_accepts_only_faults_and_its_creator_keeps_its_mask() {
        let before = SigSet::thread_get_mask().expect("this thread's mask");
        let (masks, mask) = mpsc::channel();

        spawn_masked(thread::Builder::new(), move || {
            let _ = masks.send(SigSet::thread_get_mask());
        })
        .expect("spawn");

        let blocked = mask.recv().expect("the thread ran").expect("its mask");

        for signal in [
            Signal::SIGINT,
            Signal::SIGTERM,
            Signal::SIGHUP,
            Signal::SIGCHLD,
        ] {
            assert!(blocked.contains(signal), "{signal} is accepted");
        }
        assert!(!blocked.contains(Signal::SIGSEGV), "SIGSEGV is blocked");
        assert_eq!(SigSet::thread_get_mask(), Ok(before));
    }

    #[test]
    fn a_refused_spawn_leaves_the_creators_mask() {
        let before = SigSet::thread_get_mask().expect("this thread's mask");

        spawn_masked(thread::Builder::new().stack_size(1 << 60), || {})
            .expect_err("no address space holds the stack");

        assert_eq!(SigSet::thread_get_mask(), Ok(before));
    }
}
