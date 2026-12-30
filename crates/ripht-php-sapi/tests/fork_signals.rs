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

/// macOS never ends a process that crashes while one of these is blocked.
const FAULTS: [libc::c_int; 6] = [
    libc::SIGBUS,
    libc::SIGFPE,
    libc::SIGILL,
    libc::SIGSEGV,
    libc::SIGSYS,
    libc::SIGTRAP,
];

static HELD_WHILE_FORKING: AtomicUsize = AtomicUsize::new(0);
static FAULTS_HELD_WHILE_FORKING: AtomicUsize = AtomicUsize::new(0);

/// How many of `signals` this thread blocks.
fn blocked(signals: &[libc::c_int]) -> usize {
    // SAFETY: `pthread_sigmask` writes the current mask before it is read.
    unsafe {
        let mut mask: libc::sigset_t = mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &raw mut mask);
        signals
            .iter()
            .filter(|signal| libc::sigismember(&raw const mask, **signal) == 1)
            .count()
    }
}

extern "C" fn count_while_forking() {
    HELD_WHILE_FORKING.store(blocked(&SIGNALS), Ordering::Relaxed);
    FAULTS_HELD_WHILE_FORKING.store(blocked(&FAULTS), Ordering::Relaxed);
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
    let blocked_before = blocked(&SIGNALS);

    // SAFETY: the child makes only async-signal-safe calls before it exits.
    let child = unsafe { libc::fork() };
    if child == 0 {
        let status =
            if HELD_WHILE_FORKING.load(Ordering::Relaxed) < SIGNALS.len() {
                1
            } else if FAULTS_HELD_WHILE_FORKING.load(Ordering::Relaxed) > 0 {
                2
            } else if blocked(&SIGNALS) != blocked_before {
                3
            } else {
                0
            };
        unsafe { libc::_exit(status) };
    }
    assert!(child > 0);
    let mut status = 0;
    // SAFETY: `status` is a valid out pointer, and `child` is this process's own.
    assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);

    assert!(libc::WIFEXITED(status));
    assert_eq!(
        libc::WEXITSTATUS(status),
        0,
        "1: signals not held, 2: faults held, 3: mask not given back"
    );
    assert_eq!(blocked(&SIGNALS), blocked_before);
}
