//! Threads the worker starts beside PHP's own.

use std::io;
use std::thread;

/// Starts a thread that blocks every signal except the synchronous faults. The
/// kernel gives a signal sent to the process to any thread that accepts it, so a
/// request that blocks one, or reads it with `pcntl_sigwaitinfo`, would lose it
/// to a thread that does not.
///
/// A thread inherits its creator's mask, so the caller's is replaced for the spawn
/// and put back before this returns.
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

/// Starts a thread; Windows has no signal mask to set.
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
