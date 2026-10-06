//! SIGINT and SIGTERM for a process that runs PHP on its main thread.
//!
//! [`observe`] installs one `sigaction` handler for both signals and starts the
//! `ripht-signals` watcher thread. The handler does the least a handler can: it
//! records the first signal and writes one byte to a self-pipe. Everything else
//! happens on the watcher, which never waits on the thread running PHP.
//!
//! ```text
//! kill -> on_signal -> self-pipe -> watcher
//!         watcher, first signal, a "signals" subscriber   frame it, start the stop bound
//!         watcher, first signal, no subscriber            forced exit
//!         watcher, second signal or the bound expired     forced exit
//! main  -> SignalWatch::settle                            the signal, if one arrived
//!       -> EngineProcess drop -> exit_by_signal           cooperative exit
//! ```
//!
//! The forced exit closes every reactor handle (giving up on a busy reactor lock
//! after [`RESET_WAIT`]), joins duplex handlers for [`HANDLER_JOIN`], restores the
//! standard descriptors' flags, writes one line to stderr, and re-raises the
//! signal with its default action. It never runs `exit`: atexit handlers and
//! static destructors would run while PHP is still executing on the main thread.
//! PHP shutdown functions, destructors, and output buffers do not run on this path.
//!
//! The signal mask is never changed and no signal is ignored, so a process the
//! script starts with `exec` or `proc_open` receives both signals with their
//! default action; a caught signal's handler is reset by `execve`. A child the
//! script forks with `pcntl_fork` shares the handler but not the watcher, so the
//! handler gives such a child the default action.
//!
//! A script that installs its own handler with `pcntl_signal` replaces this one
//! for that signal, and Ripht does not observe it. The `"signals"` endpoint
//! reads both dispositions when PHP subscribes: when neither handler is Ripht's,
//! it ends the subscription at once; when one is, it subscribes, and only that
//! signal is ever framed.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use libc::c_int;
use ripht_host::process::events::ObservedSignal;

use super::Floor;
use super::duplex::DuplexEndpoints;
use super::endpoint::DuplexSocket;
use super::protocol::signal_name;
use super::reactor::Reactor;
use super::sys;
use crate::extension::descriptor::{
    Capability, ExtensionDescriptor, ExtensionName, ExtensionVersion,
};
use crate::extension::error::ExtensionError;
use crate::extension::set::{EngineExtension, ExtensionRegistry};

/// How long the forced exit tries for the reactor lock before it moves on.
const RESET_WAIT: Duration = Duration::from_millis(100);

/// How long the forced exit waits for duplex handlers.
const HANDLER_JOIN: Duration = Duration::from_millis(500);

/// How long the forced exit sleeps between reactor lock attempts.
const RESET_RETRY: Duration = Duration::from_millis(2);

/// The duplex endpoint name PHP opens to receive signal frames.
const ENDPOINT: &str = "signals";

/// What the forced exit releases: the floor's reactor and duplex endpoints, when
/// the process has a floor. The watcher thread owns them for the process's life.
type Held = Option<(Arc<Reactor>, Arc<DuplexEndpoints>)>;

/// The pid that installed the handler. A process with another pid is a
/// `pcntl_fork` child, which the handler gives the default action.
/// It mirrors the process that installed the signal handler.
static OWNER_PID: AtomicI32 = AtomicI32::new(0);

/// The first signal number the handler received, or 0.
/// It mirrors the process's one signal disposition, which the handler reads.
static FIRST: AtomicI32 = AtomicI32::new(0);

/// The self-pipe's non-blocking write end, or -1 before [`observe`] made it.
/// It mirrors the process's one signal disposition, which the handler reads.
static PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

/// The watcher's [`State`].
/// It mirrors the process's one signal disposition.
static STATE: AtomicU8 = AtomicU8::new(State::Idle as u8);

/// Set once [`observe`] ran, so a second call is refused.
/// It mirrors the process's one signal disposition.
static OBSERVED: AtomicBool = AtomicBool::new(false);

/// Whether a watcher thread is reading the self-pipe.
/// It mirrors the process's one signal disposition.
static WATCHING: AtomicBool = AtomicBool::new(false);

/// The write side of every open `"signals"` subscription.
/// It moves with the process-facts row.
static SUBSCRIBERS: Mutex<Vec<Subscriber>> = Mutex::new(Vec::new());

/// Numbers subscriptions; it moves with the process-facts row.
static NEXT_SUBSCRIBER: AtomicU64 = AtomicU64::new(1);

struct Subscriber {
    id: u64,
    stream: UnixStream,
}

/// Where the watcher stands. Stored in [`STATE`] as its `u8` discriminant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum State {
    /// No signal has reached the watcher.
    Idle = 0,
    /// The first signal was framed to PHP; the cooperative bound is running.
    Signalled = 1,
    /// The run ended and main took the exit.
    Settled = 2,
    /// The forced exit is running.
    Forcing = 3,
}

impl State {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Idle,
            1 => Self::Signalled,
            2 => Self::Settled,
            _ => Self::Forcing,
        }
    }
}

/// What reached the watcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    /// A signal byte, and whether a subscriber was registered when it was read.
    Signal { subscribed: bool },
    /// The cooperative bound elapsed.
    BoundExpired,
    /// A framed signal reached no subscriber.
    Undelivered,
}

/// What the watcher does after a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// Frame the first signal to every subscriber and start the bound.
    Frame,
    /// Run the forced exit.
    Force,
    Nothing,
}

/// The watcher's transition for `event` in `state`.
///
/// Every signal after the first forces, including one that arrives after main
/// settled: the process is already on its way out, and a repeated signal must
/// not wait on a teardown that hangs.
fn on_event(state: State, event: Event) -> (State, Action) {
    match (state, event) {
        (State::Idle, Event::Signal { subscribed: true }) => (State::Signalled, Action::Frame),
        (State::Idle, Event::Signal { subscribed: false })
        | (State::Signalled | State::Settled, Event::Signal { .. })
        | (State::Signalled, Event::BoundExpired | Event::Undelivered) => {
            (State::Forcing, Action::Force)
        }
        (_, _) => (state, Action::Nothing),
    }
}

/// Main's transition when the run ended. A forced exit already running is
/// never taken back.
fn on_settle(state: State) -> State {
    match state {
        State::Forcing => State::Forcing,
        State::Idle | State::Signalled | State::Settled => State::Settled,
    }
}

/// Applies `transition` to [`STATE`] atomically and returns what it produced.
fn transition<T>(step: impl Fn(State) -> (State, T)) -> T {
    let mut current = STATE.load(Ordering::Acquire);

    loop {
        let (next, output) = step(State::from_u8(current));

        match STATE.compare_exchange_weak(current, next as u8, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return output,
            Err(actual) => current = actual,
        }
    }
}

fn signal_number(signal: ObservedSignal) -> c_int {
    match signal {
        ObservedSignal::Interrupt => libc::SIGINT,
        ObservedSignal::Terminate => libc::SIGTERM,
    }
}

fn observed(signo: c_int) -> Option<ObservedSignal> {
    match signo {
        libc::SIGINT => Some(ObservedSignal::Interrupt),
        libc::SIGTERM => Some(ObservedSignal::Terminate),
        _ => None,
    }
}

/// The first signal the handler received, if any.
fn first_signal() -> Option<ObservedSignal> {
    observed(FIRST.load(Ordering::Acquire))
}

/// The body of the frame that opens every subscription.
const SUBSCRIBED_BODY: &str = r#"{"kind":"subscribed"}"#;

/// The duplex frame for `signal`.
fn signal_frame(signal: ObservedSignal) -> Vec<u8> {
    frame(&format!(
        r#"{{"kind":"signal","signal":"{}"}}"#,
        signal_name(signal)
    ))
}

/// A duplex frame: a big-endian `u32` length, then the JSON `body`.
fn frame(body: &str) -> Vec<u8> {
    let length = u32::try_from(body.len()).unwrap_or(u32::MAX);
    let mut frame = Vec::with_capacity(4 + body.len());

    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(body.as_bytes());

    frame
}

#[cfg(target_os = "macos")]
fn errno_slot() -> *mut c_int {
    // SAFETY: `__error` returns the calling thread's errno slot; it takes no lock
    // and is async-signal-safe.
    unsafe { libc::__error() }
}

#[cfg(target_os = "linux")]
fn errno_slot() -> *mut c_int {
    // SAFETY: `__errno_location` returns the calling thread's errno slot; it takes
    // no lock and is async-signal-safe.
    unsafe { libc::__errno_location() }
}

/// The SIGINT and SIGTERM handler.
///
/// Async-signal-safe: it calls `getpid`, `sigaction`, `raise`, and `write`,
/// touches only lock-free atomics, allocates nothing, and has no panic path. It
/// preserves `errno` for the code it interrupted.
///
/// In a `pcntl_fork` child it restores the default action and re-raises, so the
/// child ends as it would without Ripht and never feeds the parent's watcher.
/// Otherwise it records the first signal and writes one byte, the signal number,
/// to the self-pipe on every delivery, so a second signal reaches the watcher
/// even while the first is being handled. A full pipe drops the byte; the pipe
/// holds far more deliveries than the watcher ever needs.
extern "C" fn on_signal(signo: c_int) {
    let errno = errno_slot();
    // SAFETY: `errno` is this thread's errno slot, valid for the thread's life.
    let saved = unsafe { *errno };

    // SAFETY: `getpid` has no preconditions and is async-signal-safe.
    if unsafe { libc::getpid() } != OWNER_PID.load(Ordering::Relaxed) {
        // SAFETY: `default_action` and `raise` are async-signal-safe system calls
        // on this process's own disposition; the signal stays blocked until this
        // handler returns, when the default action ends the child.
        unsafe {
            default_action(signo);
            libc::raise(signo);
        }
    } else {
        let _ = FIRST.compare_exchange(0, signo, Ordering::AcqRel, Ordering::Relaxed);
        let pipe = PIPE_WRITE.load(Ordering::Acquire);

        if pipe >= 0 {
            let byte = u8::try_from(signo).unwrap_or(0);

            // SAFETY: `pipe` is the self-pipe's write end, open for the life of the
            // process; the source is one byte on this stack frame. A non-blocking
            // write never parks the interrupted thread.
            unsafe {
                libc::write(pipe, (&raw const byte).cast(), 1);
            }
        }
    }

    // SAFETY: as above; restoring the saved value is a plain store.
    unsafe {
        *errno = saved;
    }
}

/// Sets `signo`'s disposition to the default action. Async-signal-safe.
///
/// # Safety
///
/// Callable from a signal handler; it only replaces this process's disposition
/// for `signo` and touches no Rust memory beyond its own stack frame.
unsafe fn default_action(signo: c_int) {
    // SAFETY: an all-zero `sigaction` is a valid empty action; `sa_sigaction` is
    // then set to SIG_DFL, which installs no handler.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };

    action.sa_sigaction = libc::SIG_DFL;

    // SAFETY: `action` is a valid action and the old-action pointer is null.
    unsafe {
        libc::sigaction(signo, &raw const action, std::ptr::null_mut());
    }
}

fn install_handler(signo: c_int) -> io::Result<()> {
    // SAFETY: an all-zero `sigaction` is a valid value to fill in.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    let handler: extern "C" fn(c_int) = on_signal;

    action.sa_sigaction = handler as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;

    // SAFETY: `sa_mask` is a valid `sigset_t` inside `action`.
    unsafe {
        libc::sigemptyset(&raw mut action.sa_mask);
    }

    // SAFETY: `action` names `on_signal`, an async-signal-safe `extern "C"`
    // function with no panic path; the old-action pointer is null.
    if unsafe { libc::sigaction(signo, &raw const action, std::ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Whether `signo`'s current handler is Ripht's.
fn handler_is_ours(signo: c_int) -> bool {
    // SAFETY: an all-zero `sigaction` is a valid value for the kernel to fill.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };

    // SAFETY: a null new action only queries; `current` is a valid out pointer.
    if unsafe { libc::sigaction(signo, std::ptr::null(), &raw mut current) } != 0 {
        return false;
    }

    let handler: extern "C" fn(c_int) = on_signal;

    current.sa_sigaction == handler as libc::sighandler_t
}

/// A close-on-exec pipe; the write end is non-blocking.
fn self_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends: [c_int; 2] = [-1, -1];

    #[cfg(target_os = "linux")]
    // SAFETY: `ends` is a valid two-element out array.
    let made = unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(target_os = "macos")]
    // SAFETY: `ends` is a valid two-element out array.
    let made = unsafe { libc::pipe(ends.as_mut_ptr()) };

    if made != 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: both descriptors were just returned by `pipe` and are owned here.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };

    #[cfg(target_os = "macos")]
    {
        set_fd_flag(&read, libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC)?;
        set_fd_flag(&write, libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC)?;
    }
    set_fd_flag(&write, libc::F_GETFL, libc::F_SETFL, libc::O_NONBLOCK)?;

    Ok((read, write))
}

fn set_fd_flag(fd: &OwnedFd, get: c_int, set: c_int, flag: c_int) -> io::Result<()> {
    // SAFETY: `fd` is owned and open; F_GETFD/F_GETFL only read its flags.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), get) };

    if flags < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: as above; F_SETFD/F_SETFL only rewrite its flags.
    if unsafe { libc::fcntl(fd.as_raw_fd(), set, flags | flag) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Why [`observe`] failed.
#[derive(Debug)]
pub(crate) enum ObserveError {
    /// Signals are already observed in this process.
    AlreadyObserved,
    /// The self-pipe, the watcher thread, or a handler could not be set up.
    Setup(io::Error),
}

/// Installs the handler for SIGINT and SIGTERM and starts the watcher, which
/// gives PHP `stop_bound` to end its run after the first signal is framed.
///
/// The self-pipe and the watcher exist before either handler is installed, so
/// no delivery is ever written to a pipe nobody reads. The watcher holds `floor`'s
/// reactor and duplex endpoints, which its forced exit releases.
pub(crate) fn observe(
    stop_bound: Duration,
    floor: Option<&Floor>,
) -> Result<SignalWatch, ObserveError> {
    if OBSERVED.swap(true, Ordering::AcqRel) {
        return Err(ObserveError::AlreadyObserved);
    }

    let (read, write) = self_pipe().map_err(ObserveError::Setup)?;

    // SAFETY: `getpid` has no preconditions.
    OWNER_PID.store(unsafe { libc::getpid() }, Ordering::Relaxed);
    PIPE_WRITE.store(write.as_raw_fd(), Ordering::Release);
    // The write end is referenced by the handler for the life of the process.
    std::mem::forget(write);

    let held: Held = floor.map(Floor::release_parts);

    thread::Builder::new()
        .name("ripht-signals".to_string())
        .spawn(move || watch(&read, stop_bound, &held))
        .map_err(ObserveError::Setup)?;
    WATCHING.store(true, Ordering::Release);

    for signo in [libc::SIGINT, libc::SIGTERM] {
        install_handler(signo).map_err(ObserveError::Setup)?;
    }

    Ok(SignalWatch { _private: () })
}

/// The watcher: reads signal bytes and the expiry of `stop_bound`, and acts on
/// each transition. A forced exit ends the process from here.
fn watch(pipe: &OwnedFd, stop_bound: Duration, held: &Held) {
    let mut deadline: Option<Instant> = None;
    let mut bytes = [0_u8; 16];

    loop {
        match wait_readable(pipe.as_raw_fd(), deadline) {
            Ok(Wake::Readable) => {}
            Ok(Wake::Expired) => {
                deadline = None;
                act(
                    transition(|state| on_event(state, Event::BoundExpired)),
                    held,
                );

                continue;
            }
            Ok(Wake::Early) => continue,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return stop_watching(),
        }

        // SAFETY: `pipe` is the self-pipe's read end, owned by this thread; the
        // buffer is `bytes`, valid for its length.
        let read = unsafe { libc::read(pipe.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };

        if read <= 0 {
            if read < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }

            return stop_watching();
        }

        for _ in 0..read {
            let subscribed = !subscribers().is_empty();

            if act(
                transition(|state| on_event(state, Event::Signal { subscribed })),
                held,
            ) {
                deadline = Instant::now().checked_add(stop_bound);
            }
        }
    }
}

/// Carries out `action`. Returns whether a frame reached a subscriber.
fn act(action: Action, held: &Held) -> bool {
    let signal = first_signal().unwrap_or(ObservedSignal::Interrupt);

    match action {
        Action::Nothing => false,
        Action::Force => forced_exit(signal, held),
        Action::Frame => {
            if deliver(signal) {
                return true;
            }

            act(
                transition(|state| on_event(state, Event::Undelivered)),
                held,
            )
        }
    }
}

/// Writes `signal`'s frame to every subscriber without blocking. A subscriber
/// the frame does not reach whole is shut down, so PHP reads end-of-file rather
/// than a torn frame. Returns whether any subscriber received it.
fn deliver(signal: ObservedSignal) -> bool {
    let frame = signal_frame(signal);
    let mut delivered = false;

    for subscriber in subscribers().iter() {
        if send_whole(&subscriber.stream, &frame) {
            delivered = true;
        } else {
            let _ = subscriber.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    delivered
}

/// Sends `frame` on `stream` in one non-blocking call. Returns whether all of
/// it was sent.
///
/// On macOS the call is non-blocking only on a socket in non-blocking mode:
/// `send` there honors `O_NONBLOCK` and not `MSG_DONTWAIT` when the peer's
/// buffer is full (measured on macOS 26; Linux documents `MSG_DONTWAIT` for
/// `send`). Every subscriber socket is put in that mode by [`serve_registered`]
/// before anything is sent on it.
fn send_whole(stream: &UnixStream, frame: &[u8]) -> bool {
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
    #[cfg(target_os = "macos")]
    let flags = libc::MSG_DONTWAIT;

    // SAFETY: `stream` is an open socket borrowed for the call; the buffer is
    // `frame`, valid for its length.
    let sent = unsafe {
        libc::send(
            stream.as_raw_fd(),
            frame.as_ptr().cast(),
            frame.len(),
            flags,
        )
    };

    usize::try_from(sent).is_ok_and(|sent| sent == frame.len())
}

/// Why [`wait_readable`] returned.
enum Wake {
    Readable,
    /// The deadline passed.
    Expired,
    /// The wait timed out before the deadline, from rounding; wait again.
    Early,
}

/// Blocks until `fd` is readable or `deadline` passes.
fn wait_readable(fd: RawFd, deadline: Option<Instant>) -> io::Result<Wake> {
    let timeout = match deadline {
        None => -1,
        Some(deadline) => {
            let left = deadline.saturating_duration_since(Instant::now());

            c_int::try_from(left.as_millis().saturating_add(1)).unwrap_or(c_int::MAX)
        }
    };
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };

    // SAFETY: `poll` is one valid `pollfd` for the duration of the call.
    let ready = unsafe { libc::poll(&raw mut poll, 1, timeout) };

    match ready {
        0 if deadline.is_some_and(|deadline| Instant::now() >= deadline) => Ok(Wake::Expired),
        0 => Ok(Wake::Early),
        ready if ready > 0 => Ok(Wake::Readable),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The watcher cannot read the pipe: hand both signals back to their default
/// action, so a signal still ends the process instead of vanishing into a pipe
/// nobody reads.
fn stop_watching() {
    WATCHING.store(false, Ordering::Release);

    for signo in [libc::SIGINT, libc::SIGTERM] {
        if handler_is_ours(signo) {
            // SAFETY: only this process's disposition for `signo` changes.
            unsafe { default_action(signo) };
        }
    }
}

/// Releases what PHP holds without waiting on the thread running it: closes the
/// reactor's handles unless its lock stays busy for `reset_wait`, joins duplex
/// handlers for up to `join`, and restores the standard descriptors' flags. Each
/// step runs whatever the one before it managed. The reset restores the flags
/// too; the restore after the join covers a descriptor PHP adopts while the
/// handlers are joined, since PHP keeps running on its own thread.
fn release(held: &Held, reset_wait: Duration, join: Duration) {
    if let Some((reactor, endpoints)) = held {
        let _ = reactor.reset_within(reset_wait, RESET_RETRY);
        let _ = endpoints.join_handlers(join);
    }

    sys::std_reset();
}

/// The forced exit: [`release`], one line on stderr, then the signal's default
/// action.
fn forced_exit(signal: ObservedSignal, held: &Held) -> ! {
    release(held, RESET_WAIT, HANDLER_JOIN);
    write_notice(signal);
    exit_by_signal(signal)
}

/// Writes the forced exit's line with one `write(2)`, which takes no lock and
/// cannot block on Rust's stderr buffer.
fn write_notice(signal: ObservedSignal) {
    let line: &[u8] = match signal {
        ObservedSignal::Interrupt => b"ripht: SIGINT, exiting without PHP shutdown\n",
        ObservedSignal::Terminate => b"ripht: SIGTERM, exiting without PHP shutdown\n",
    };

    // SAFETY: fd 2 is a descriptor number; the buffer is a static slice valid for
    // its length. A closed or full stderr loses the line and nothing else.
    unsafe {
        libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());
    }
}

/// Ends the process by `signal` with its default action, so a shell sees
/// `128 + n`. Falls back to `_exit(128 + n)` if the signal does not end it.
///
/// Run it once the process has released what it holds: a binary's `main` calls
/// it after its [`EngineProcess`](super::EngineProcess) dropped, with the
/// signal [`SignalWatch::settle`] returned. No atexit handler or static
/// destructor runs.
pub fn exit_by_signal(signal: ObservedSignal) -> ! {
    let signo = signal_number(signal);

    // SAFETY: `default_action` replaces this process's disposition for `signo`;
    // the set is a valid `sigset_t` on this stack frame, and unblocking `signo`
    // on this thread lets `raise` deliver it at once. `_exit` ends the process
    // without running any Rust or C destructor.
    unsafe {
        default_action(signo);

        let mut unblock: libc::sigset_t = std::mem::zeroed();

        libc::sigemptyset(&raw mut unblock);
        libc::sigaddset(&raw mut unblock, signo);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const unblock, std::ptr::null_mut());
        libc::raise(signo);
        libc::_exit(128 + signo)
    }
}

/// Whether this process's watcher is reading the self-pipe. A process spawned
/// by `ripht_process_run` never observed signals, and a `pcntl_fork` child
/// inherits the flag but not the watcher thread, so both answer `false`.
fn watcher_is_live() -> bool {
    // SAFETY: `getpid` has no preconditions.
    WATCHING.load(Ordering::Acquire)
        && unsafe { libc::getpid() } == OWNER_PID.load(Ordering::Relaxed)
}

fn subscribers() -> MutexGuard<'static, Vec<Subscriber>> {
    SUBSCRIBERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Observation of SIGINT and SIGTERM, from
/// [`EngineProcess::observe_signals`](super::EngineProcess::observe_signals).
///
/// While PHP runs, the first signal is framed to every `"signals"` subscriber;
/// with none, or on a second signal, or when PHP has not ended its run within
/// the host's stop bound, the process exits by the signal at once. When the run ends,
/// [`settle`](Self::settle) says whether a signal arrived: if one did, the
/// process's exit is the signal's whatever PHP returned, and `main` ends it with
/// [`exit_by_signal`] after its engine process dropped.
#[derive(Debug)]
#[must_use = "settle the watch when the run ends"]
pub struct SignalWatch {
    _private: (),
}

impl SignalWatch {
    /// Ends the watch's cooperative window and returns the first signal that
    /// arrived, if any. A signal after this forces the exit.
    #[must_use]
    pub fn settle(self) -> Option<ObservedSignal> {
        transition(|state| (on_settle(state), ()));

        first_signal()
    }
}

/// Registers the `"signals"` duplex endpoint.
///
/// A PHP runtime opens it to receive SIGINT and SIGTERM as frames while its run
/// is live: `[u32-BE length]{"kind":"signal","signal":"interrupt"|"terminate"}`.
/// Every subscription opens with one `[u32-BE length]{"kind":"subscribed"}`
/// frame, written once the subscriber is registered; no signal frame precedes it.
/// It frames nothing unless the process observes signals
/// ([`EngineProcess::observe_signals`](super::EngineProcess::observe_signals));
/// until then, and when the script's own `pcntl_signal` handlers own both
/// signals, an open subscription ends at once and PHP reads end-of-file.
///
/// Named `ripht-signal-endpoint`, version `1.0.0`; declares
/// [`Capability::Duplex`] and requires `ripht-runtime-floor`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SignalEndpoint;

impl EngineExtension for SignalEndpoint {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("ripht-signal-endpoint").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::Duplex)
        .requires(
            ExtensionName::new("ripht-runtime-floor").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.duplex()?.endpoint(ENDPOINT, signal_subscriber)
    }
}

/// Serves one `"signals"` subscription: registers a duplicate of the socket as
/// a subscriber and writes the `subscribed` frame under one hold of the
/// subscriber lock, reads until PHP closes its end, then deregisters; a
/// `subscribed` frame that cannot be written ends the subscription instead.
/// Bytes PHP sends are discarded. In a process whose watcher is not live — one that never
/// observed signals, or a forked child — it returns at once and PHP reads
/// end-of-file.
///
/// [`deliver`] takes the same lock, so a signal frame never precedes the
/// `subscribed` frame: a signal PHP sees after it is cooperative, and a signal
/// before it met no subscriber and forced the exit.
///
/// The read waits in `poll(2)` with no timeout and then reads without blocking, so
/// an idle subscriber never wakes: a blocking `recv` can miss the end-of-stream
/// wakeup on macOS, and a receive timeout that works around it wakes the thread
/// twenty times a second for as long as the subscription lives. The socket is in
/// non-blocking mode, so the watcher's writes never block on it either.
///
/// Public for a host that registers the `"signals"` endpoint under its own
/// extension and runs this handler from its own.
#[doc(hidden)]
pub fn signal_subscriber(socket: DuplexSocket) {
    if !watcher_is_live() || !(handler_is_ours(libc::SIGINT) || handler_is_ours(libc::SIGTERM)) {
        return;
    }

    let Ok(stream) = socket.into_std() else {
        return;
    };
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    serve_registered(&stream, writer);
}

/// Registers `writer` with the list the watcher frames signals to under an id no other
/// subscriber holds, acknowledges it, reads `stream` until the peer ends it, and removes
/// the registration again, so a signal never writes to a closed peer. The id, the
/// registration and the removal live here together: a caller that skipped this function
/// would leave a subscriber nobody frames a signal to, and one that chose the id could
/// hand two subscribers the same one, so that ending either removed both.
///
/// The `subscribed` frame is written under the list's lock, as [`deliver`] takes it, so a
/// signal frame never precedes it. A frame that cannot be written ends the subscription
/// before it registers. The socket is put in non-blocking mode first (`writer` and
/// `stream` share one open file description), so that no write on it can block the
/// thread holding the list's lock: see [`send_whole`]. The reads are unaffected, since
/// they wait in `poll(2)` and read with `MSG_DONTWAIT`.
fn serve_registered(stream: &UnixStream, writer: UnixStream) {
    if writer.set_nonblocking(true).is_err() {
        return;
    }

    let id = NEXT_SUBSCRIBER.fetch_add(1, Ordering::Relaxed);

    {
        let mut subscribers = subscribers();

        if !send_whole(&writer, &frame(SUBSCRIBED_BODY)) {
            return;
        }

        subscribers.push(Subscriber { id, stream: writer });
    }

    read_subscriber(stream);

    subscribers().retain(|subscriber| subscriber.id != id);
}

/// What the subscriber thread waits in between reads: `poll(2)` on `fd` with no timeout.
///
/// A thread blocked in `recv` on an AF_UNIX stream socket can miss the wakeup for the
/// peer's end of stream on macOS (measured: 61 lost in 400,000 half-closes; none in
/// 400,000 with `poll` and a non-blocking `recv`), so the thread waits here. A receive
/// timeout would also work, but it wakes the thread every interval for as long as the
/// subscription lives.
fn subscriber_wait(fd: RawFd) -> io::Result<()> {
    #[cfg(test)]
    waits::record(fd);

    wait_readable(fd, None).map(drop)
}

/// How often each descriptor entered [`subscriber_wait`], so a test can see that the
/// production read loop waits through it, and how many times.
#[cfg(test)]
mod waits {
    use std::collections::HashMap;
    use std::os::fd::RawFd;
    use std::sync::{Mutex, PoisonError};

    static ENTERED: Mutex<Option<HashMap<RawFd, u64>>> = Mutex::new(None);

    pub(super) fn record(fd: RawFd) {
        *ENTERED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(HashMap::new)
            .entry(fd)
            .or_default() += 1;
    }

    pub(super) fn entered(fd: RawFd) -> u64 {
        ENTERED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|entered| entered.get(&fd).copied())
            .unwrap_or(0)
    }

    pub(super) fn forget(fd: RawFd) {
        if let Some(entered) = ENTERED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            entered.remove(&fd);
        }
    }
}

/// Reads and discards what the peer sends until its end of stream, whether it closed the
/// socket or only half-closed its write side: [`subscriber_wait`], then a read that never
/// blocks.
fn read_subscriber(stream: &UnixStream) {
    let fd = stream.as_raw_fd();

    read_until_end(&mut NonBlockingRead(stream), || subscriber_wait(fd));
}

/// Reads a socket with `MSG_DONTWAIT` on every call, leaving the descriptor's own
/// flags alone: the watcher writes the same open file description.
struct NonBlockingRead<'a>(&'a UnixStream);

impl Read for NonBlockingRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: the socket is open for the borrow; the buffer is valid for its length.
        let read = unsafe {
            libc::recv(
                self.0.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_DONTWAIT,
            )
        };

        usize::try_from(read).map_err(|_| io::Error::last_os_error())
    }
}

/// Discards what `reader` yields until its end of stream or a read error, calling
/// `wait` before every read. A wait or a read that is interrupted, would block, or
/// times out is retried.
fn read_until_end(reader: &mut impl Read, mut wait: impl FnMut() -> io::Result<()>) {
    let mut discard = [0_u8; 256];

    loop {
        match wait() {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }

        match reader.read(&mut discard) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsRawFd, OwnedFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::{Duration, Instant};

    use ripht_host::process::events::ObservedSignal;

    use super::{
        Action, Event, Held, NonBlockingRead, SUBSCRIBED_BODY, State, frame, on_event, on_settle,
        read_subscriber, read_until_end, release, serve_registered, signal_frame, subscriber_wait,
        subscribers,
    };
    use crate::extension::floor::duplex::DuplexEndpoints;
    use crate::extension::floor::reactor::Reactor;
    use crate::extension::floor::test_globals;
    use std::sync::Arc;

    /// A floor's reactor and duplex endpoints, as the watcher holds them.
    fn held() -> (Arc<Reactor>, Arc<DuplexEndpoints>, Held) {
        let reactor = Arc::new(Reactor::new());
        let endpoints = Arc::new(DuplexEndpoints::new());
        let held = Some((Arc::clone(&reactor), Arc::clone(&endpoints)));

        (reactor, endpoints, held)
    }

    fn nonblocking(fd: RawFd) -> bool {
        // SAFETY: F_GETFL only reads the open-file flags of `fd`.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };

        assert!(flags >= 0, "F_GETFL on {fd}");

        flags & libc::O_NONBLOCK != 0
    }

    /// A pipe's write end, standing in for fd 0, 1, or 2 so the test never
    /// changes the runner's own descriptors, adopted non-blocking.
    fn adopted_pipe(reactor: &Reactor) -> (std::io::PipeReader, OwnedFd) {
        let (reader, writer) = std::io::pipe().expect("pipe");
        let source = OwnedFd::from(writer);

        reactor
            .adopt_as_std(source.as_raw_fd())
            .expect("adopt the pipe");
        assert!(nonblocking(source.as_raw_fd()), "adoption sets O_NONBLOCK");

        (reader, source)
    }

    const SIGNAL: Event = Event::Signal { subscribed: true };
    const UNSUBSCRIBED: Event = Event::Signal { subscribed: false };

    #[test]
    fn first_signal_with_a_subscriber_frames_it() {
        assert_eq!(
            on_event(State::Idle, SIGNAL),
            (State::Signalled, Action::Frame)
        );
    }

    #[test]
    fn no_subscriber_forces_on_first_signal() {
        assert_eq!(
            on_event(State::Idle, UNSUBSCRIBED),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn second_signal_forces_from_signalled() {
        assert_eq!(
            on_event(State::Signalled, SIGNAL),
            (State::Forcing, Action::Force)
        );
        assert_eq!(
            on_event(State::Signalled, UNSUBSCRIBED),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn bound_expiry_forces_from_signalled() {
        assert_eq!(
            on_event(State::Signalled, Event::BoundExpired),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn an_undelivered_frame_forces() {
        assert_eq!(
            on_event(State::Signalled, Event::Undelivered),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn bound_expiry_after_settle_is_ignored() {
        assert_eq!(
            on_event(State::Settled, Event::BoundExpired),
            (State::Settled, Action::Nothing)
        );
    }

    #[test]
    fn a_signal_after_settle_forces() {
        assert_eq!(
            on_event(State::Settled, SIGNAL),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn nothing_moves_a_forced_exit() {
        for event in [
            SIGNAL,
            UNSUBSCRIBED,
            Event::BoundExpired,
            Event::Undelivered,
        ] {
            assert_eq!(
                on_event(State::Forcing, event),
                (State::Forcing, Action::Nothing)
            );
        }
    }

    #[test]
    fn settle_after_forcing_refuses() {
        assert_eq!(on_settle(State::Forcing), State::Forcing);
    }

    #[test]
    fn settle_ends_the_cooperative_window() {
        for state in [State::Idle, State::Signalled, State::Settled] {
            assert_eq!(on_settle(state), State::Settled);
        }
    }

    #[test]
    fn the_frame_is_length_prefixed_json() {
        let frame = signal_frame(ObservedSignal::Terminate);
        let body = br#"{"kind":"signal","signal":"terminate"}"#;

        assert_eq!(
            &frame[..4],
            &u32::try_from(body.len()).expect("fits").to_be_bytes()
        );
        assert_eq!(&frame[4..], body);
    }

    #[test]
    fn the_subscribed_frame_is_length_prefixed_json() {
        let frame = frame(SUBSCRIBED_BODY);
        let body = br#"{"kind":"subscribed"}"#;

        assert_eq!(
            &frame[..4],
            &u32::try_from(body.len()).expect("fits").to_be_bytes()
        );
        assert_eq!(&frame[4..], body);
    }

    #[test]
    fn a_busy_reactor_lock_never_stalls_the_forced_exit() {
        let _globals = test_globals();
        let (reactor, _endpoints, held) = held();

        reactor.hold_lock_while(|| {
            assert!(
                !reactor.reset_within(Duration::from_millis(10), Duration::from_millis(2)),
                "the busy lock was reported as taken"
            );

            let started = Instant::now();

            release(&held, Duration::from_millis(20), Duration::from_millis(20));

            assert!(
                started.elapsed() < Duration::from_millis(500),
                "release waited {:?} on a busy reactor lock",
                started.elapsed()
            );
        });
    }

    #[test]
    fn the_forced_release_leaves_the_flags_blocking_with_the_reactor_lock_busy() {
        let _globals = test_globals();
        let (reactor, _endpoints, held) = held();
        let (_reader, source) = adopted_pipe(&reactor);

        reactor.hold_lock_while(|| {
            release(&held, Duration::from_millis(10), Duration::from_millis(10));
        });

        assert!(
            !nonblocking(source.as_raw_fd()),
            "the adopted descriptor is still non-blocking after a release that never took the reactor lock"
        );

        reactor.reset();
    }

    /// PHP keeps running while the forced exit joins duplex handlers, so a
    /// standard descriptor can be adopted after the reactor was reset. A handler
    /// stands in for that adoption: it waits for the reset's restore, adopts the
    /// descriptor again, and ends inside the join window.
    #[test]
    fn an_adoption_during_the_handler_join_is_restored_too() {
        let _globals = test_globals();
        let (reactor, endpoints, held) = held();
        let (_reader, source) = adopted_pipe(&reactor);
        let fd = source.as_raw_fd();
        let adopter = Arc::clone(&reactor);

        endpoints.track_handler(move || {
            let deadline = Instant::now() + Duration::from_secs(5);

            while nonblocking(fd) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }

            adopter.adopt_as_std(fd).expect("adopt the pipe again");
        });

        release(&held, Duration::from_millis(100), Duration::from_secs(5));

        assert!(
            !nonblocking(fd),
            "an adoption that landed during the handler join outlived the release"
        );

        reactor.reset();
    }

    /// Yields each scripted result once, then end of stream.
    struct Scripted(Vec<std::io::Result<usize>>);

    impl std::io::Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }

            self.0.remove(0).inspect(|&len| buf[..len].fill(b'x'))
        }
    }

    #[test]
    fn a_timed_out_read_is_retried_until_end_of_stream() {
        use std::io::{Error, ErrorKind};

        let mut reader = Scripted(vec![
            Err(Error::from(ErrorKind::WouldBlock)),
            Ok(3),
            Err(Error::from(ErrorKind::TimedOut)),
            Err(Error::from(ErrorKind::Interrupted)),
            Ok(5),
        ]);

        read_until_end(&mut reader, || Ok(()));

        assert!(reader.0.is_empty(), "every scripted read was consumed");
    }

    fn pair() -> (
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
    ) {
        std::os::unix::net::UnixStream::pair().expect("socketpair")
    }

    /// Runs `body` on a thread and returns whether it finished within `within`.
    fn finishes_within(
        within: Duration,
        body: impl FnOnce() + Send + 'static,
    ) -> (bool, thread::JoinHandle<()>) {
        let (done, finished) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            body();
            let _ = done.send(());
        });

        (finished.recv_timeout(within).is_ok(), handle)
    }

    #[test]
    fn the_subscriber_wait_has_no_timeout() {
        let (local, peer) = pair();
        let fd = local.as_raw_fd();
        let (returned, handle) = finishes_within(Duration::from_millis(400), move || {
            subscriber_wait(fd).expect("wait");
            drop(local);
        });

        assert!(!returned, "an idle subscriber wait returned on its own");
        drop(peer);
        handle.join().expect("waiter");
    }

    #[test]
    fn the_subscriber_wait_returns_for_data_and_for_end_of_stream() {
        use std::io::Write;

        let (local, mut peer) = pair();
        peer.write_all(b"x").expect("write");
        subscriber_wait(local.as_raw_fd()).expect("data");
        drop(peer);
        subscriber_wait(local.as_raw_fd()).expect("end of stream");
    }

    #[test]
    fn an_interrupted_wait_is_retried_and_the_subscriber_goes_on() {
        let mut reader = Scripted(vec![Ok(2), Ok(1)]);
        let mut waits = vec![
            Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
            Ok(()),
            Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
            Ok(()),
            Ok(()),
        ];

        read_until_end(&mut reader, || waits.remove(0));

        assert!(reader.0.is_empty(), "every scripted read was consumed");
        assert!(waits.is_empty(), "every scripted wait was consumed");
    }

    #[test]
    fn a_wait_that_fails_for_good_ends_the_subscriber() {
        let mut reader = Scripted(vec![Ok(1)]);

        read_until_end(&mut reader, || {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });

        assert_eq!(reader.0.len(), 1, "no read followed the failed wait");
    }

    #[test]
    fn a_non_blocking_read_of_an_idle_socket_would_block() {
        use std::io::Read;

        let (local, _peer) = pair();
        let (returned, handle) = finishes_within(Duration::from_millis(500), move || {
            let error = NonBlockingRead(&local)
                .read(&mut [0_u8; 8])
                .expect_err("nothing to read");

            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        });

        assert!(returned, "the read of an idle socket blocked");
        handle.join().expect("reader");
    }

    #[test]
    fn the_subscriber_read_keeps_waiting_through_data_and_idle_until_the_peer_ends() {
        use std::io::Write;

        let (local, mut peer) = pair();
        let fd = local.as_raw_fd();
        super::waits::forget(fd);
        let (returned, handle) = finishes_within(Duration::from_millis(500), move || {
            read_subscriber(&local);
        });
        assert!(!returned, "an idle subscriber read returned on its own");
        let idle = super::waits::entered(fd);
        peer.write_all(b"ignored").expect("write");
        thread::sleep(Duration::from_millis(100));
        drop(peer);
        handle.join().expect("reader");

        assert_eq!(
            idle, 1,
            "the production read loop passed through the shared wait {idle} times while idle"
        );
    }

    /// The peer ends the stream three ways: a close, a half-close after a write, and a
    /// half-close with nothing written. Each must end the subscriber at once, however often
    /// the kernel loses a wakeup for a blocked `recv`.
    #[test]
    fn every_way_a_peer_ends_the_stream_ends_the_subscriber() {
        use std::io::Write;
        use std::net::Shutdown;

        for round in 0..3_000 {
            for way in 0..3 {
                let (local, mut peer) = pair();
                let reader = thread::spawn(move || read_subscriber(&local));

                match way {
                    0 => drop(peer),
                    1 => {
                        peer.write_all(b"frame").expect("write");
                        peer.shutdown(Shutdown::Write).expect("half-close");
                    }
                    _ => peer.shutdown(Shutdown::Write).expect("half-close"),
                }

                let deadline = Instant::now() + Duration::from_secs(5);
                while !reader.is_finished() {
                    assert!(
                        Instant::now() < deadline,
                        "round {round}, way {way}: the subscriber missed the end of stream"
                    );
                    thread::sleep(Duration::from_micros(200));
                }
                reader.join().expect("reader");
            }
        }
    }

    /// The id the list the watcher frames signals to holds for the subscriber whose write
    /// side is `fd`. A descriptor is unique while it is open, so this identifies a serving
    /// subscriber; an ended one is looked up by the id it had, which is never reused.
    fn registered_id(fd: RawFd) -> Option<u64> {
        subscribers()
            .iter()
            .find(|subscriber| subscriber.stream.as_raw_fd() == fd)
            .map(|subscriber| subscriber.id)
    }

    fn still_registered(id: u64) -> bool {
        subscribers().iter().any(|subscriber| subscriber.id == id)
    }

    /// Reads the `subscribed` frame from `peer`. The read is bounded so that a subscriber
    /// which never acknowledges fails the test instead of hanging the test binary; nothing
    /// in production waits here.
    fn read_acknowledgement(peer: &mut UnixStream) {
        use std::io::Read;

        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("bound the acknowledgement read");
        let mut acknowledged = [0_u8; 64];
        let read = peer
            .read(&mut acknowledged)
            .expect("the subscribed frame arrived within 5 s");

        assert_eq!(
            &acknowledged[..read],
            &frame(SUBSCRIBED_BODY)[..],
            "the subscription was acknowledged"
        );
    }

    /// Fills `socket`'s send buffer, so that the next non-blocking send on it fails.
    fn fill_send_buffer(socket: &UnixStream) {
        use std::io::Write;

        socket.set_nonblocking(true).expect("non-blocking");
        for chunk in [4_096, 256, 1] {
            let bytes = vec![0_u8; chunk];
            while (&*socket).write(&bytes).is_ok() {}
        }
        socket.set_nonblocking(false).expect("blocking");
    }

    /// A subscriber is registered while it serves, acknowledged first, and removed when it ends.
    #[test]
    fn a_subscriber_is_registered_while_it_serves_and_removed_when_it_ends() {
        let (local, mut peer) = pair();
        let writer = local.try_clone().expect("clone");
        let fd = writer.as_raw_fd();
        let server = thread::spawn(move || serve_registered(&local, writer));

        read_acknowledgement(&mut peer);
        let id = registered_id(fd).expect("a live subscriber is registered");
        drop(peer);
        server.join().expect("server");

        assert!(
            !still_registered(id),
            "the ended subscriber is still registered"
        );
    }

    /// A `subscribed` frame that cannot be written ends the subscription before it registers.
    /// The acknowledgement goes to a socket whose send buffer is full, so the write fails
    /// while the socket's peer stays open: a subscriber registered despite that keeps its
    /// write side open, and the peer never reads end of stream. The read socket's peer stays
    /// open too, so such a subscriber would still be serving. The socket is handed over in
    /// blocking mode, as `DuplexSocket::into_std` hands it to production: on macOS a write
    /// with `MSG_DONTWAIT` blocks on such a socket unless the subscriber switched its mode.
    #[test]
    fn a_subscriber_whose_acknowledgement_fails_is_never_registered() {
        use std::io::Read;

        let (local, peer) = pair();
        let (writer, mut acknowledgements) = pair();
        fill_send_buffer(&writer);
        acknowledgements
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("bound the drain");
        let (returned, server) = finishes_within(Duration::from_secs(5), move || {
            serve_registered(&local, writer);
        });
        let mut drained = [0_u8; 4_096];
        let end = loop {
            match acknowledgements.read(&mut drained) {
                Ok(0) => break Ok(()),
                Ok(_) => {}
                Err(error) => break Err(error),
            }
        };
        drop(peer);
        drop(acknowledgements);
        server.join().expect("server");

        assert!(
            returned,
            "a subscriber whose acknowledgement failed went on serving"
        );
        assert!(
            end.is_ok(),
            "a subscriber whose acknowledgement failed stayed registered: {end:?}"
        );
    }

    /// The `subscribed` frame is written under the list's lock, as `deliver` takes it, so a
    /// signal frame never lands between the acknowledgement and the registration.
    #[test]
    fn the_acknowledgement_is_written_under_the_list_lock() {
        use std::io::Read;

        let (local, mut peer) = pair();
        let writer = local.try_clone().expect("clone");
        let fd = writer.as_raw_fd();
        let held = subscribers();
        let server = thread::spawn(move || serve_registered(&local, writer));

        peer.set_read_timeout(Some(Duration::from_millis(300)))
            .expect("bound the read");
        let early = peer.read(&mut [0_u8; 64]);
        assert!(
            early.is_err(),
            "the subscription was acknowledged while the list was locked: {early:?}"
        );
        drop(held);
        read_acknowledgement(&mut peer);
        let id = registered_id(fd).expect("a live subscriber is registered");
        drop(peer);
        server.join().expect("server");

        assert!(
            !still_registered(id),
            "the ended subscriber is still registered"
        );
    }

    /// Two subscribers served at once hold distinct ids, and ending one leaves the other.
    #[test]
    fn ending_one_subscriber_leaves_another_registered() {
        let (local_a, mut peer_a) = pair();
        let (local_b, mut peer_b) = pair();
        let writer_a = local_a.try_clone().expect("clone");
        let writer_b = local_b.try_clone().expect("clone");
        let (fd_a, fd_b) = (writer_a.as_raw_fd(), writer_b.as_raw_fd());
        let server_a = thread::spawn(move || serve_registered(&local_a, writer_a));
        let server_b = thread::spawn(move || serve_registered(&local_b, writer_b));

        read_acknowledgement(&mut peer_a);
        read_acknowledgement(&mut peer_b);
        let a = registered_id(fd_a).expect("the first subscriber is registered");
        let b = registered_id(fd_b).expect("the second subscriber is registered");
        assert_ne!(a, b, "two subscribers share one id");

        drop(peer_a);
        server_a.join().expect("first server");
        assert!(
            !still_registered(a),
            "the ended subscriber is still registered"
        );
        assert!(still_registered(b), "ending one subscriber removed another");

        drop(peer_b);
        server_b.join().expect("second server");
        assert!(
            !still_registered(b),
            "the ended subscriber is still registered"
        );
    }
}
