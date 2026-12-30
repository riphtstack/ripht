//! Closes the consoles before the process ends, so the terminal is left as it
//! was.
//!
//! [`close_consoles`] runs at a normal exit and before a signal ends the
//! process. The runtime floor observes `SIGINT` and `SIGTERM`, and this module
//! handles `SIGHUP` and `SIGQUIT`. A program that catches a signal itself
//! (`pcntl_signal`) keeps its own handler.

use std::io::{self, PipeWriter, Read};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use libc::c_int;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, raise, sigaction, signal};
use nix::unistd::{Pid, getpid, write};
use ripht::advanced::execution::{hold_signals_while_forking, signal_action};
use ripht_console::session;

/// How long the open consoles may take to give the terminal back.
const CLOSE_LIMIT: Duration = Duration::from_millis(600);

/// How much of [`CLOSE_LIMIT`] they may take to draw what PHP sent before.
const DRAW_LIMIT: Duration = Duration::from_millis(300);

/// How often [`close_consoles`] looks whether they read all of it.
const DRAW_CHECK: Duration = Duration::from_millis(2);

/// The sockets of the open consoles.
/// It mirrors the process's one signal disposition.
static CONSOLES: Mutex<Vec<UnixStream>> = Mutex::new(Vec::new());
/// Wakes [`close_consoles`] after a console closed.
/// It mirrors the process's one signal disposition.
static CONSOLE_CLOSED: Condvar = Condvar::new();

/// The process that opened [`CONSOLES`], or 0. A `pcntl_fork` child has only copies
/// of their sockets. It mirrors the process that opened them.
static OPENER: AtomicU32 = AtomicU32::new(0);

/// Who the handler gives a signal to, `None` when no thread could start.
/// It mirrors the process's one signal disposition, which the handler reads.
static WATCHER: OnceLock<Option<Watcher>> = OnceLock::new();

struct Watcher {
    /// The process with the watching thread. A `pcntl_fork` child has none.
    process: Pid,
    /// The first signal the handler got, or 0. It ends the process.
    received: AtomicI32,
    wake: PipeWriter,
}

/// Serves one console over `socket`.
pub(crate) fn serve_console(socket: UnixStream) {
    let Ok(console) = socket.try_clone() else {
        return;
    };
    let id = console.as_raw_fd();
    let process = std::process::id();
    if OPENER.swap(process, Ordering::AcqRel) != process {
        consoles().clear();
    }
    consoles().push(console);
    watch_signals();
    session::serve(socket);
    consoles().retain(|console| console.as_raw_fd() != id);
    CONSOLE_CLOSED.notify_all();
}

/// Closes the open consoles and waits up to [`CLOSE_LIMIT`] until they gave the
/// terminal back. Returns at once in a process that opened none.
///
/// Shuts each socket down, since a `pcntl_fork` child can hold a copy of it.
///
/// Never returns once the watcher has a signal. The signal also ends the call PHP
/// waits in, so the script can reach its own exit before the watcher ends the
/// process, and that exit's status must not replace the signal's.
pub(crate) fn close_consoles() {
    if OPENER.load(Ordering::Acquire) != std::process::id() {
        return;
    }
    let started = Instant::now();
    let mut open = consoles();
    while started.elapsed() < DRAW_LIMIT && open.iter().any(has_unread_frames) {
        open = CONSOLE_CLOSED
            .wait_timeout(open, DRAW_CHECK)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    for console in open.iter() {
        let _ = console.shutdown(Shutdown::Both);
    }
    let left = CLOSE_LIMIT.saturating_sub(started.elapsed());
    let _ = CONSOLE_CLOSED.wait_timeout_while(open, left, |open| !open.is_empty());

    if let Some(watcher) = watcher() {
        end_by(watcher.received.load(Ordering::Acquire));
    }
}

/// Whether PHP sent something the console has not read. Shutting the socket down
/// discards it on macOS.
fn has_unread_frames(console: &UnixStream) -> bool {
    let mut descriptors = [PollFd::new(console.as_fd(), PollFlags::POLLIN)];

    poll(&mut descriptors, PollTimeout::ZERO).is_ok_and(|ready| ready > 0)
}

fn consoles() -> MutexGuard<'static, Vec<UnixStream>> {
    CONSOLES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Handles each signal that has its default action. Without a watcher the
/// signals keep it.
fn watch_signals() {
    if WATCHER.get_or_init(|| start_watcher().ok()).is_none() {
        return;
    }

    let action = SigAction::new(
        SigHandler::Handler(on_signal),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    for signal in [Signal::SIGHUP, Signal::SIGQUIT] {
        if signal_action(signal as c_int).is_ok_and(|current| current.sa_sigaction == libc::SIG_DFL)
        {
            // SAFETY: `on_signal` makes only async-signal-safe calls.
            let _ = unsafe { sigaction(signal, &action) };
        }
    }
}

/// The console's thread blocks every signal, and a thread it starts does too.
fn start_watcher() -> io::Result<Watcher> {
    hold_signals_while_forking()?;
    let (mut woken, wake) = io::pipe()?;
    thread::Builder::new()
        .name("ripht-console-signals".to_owned())
        .spawn(move || {
            if woken.read_exact(&mut [0]).is_ok() {
                close_consoles();
            }
        })?;

    Ok(Watcher {
        process: getpid(),
        received: AtomicI32::new(0),
        wake,
    })
}

/// The watcher of this process. Async-signal-safe.
fn watcher() -> Option<&'static Watcher> {
    WATCHER
        .get()?
        .as_ref()
        .filter(|watcher| watcher.process == getpid())
}

extern "C" fn on_signal(number: c_int) {
    let errno = Errno::last_raw();
    let is_watched = watcher().is_some_and(|watcher| {
        let _ = watcher
            .received
            .compare_exchange(0, number, Ordering::AcqRel, Ordering::Acquire);
        write(&watcher.wake, &[0]).is_ok()
    });
    if !is_watched {
        end_by(number);
    }
    Errno::set_raw(errno);
}

/// Raises `number` with its default action, unless it is 0. Async-signal-safe.
fn end_by(number: c_int) {
    let Ok(number) = Signal::try_from(number) else {
        return;
    };
    let mut unblocked = SigSet::empty();
    unblocked.add(number);
    // SAFETY: the default action installs no handler.
    let _ = unsafe { signal(number, SigHandler::SigDfl) };
    let _ = unblocked.thread_unblock();
    let _ = raise(number);
}
