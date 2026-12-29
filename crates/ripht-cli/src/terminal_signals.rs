//! Closes the console before `SIGHUP` or `SIGQUIT` ends `ripht run`, so the
//! terminal is left as it was.
//!
//! The runtime floor does so for `SIGINT` and `SIGTERM`. A program that catches a
//! signal itself (`pcntl_signal`) keeps its own handler.

use std::io::{self, PipeReader, PipeWriter, Read};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::Duration;

use libc::c_int;
use nix::errno::Errno;
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, raise, sigaction, signal};
use nix::unistd::{Pid, getpid, write};
use ripht_console::session;

/// How long an open console may take to give the terminal back.
const CLOSE_LIMIT: Duration = Duration::from_millis(600);

/// The sockets of the open consoles, which the watcher closes.
/// It mirrors the process's one signal disposition.
static CONSOLES: Mutex<Vec<UnixStream>> = Mutex::new(Vec::new());
/// Wakes the watcher after a console closed.
/// It mirrors the process's one signal disposition.
static CONSOLE_CLOSED: Condvar = Condvar::new();

/// Who the handler gives a signal to, `None` when no thread could start.
/// It mirrors the process's one signal disposition, which the handler reads.
static WATCHER: OnceLock<Option<Watcher>> = OnceLock::new();

struct Watcher {
    /// The process with the watching thread. A `pcntl_fork` child has none.
    process: Pid,
    signals: PipeWriter,
}

/// Serves one console over `socket`.
pub(crate) fn serve_console(socket: UnixStream) {
    let Ok(console) = socket.try_clone() else {
        return;
    };
    let id = console.as_raw_fd();
    consoles().push(console);
    watch_signals();
    session::serve(socket);
    consoles().retain(|console| console.as_raw_fd() != id);
    CONSOLE_CLOSED.notify_all();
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
        if has_default_action(signal) {
            // SAFETY: `on_signal` makes only async-signal-safe calls.
            let _ = unsafe { sigaction(signal, &action) };
        }
    }
}

fn has_default_action(signal: Signal) -> bool {
    // SAFETY: an all-zero `sigaction` is a valid value for the kernel to fill, and
    // a null new action only reads the current one.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal as c_int, std::ptr::null(), &raw mut current) == 0
            && current.sa_sigaction == libc::SIG_DFL
    }
}

/// The console's thread blocks every signal, and a thread it starts does too.
fn start_watcher() -> io::Result<Watcher> {
    let (received, signals) = io::pipe()?;
    thread::Builder::new()
        .name("ripht-console-signals".to_owned())
        .spawn(move || end_after_consoles(received))?;

    Ok(Watcher {
        process: getpid(),
        signals,
    })
}

extern "C" fn on_signal(number: c_int) {
    let errno = Errno::last_raw();
    let watcher = WATCHER.get().and_then(Option::as_ref);
    if let Some(watcher) = watcher.filter(|watcher| watcher.process == getpid()) {
        let _ = write(&watcher.signals, &[number as u8]);
    } else if let Ok(number) = Signal::try_from(number) {
        end_by(number);
    }
    Errno::set_raw(errno);
}

/// Waits for a signal, closes the consoles and lets the signal end the process.
fn end_after_consoles(mut received: PipeReader) {
    let mut number = [0];
    if received.read_exact(&mut number).is_err() {
        return;
    }
    let open = consoles();
    for console in open.iter() {
        let _ = console.shutdown(Shutdown::Both);
    }
    let _ = CONSOLE_CLOSED.wait_timeout_while(open, CLOSE_LIMIT, |open| !open.is_empty());

    if let Ok(number) = Signal::try_from(c_int::from(number[0])) {
        end_by(number);
    }
}

/// Raises `number` with its default action. Async-signal-safe.
fn end_by(number: Signal) {
    let mut unblocked = SigSet::empty();
    unblocked.add(number);
    // SAFETY: the default action installs no handler.
    let _ = unsafe { signal(number, SigHandler::SigDfl) };
    let _ = unblocked.thread_unblock();
    let _ = raise(number);
}
