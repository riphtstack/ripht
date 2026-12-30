//! Once PHP has started, a fork holds signals back until the child is complete. The
//! only test of this binary, because it has to register a function before PHP starts.
#![cfg(unix)]

use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::Engine;

const SIGNALS: [libc::c_int; 6] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

static HELD_WHILE_FORKING: AtomicUsize = AtomicUsize::new(0);

/// How many of [`SIGNALS`] this thread blocks.
fn blocked() -> usize {
    // SAFETY: `pthread_sigmask` writes the current mask before it is read.
    unsafe {
        let mut mask: libc::sigset_t = mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &raw mut mask);
        SIGNALS
            .iter()
            .filter(|signal| libc::sigismember(&raw const mask, **signal) == 1)
            .count()
    }
}

extern "C" fn count_while_forking() {
    HELD_WHILE_FORKING.store(blocked(), Ordering::Relaxed);
}

/// Functions for the child run in the order they were registered, so
/// `count_while_forking` runs before the child gets its mask back.
#[test]
fn a_fork_holds_signals_back_until_the_child_is_complete() {
    // SAFETY: the function makes only async-signal-safe calls.
    let registered =
        unsafe { libc::pthread_atfork(None, None, Some(count_while_forking)) };
    assert_eq!(registered, 0);
    Engine::start().expect("PHP starts");
    let blocked_before = blocked();

    // SAFETY: the child makes only async-signal-safe calls before it exits.
    let child = unsafe { libc::fork() };
    if child == 0 {
        let held = HELD_WHILE_FORKING.load(Ordering::Relaxed) == SIGNALS.len();
        let released = blocked() == blocked_before;
        unsafe { libc::_exit(if held && released { 0 } else { 1 }) };
    }
    assert!(child > 0);
    let mut status = 0;
    // SAFETY: `status` is a valid out pointer, and `child` is this process's own.
    assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);

    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 0);
    assert_eq!(blocked(), blocked_before);
}
