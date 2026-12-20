//! SIGINT and SIGTERM for a process that runs PHP on its main thread.
//!
//! [`observe`] installs one `sigaction` handler for both signals and starts the
//! `ripht-signals` watcher thread. The handler does the least a handler can: it
//! records the first signal and writes one delivery byte to a self-pipe. Everything else
//! happens on the watcher, which never waits on the thread running PHP.
//!
//! ```text
//! kill -> on_signal -> self-pipe -> watcher
//!         watcher, first signal, a "signals" subscriber   frame it, start the stop bound
//!         watcher, first signal, no subscriber            forced exit
//!         watcher, final stop-window tail                 release floor handles
//!         watcher, second signal or the bound expired     forced exit
//! main  -> SignalWatch::settle                            the signal, if one arrived
//!       -> EngineProcess drop -> exit_by_signal           cooperative exit
//! ```
//!
//! One-budget observation reserves the last [`ONE_BUDGET_CLEANUP`] of the same
//! absolute stop window to release floor handles and let handler threads restore
//! resources; it adds no grace after the deadline. The forced exit then makes one
//! non-blocking release attempt, restores the standard descriptors' flags, writes
//! one line to stderr, and re-raises the signal with its default action. It never
//! runs `exit`: atexit handlers and static destructors would run while PHP is still
//! executing on the main thread. PHP shutdown functions, destructors, and output
//! buffers do not run on this path.
//!
//! The watcher blocks both signals, so one the script blocks on the main thread
//! stays pending there. The main thread's mask is the script's own and no signal is
//! ignored, so a process the script starts with `exec` or `proc_open` receives both
//! signals with their default action; a caught signal's handler is reset by
//! `execve`. A child the script forks with `pcntl_fork` shares the handler but not
//! the watcher, so the handler gives such a child the default action.
//!
//! A script that installs its own handler with `pcntl_signal` replaces this one
//! for that signal, and Ripht does not observe it. The `"signals"` endpoint
//! reads both dispositions when PHP subscribes: when neither handler is Ripht's,
//! it ends the subscription at once; when one is, it subscribes, and only that
//! signal is ever framed.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use libc::c_int;
use ripht_host::process::events::ObservedSignal;

use super::duplex::DuplexEndpoints;
use super::endpoint::DuplexSocket;
use super::protocol::signal_name;
use super::reactor::Reactor;
use super::sys;
use super::{Floor, SignalShutdown, SignalStop};
use crate::extension::descriptor::{
    Capability, ExtensionDescriptor, ExtensionName, ExtensionVersion,
};
use crate::extension::error::ExtensionError;
use crate::extension::set::{EngineExtension, ExtensionRegistry};

/// How long the forced exit sleeps between reactor lock attempts.
const RESET_RETRY: Duration = Duration::from_millis(2);

/// The tail of the one-budget stop window reserved for releasing floor handles
/// and letting their handler threads restore process resources. This replaces
/// the old grace that ran after the stop bound; the force deadline does not move.
const ONE_BUDGET_CLEANUP: Duration = Duration::from_millis(600);

/// How much of [`ONE_BUDGET_CLEANUP`] may be spent acquiring the reactor lock.
const ONE_BUDGET_RESET_WAIT: Duration = Duration::from_millis(100);

/// The duplex endpoint name PHP opens to receive signal frames.
const ENDPOINT: &str = "signals";

/// A watcher-control byte; signal-delivery bytes are nonzero.
const DEADLINE_CHANGED: u8 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum SignalDelivery {
    First = 1,
    Repeated = 2,
}

/// What the forced exit releases: the floor's reactor and duplex endpoints, when
/// the process has a floor. The watcher thread owns them for the process's life.
type Held = Option<(Arc<Reactor>, Arc<DuplexEndpoints>)>;

/// The pid that installed the handler. A process with another pid is a
/// `pcntl_fork` child, which the handler gives the default action.
/// It mirrors the process that installed the signal handler.
static OWNER_PID: AtomicI32 = AtomicI32::new(0);

/// Whether a forced exit writes its line on stderr. It mirrors the process's
/// one forced exit.
pub(crate) static ANNOUNCE_FORCED_EXIT: AtomicBool = AtomicBool::new(true);

/// The first signal number the handler received, or 0.
/// It mirrors the process's one signal disposition, which the handler reads.
static FIRST: AtomicI32 = AtomicI32::new(0);

/// The self-pipe's non-blocking write end, or -1 before [`observe`] made it.
/// It mirrors the process's one signal disposition, which the handler reads.
static PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

/// The watcher's [`State`].
/// It mirrors the process's one signal disposition.
static STATE: AtomicU8 = AtomicU8::new(State::Idle as u8);

/// Whether [`observe`] is idle, installing, or installed. Installation owns every
/// fallible resource until it commits, so an error returns this to idle.
/// It mirrors the process's one signal disposition.
static OBSERVATION: AtomicU8 = AtomicU8::new(Observation::Idle as u8);

/// Whether a watcher thread is reading the self-pipe.
/// It mirrors the process's one signal disposition.
static WATCHING: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
struct Subscriber {
    stream: UnixStream,
}

#[derive(Debug, Default)]
pub(crate) struct SignalSubscribers {
    entries: Mutex<Vec<Subscriber>>,
}

impl SignalSubscribers {
    fn lock(&self) -> MutexGuard<'_, Vec<Subscriber>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn serve(&self, socket: DuplexSocket) {
        if !watcher_is_live() || !(handler_is_ours(libc::SIGINT) || handler_is_ours(libc::SIGTERM))
        {
            return;
        }

        let Ok(stream) = socket.into_std() else {
            return;
        };
        let Ok(writer) = stream.try_clone() else {
            return;
        };
        serve_registered(self, &stream, writer);
    }
}

/// Where the watcher stands. Stored in [`STATE`] as its `u8` discriminant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum State {
    /// No signal has reached the watcher.
    Idle = 0,
    /// The first signal was framed to PHP; the cooperative bound is running.
    Signaled = 1,
    /// The run ended and main took the exit.
    Settled = 2,
    /// Admitted work ended and the separate cleanup deadline is running.
    Cleaning = 3,
    /// The forced exit is running.
    Forcing = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Observation {
    Idle = 0,
    Installing = 1,
    Observed = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetupStep {
    Pipe,
    Interrupt,
    Terminate,
    Watcher,
}

struct SignalSetup {
    write: Option<OwnedFd>,
    installed: Vec<(c_int, libc::sigaction)>,
    committed: bool,
}

impl SignalSetup {
    fn new(write: OwnedFd) -> Self {
        Self {
            write: Some(write),
            installed: Vec::with_capacity(2),
            committed: false,
        }
    }

    fn install(&mut self, signo: c_int) -> io::Result<()> {
        let prior = install_handler(signo)?;
        self.installed.push((signo, prior));

        Ok(())
    }

    fn commit(mut self) {
        let write = self.write.take().expect("signal setup owns its write end");

        // The handler names this descriptor for the rest of the process.
        std::mem::forget(write);
        self.committed = true;
    }
}

impl Drop for SignalSetup {
    fn drop(&mut self) {
        if self.committed {
            return;
        }

        for (signo, prior) in self.installed.drain(..).rev() {
            restore_handler(signo, &prior);
        }

        PIPE_WRITE.store(-1, Ordering::Release);
        OWNER_PID.store(0, Ordering::Relaxed);
        FIRST.store(0, Ordering::Release);
        STATE.store(State::Idle as u8, Ordering::Release);
        WATCHING.store(false, Ordering::Release);
        OBSERVATION.store(Observation::Idle as u8, Ordering::Release);
    }
}

impl State {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Idle,
            1 => Self::Signaled,
            2 => Self::Settled,
            3 => Self::Cleaning,
            _ => Self::Forcing,
        }
    }
}

/// What reached the watcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    /// The first signal byte, and whether a subscriber was registered when it was read.
    FirstSignal { subscribed: bool },
    /// A signal delivered after the first one recorded by the handler.
    RepeatedSignal,
    /// The drain deadline elapsed and cleanup is available.
    DrainExpired,
    /// The only deadline, or the cleanup deadline, elapsed.
    ForceExpired,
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
    /// Close floor work so cleanup can begin without ending the process.
    BeginCleanup,
    Nothing,
}

/// The watcher's transition for `event` in `state`.
///
/// Every signal after the first forces, including one that arrives after main
/// settled: the process is already on its way out, and a repeated signal must
/// not wait on a teardown that hangs.
fn on_event(state: State, event: Event) -> (State, Action) {
    match (state, event) {
        (State::Idle, Event::FirstSignal { subscribed: true }) => (State::Signaled, Action::Frame),
        (State::Idle, Event::FirstSignal { subscribed: false })
        | (State::Signaled | State::Settled, Event::FirstSignal { .. })
        | (
            State::Idle | State::Signaled | State::Settled | State::Cleaning,
            Event::RepeatedSignal,
        )
        | (State::Signaled | State::Cleaning, Event::ForceExpired)
        | (State::Signaled, Event::Undelivered) => (State::Forcing, Action::Force),
        (State::Signaled, Event::DrainExpired) => (State::Cleaning, Action::BeginCleanup),
        (_, _) => (state, Action::Nothing),
    }
}

/// Main's transition when the run ended. A forced exit already running is
/// never taken back.
fn on_settle(state: State) -> State {
    match state {
        State::Forcing => State::Forcing,
        State::Idle | State::Signaled | State::Settled | State::Cleaning => State::Settled,
    }
}

/// Main's transition when admitted work ended and cleanup begins.
fn on_cleanup(state: State) -> State {
    match state {
        State::Forcing => State::Forcing,
        State::Idle | State::Signaled | State::Settled | State::Cleaning => State::Cleaning,
    }
}

#[derive(Debug, Default)]
struct WatchTiming {
    drain: OnceLock<Instant>,
    observed: OnceLock<SignalStop>,
    force: Mutex<Option<Instant>>,
}

impl WatchTiming {
    fn set_framed(&self, drain: Instant, force: Instant) {
        let _ = self.drain.set(drain);
        let mut current = self.force.lock().unwrap_or_else(PoisonError::into_inner);

        *current = Some(current.map_or(force, |deadline| deadline.min(force)));
    }

    fn publish(&self, signal: ObservedSignal) {
        if let Some(deadline) = self.drain.get().copied() {
            let _ = self.observed.set(SignalStop { signal, deadline });
        }
    }

    fn force_deadline(&self) -> Option<Instant> {
        *self.force.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn shorten_force_deadline(&self, deadline: Instant) {
        let mut force = self.force.lock().unwrap_or_else(PoisonError::into_inner);

        *force = Some(force.map_or(deadline, |current| current.min(deadline)));
    }
}

fn one_budget_cleanup_start(now: Instant, force: Instant, stop_bound: Duration) -> Instant {
    force
        .checked_sub(ONE_BUDGET_CLEANUP.min(stop_bound))
        .unwrap_or(now)
        .max(now)
}

fn cleanup_reset_deadline(
    cleanup_bound: Option<Duration>,
    force_deadline: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    match (cleanup_bound, force_deadline) {
        (None, Some(force_deadline)) if force_deadline > now => Some(
            now.checked_add(ONE_BUDGET_RESET_WAIT)
                .map_or(force_deadline, |reset_deadline| {
                    reset_deadline.min(force_deadline)
                }),
        ),
        _ => None,
    }
}

fn signal_delivery(byte: u8) -> Option<SignalDelivery> {
    match byte {
        byte if byte == SignalDelivery::First as u8 => Some(SignalDelivery::First),
        byte if byte == SignalDelivery::Repeated as u8 => Some(SignalDelivery::Repeated),
        _ => None,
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
/// Otherwise it records the first signal and writes whether this is the first or
/// a repeated delivery to the self-pipe, so a second signal reaches the watcher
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
        let delivery = if FIRST
            .compare_exchange(0, signo, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            SignalDelivery::First
        } else {
            SignalDelivery::Repeated
        };
        let pipe = PIPE_WRITE.load(Ordering::Acquire);

        if pipe >= 0 {
            let byte = delivery as u8;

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

/// Installs `on_signal` for `signo` and returns the disposition it replaced. A
/// signal the process inherited as ignored stays ignored, as `php` leaves it: a
/// shell starts a background job with SIGINT ignored.
fn install_handler(signo: c_int) -> io::Result<libc::sigaction> {
    // SAFETY: an all-zero `sigaction` is a valid value for the kernel to fill.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };

    // SAFETY: a null action only reads `signo`'s disposition into `current`.
    if unsafe { libc::sigaction(signo, std::ptr::null(), &raw mut current) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if current.sa_sigaction == libc::SIG_IGN {
        return Ok(current);
    }

    // SAFETY: an all-zero `sigaction` is a valid value to fill in.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    let handler: extern "C" fn(c_int) = on_signal;

    action.sa_sigaction = handler as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;

    // SAFETY: `sa_mask` is a valid `sigset_t` inside `action`.
    unsafe {
        libc::sigemptyset(&raw mut action.sa_mask);
    }

    // SAFETY: an all-zero `sigaction` is a valid value for the kernel to fill.
    let mut prior: libc::sigaction = unsafe { std::mem::zeroed() };

    // SAFETY: `action` names `on_signal`, an async-signal-safe `extern "C"`
    // function with no panic path; `prior` is a valid out pointer.
    if unsafe { libc::sigaction(signo, &raw const action, &raw mut prior) } != 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(prior)
}

fn restore_handler(signo: c_int, prior: &libc::sigaction) {
    // SAFETY: `prior` came from the successful `sigaction` that installed ours;
    // restoring it changes only this process's disposition for `signo`.
    unsafe {
        libc::sigaction(signo, prior, std::ptr::null_mut());
    }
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
/// The self-pipe exists before either handler is installed. Both handlers are
/// installed before the watcher starts, so a spawn failure can restore the prior
/// dispositions and close the pipe without leaving a detached thread. A delivery
/// in that short interval stays buffered until the watcher starts. The watcher
/// holds `floor`'s reactor and duplex endpoints, which its forced exit releases.
pub(crate) fn observe(
    stop_bound: Duration,
    cleanup_bound: Option<Duration>,
    floor: Option<&Floor>,
    subscribers: Arc<SignalSubscribers>,
) -> Result<SignalWatch, ObserveError> {
    observe_at(stop_bound, cleanup_bound, floor, subscribers, None)
}

fn observe_at(
    stop_bound: Duration,
    cleanup_bound: Option<Duration>,
    floor: Option<&Floor>,
    subscribers: Arc<SignalSubscribers>,
    fail_at: Option<SetupStep>,
) -> Result<SignalWatch, ObserveError> {
    if OBSERVATION
        .compare_exchange(
            Observation::Idle as u8,
            Observation::Installing as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return Err(ObserveError::AlreadyObserved);
    }

    if fail_at == Some(SetupStep::Pipe) {
        OBSERVATION.store(Observation::Idle as u8, Ordering::Release);

        return Err(ObserveError::Setup(injected_setup_error(SetupStep::Pipe)));
    }

    let (read, write) = match self_pipe() {
        Ok(pipe) => pipe,
        Err(error) => {
            OBSERVATION.store(Observation::Idle as u8, Ordering::Release);

            return Err(ObserveError::Setup(error));
        }
    };
    let mut setup = SignalSetup::new(write);

    // SAFETY: `getpid` has no preconditions.
    OWNER_PID.store(unsafe { libc::getpid() }, Ordering::Relaxed);
    PIPE_WRITE.store(
        setup
            .write
            .as_ref()
            .expect("signal setup owns its write end")
            .as_raw_fd(),
        Ordering::Release,
    );

    if fail_at == Some(SetupStep::Interrupt) {
        return Err(ObserveError::Setup(injected_setup_error(
            SetupStep::Interrupt,
        )));
    }
    setup.install(libc::SIGINT).map_err(ObserveError::Setup)?;

    if fail_at == Some(SetupStep::Terminate) {
        return Err(ObserveError::Setup(injected_setup_error(
            SetupStep::Terminate,
        )));
    }
    setup.install(libc::SIGTERM).map_err(ObserveError::Setup)?;

    let held: Held = floor.map(Floor::release_parts);
    let timing = Arc::new(WatchTiming::default());
    let watcher_timing = Arc::clone(&timing);

    if fail_at == Some(SetupStep::Watcher) {
        return Err(ObserveError::Setup(injected_setup_error(
            SetupStep::Watcher,
        )));
    }

    sys::spawn_masked(
        thread::Builder::new().name("ripht-signals".to_string()),
        move || {
            watch(
                &read,
                stop_bound,
                cleanup_bound,
                &watcher_timing,
                &held,
                &subscribers,
            )
        },
    )
    .map_err(ObserveError::Setup)?;
    WATCHING.store(true, Ordering::Release);
    OBSERVATION.store(Observation::Observed as u8, Ordering::Release);
    setup.commit();

    Ok(SignalWatch { timing })
}

fn injected_setup_error(step: SetupStep) -> io::Error {
    io::Error::other(format!("injected {step:?} setup failure"))
}

/// The watcher: reads signal bytes and the expiry of `stop_bound`, and acts on
/// each transition. A forced exit ends the process from here.
fn watch(
    pipe: &OwnedFd,
    stop_bound: Duration,
    cleanup_bound: Option<Duration>,
    timing: &WatchTiming,
    held: &Held,
    subscribers: &SignalSubscribers,
) {
    let mut deadline: Option<Instant> = None;
    let mut bytes = [0_u8; 16];

    loop {
        match wait_readable(pipe.as_raw_fd(), deadline) {
            Ok(Wake::Readable) => {}
            Ok(Wake::Expired) => {
                let state = State::from_u8(STATE.load(Ordering::Acquire));

                if state == State::Cleaning
                    && let Some(force) = timing.force_deadline()
                    && Instant::now() < force
                {
                    deadline = Some(force);

                    continue;
                }

                let force = timing.force_deadline();
                let event = if state == State::Signaled
                    && deadline
                        .zip(force)
                        .is_some_and(|(drain, force)| drain < force)
                {
                    Event::DrainExpired
                } else {
                    Event::ForceExpired
                };
                let action = transition(|state| on_event(state, event));
                let reset_deadline =
                    cleanup_reset_deadline(cleanup_bound, timing.force_deadline(), Instant::now());

                act(action, held, subscribers, reset_deadline);
                deadline = (action == Action::BeginCleanup)
                    .then(|| timing.force_deadline())
                    .flatten();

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

        for byte in &bytes[..usize::try_from(read).unwrap_or(0)] {
            if *byte == DEADLINE_CHANGED {
                deadline = timing.force_deadline();

                continue;
            }

            let event = match signal_delivery(*byte) {
                Some(SignalDelivery::First) => Event::FirstSignal {
                    subscribed: !subscribers.lock().is_empty(),
                },
                Some(SignalDelivery::Repeated) => Event::RepeatedSignal,
                None => continue,
            };
            let framed_deadline = if matches!(event, Event::FirstSignal { subscribed: true })
                && timing.drain.get().is_none()
            {
                let now = Instant::now();
                let drain = now.checked_add(stop_bound);
                let force = drain.and_then(|deadline| {
                    cleanup_bound.map_or(Some(deadline), |cleanup| deadline.checked_add(cleanup))
                });

                match (drain, force) {
                    (Some(drain), Some(force)) => {
                        timing.set_framed(drain, force);
                        Some(cleanup_bound.map_or_else(
                            || one_budget_cleanup_start(now, force, stop_bound),
                            |_| drain,
                        ))
                    }
                    _ => Some(now),
                }
            } else {
                timing.force_deadline()
            };

            if act(
                transition(|state| on_event(state, event)),
                held,
                subscribers,
                None,
            ) {
                timing.publish(first_signal().unwrap_or(ObservedSignal::Interrupt));
                deadline = framed_deadline;
            }
        }
    }
}

/// Carries out `action`. Returns whether a frame reached a subscriber.
fn act(
    action: Action,
    held: &Held,
    subscribers: &SignalSubscribers,
    cleanup_reset_deadline: Option<Instant>,
) -> bool {
    let signal = first_signal().unwrap_or(ObservedSignal::Interrupt);

    match action {
        Action::Nothing => false,
        Action::Force => forced_exit(signal, held),
        Action::BeginCleanup => {
            release(held, cleanup_reset_deadline, Duration::ZERO);

            false
        }
        Action::Frame => {
            if deliver(subscribers, signal) {
                return true;
            }

            act(
                transition(|state| on_event(state, Event::Undelivered)),
                held,
                subscribers,
                cleanup_reset_deadline,
            )
        }
    }
}

/// Writes `signal`'s frame to every subscriber without blocking. A subscriber
/// the frame does not reach whole is shut down, so PHP reads end-of-file rather
/// than a torn frame. Returns whether any subscriber received it.
fn deliver(subscribers: &SignalSubscribers, signal: ObservedSignal) -> bool {
    let frame = signal_frame(signal);
    let mut delivered = false;

    for subscriber in subscribers.lock().iter() {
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
/// reactor's handles unless its lock stays busy through `reset_deadline`, joins duplex
/// handlers for up to `join`, and restores the standard descriptors' flags. Each
/// step runs whatever the one before it managed. The reset restores the flags
/// too; the restore after the join covers a descriptor PHP adopts while the
/// handlers are joined, since PHP keeps running on its own thread.
fn release(held: &Held, reset_deadline: Option<Instant>, join: Duration) {
    if let Some((reactor, endpoints)) = held {
        let _ = reactor.reset_before(reset_deadline, RESET_RETRY);
        let _ = endpoints.join_handlers(join);
    }

    sys::std_reset();
}

/// The forced exit: [`release`], one line on stderr, then the signal's default
/// action.
fn forced_exit(signal: ObservedSignal, held: &Held) -> ! {
    release(held, None, Duration::ZERO);
    write_notice(signal);
    exit_by_signal(signal)
}

/// Writes the forced exit's line once with stderr temporarily non-blocking,
/// unless the process asked for a silent exit.
fn write_notice(signal: ObservedSignal) {
    if !ANNOUNCE_FORCED_EXIT.load(Ordering::Acquire) {
        return;
    }
    let line: &[u8] = match signal {
        ObservedSignal::Interrupt => b"ripht: SIGINT, exiting without PHP shutdown\n",
        ObservedSignal::Terminate => b"ripht: SIGTERM, exiting without PHP shutdown\n",
    };

    // SAFETY: fd 2 is a descriptor number; F_GETFL/F_SETFL touch only its open-file
    // flags, and the buffer is a static slice valid for its length. A closed or full
    // stderr loses the line. Restoring the inherited flags precedes the signal exit.
    unsafe {
        let flags = libc::fcntl(libc::STDERR_FILENO, libc::F_GETFL);

        if flags < 0
            || libc::fcntl(libc::STDERR_FILENO, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0
        {
            return;
        }

        let _ = libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());
        let _ = libc::fcntl(libc::STDERR_FILENO, libc::F_SETFL, flags);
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
    timing: Arc<WatchTiming>,
}

impl SignalWatch {
    /// Ends the watch's cooperative window and returns the first signal and its
    /// absolute stop deadline, if one arrived. A signal after this forces the exit.
    #[must_use]
    pub fn settle(self) -> Option<SignalStop> {
        let prior = transition(|state| (on_settle(state), state));
        let signal = first_signal()?;
        let now = Instant::now();
        let deadline = match prior {
            State::Signaled => self.timing.drain.get().copied().unwrap_or(now),
            State::Idle | State::Settled | State::Cleaning | State::Forcing => now,
        };

        Some(SignalStop { signal, deadline })
    }
}

/// Observation of a signal-triggered host shutdown with separate drain and
/// cleanup budgets.
#[derive(Debug)]
#[must_use = "settle the watch when admitted work ends"]
pub struct SignalShutdownWatch {
    watch: SignalWatch,
    cleanup_bound: Duration,
}

impl SignalShutdownWatch {
    pub(crate) fn new(watch: SignalWatch, cleanup_bound: Duration) -> Self {
        Self {
            watch,
            cleanup_bound,
        }
    }

    /// Returns the first framed signal and its fixed drain deadline without
    /// ending the drain window or changing either shutdown deadline.
    #[must_use]
    pub fn observed_stop(&self) -> Option<SignalStop> {
        self.watch.timing.observed.get().copied()
    }

    /// Starts cleanup and returns the absolute deadlines fixed by this signal.
    ///
    /// The drain deadline was fixed when the signal was framed. The cleanup
    /// deadline is `min(now, drain_deadline) + cleanup_bound`, so an early drain
    /// never donates time and a late settlement never extends the total bound.
    /// The watcher forces the exit at the cleanup deadline, and still forces it
    /// immediately on a second signal.
    #[must_use]
    pub fn settle(self) -> Option<SignalShutdown> {
        let signal = first_signal()?;
        let now = Instant::now();
        let drain_deadline = self.watch.timing.drain.get().copied().unwrap_or(now);
        let cleanup_start = now.min(drain_deadline);
        let cleanup_deadline = cleanup_start
            .checked_add(self.cleanup_bound)
            .unwrap_or(cleanup_start);

        self.watch.timing.shorten_force_deadline(cleanup_deadline);
        transition(|state| (on_cleanup(state), ()));
        wake_deadline_change();

        Some(SignalShutdown {
            signal,
            drain_deadline,
            cleanup_deadline,
        })
    }
}

/// Wakes the watcher after main shortens its forced-exit deadline.
fn wake_deadline_change() {
    let pipe = PIPE_WRITE.load(Ordering::Acquire);

    if pipe < 0 {
        return;
    }

    let byte = DEADLINE_CHANGED;

    // SAFETY: `pipe` is the installed self-pipe's write end. A non-blocking
    // one-byte write cannot park; a full pipe is already readable by the watcher.
    unsafe {
        libc::write(pipe, (&raw const byte).cast(), 1);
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
        let subscriber = signal_subscriber(registry);

        registry
            .duplex()?
            .endpoint(ENDPOINT, move |socket| subscriber(socket))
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
/// Builds the `"signals"` handler and hands its subscriber list to the engine
/// process that will observe signals. Public for a host that registers the
/// endpoint under its own extension and wraps this handler with host policy.
#[doc(hidden)]
pub fn signal_subscriber(
    registry: &mut ExtensionRegistry<'_>,
) -> Arc<dyn Fn(DuplexSocket) + Send + Sync + 'static> {
    let subscribers = Arc::new(SignalSubscribers::default());
    registry.hand_signal_subscribers(Arc::clone(&subscribers));

    Arc::new(move |socket| subscribers.serve(socket))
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
fn serve_registered(subscribers: &SignalSubscribers, stream: &UnixStream, writer: UnixStream) {
    if writer.set_nonblocking(true).is_err() {
        return;
    }

    let id = writer.as_raw_fd();

    {
        let mut subscribers = subscribers.lock();

        if !send_whole(&writer, &frame(SUBSCRIBED_BODY)) {
            return;
        }

        subscribers.push(Subscriber { stream: writer });
    }

    read_subscriber(stream);

    subscribers
        .lock()
        .retain(|subscriber| subscriber.stream.as_raw_fd() != id);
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
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::{Duration, Instant};

    use ripht_host::process::events::ObservedSignal;

    use super::{
        Action, DEADLINE_CHANGED, Event, FIRST, Held, NonBlockingRead, OBSERVATION, OWNER_PID,
        Observation, PIPE_WRITE, STATE, SUBSCRIBED_BODY, SetupStep, SignalDelivery,
        SignalShutdownWatch, SignalSubscribers, SignalWatch, State, WATCHING, WatchTiming,
        cleanup_reset_deadline, frame, observe_at, on_cleanup, on_event, on_settle, on_signal,
        one_budget_cleanup_start, read_subscriber, read_until_end, release, self_pipe,
        serve_registered, signal_delivery, signal_frame, subscriber_wait, transition,
    };
    use crate::extension::floor::duplex::DuplexEndpoints;
    use crate::extension::floor::reactor::Reactor;
    use crate::extension::floor::test_globals;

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

    const FIRST_SIGNAL: Event = Event::FirstSignal { subscribed: true };
    const NO_SUBSCRIBER: Event = Event::FirstSignal { subscribed: false };
    const REPEATED_SIGNAL: Event = Event::RepeatedSignal;

    struct SignalStateReset;

    impl Drop for SignalStateReset {
        fn drop(&mut self) {
            PIPE_WRITE.store(-1, Ordering::Release);
            OWNER_PID.store(0, Ordering::Relaxed);
            FIRST.store(0, Ordering::Release);
            STATE.store(State::Idle as u8, Ordering::Release);
        }
    }

    fn read_signal_delivery(pipe: RawFd) -> SignalDelivery {
        let mut byte = 0_u8;

        // SAFETY: `pipe` is the live read end of the test-owned self-pipe and `byte` is a valid
        // one-byte destination.
        assert_eq!(
            unsafe { libc::read(pipe, (&raw mut byte).cast(), 1) },
            1,
            "read one handler delivery"
        );

        signal_delivery(byte).expect("the handler wrote a delivery byte")
    }

    fn watch_with_deadline(deadline: Option<Instant>) -> SignalWatch {
        let timing = Arc::new(WatchTiming::default());

        if let Some(deadline) = deadline {
            timing.set_framed(deadline, deadline);
        }

        SignalWatch { timing }
    }

    fn disposition(signo: libc::c_int) -> libc::sigaction {
        // SAFETY: an all-zero action is valid for the kernel to fill; a null new
        // action queries without changing the disposition.
        unsafe {
            let mut action = std::mem::zeroed();

            assert_eq!(
                libc::sigaction(signo, std::ptr::null(), &raw mut action),
                0,
                "query signal {signo}"
            );

            action
        }
    }

    /// An action's flags without `SA_RESTORER`, which glibc adds to every
    /// action it installs on architectures that have one, x86-64 among them, so
    /// a restored default reads back with it.
    fn flags(action: &libc::sigaction) -> libc::c_int {
        // `SA_RESTORER` is defined only by the kernel's `asm/signal.h`, not by
        // glibc's `bits/sigaction.h` or the `libc` crate.
        #[cfg(target_os = "linux")]
        return action.sa_flags & !0x0400_0000;
        #[cfg(not(target_os = "linux"))]
        return action.sa_flags;
    }

    #[test]
    fn every_signal_setup_failure_rolls_back_and_allows_a_retry() {
        let _globals = test_globals();
        let interrupt = disposition(libc::SIGINT);
        let terminate = disposition(libc::SIGTERM);

        for step in [
            SetupStep::Pipe,
            SetupStep::Interrupt,
            SetupStep::Terminate,
            SetupStep::Watcher,
        ] {
            let error = observe_at(
                Duration::from_secs(1),
                None,
                None,
                Arc::new(SignalSubscribers::default()),
                Some(step),
            )
            .expect_err("the injected setup step fails");

            assert!(matches!(error, super::ObserveError::Setup(_)));
            assert_eq!(
                OBSERVATION.load(Ordering::Acquire),
                Observation::Idle as u8,
                "{step:?} left observation claimed"
            );
            assert_eq!(PIPE_WRITE.load(Ordering::Acquire), -1);
            assert_eq!(OWNER_PID.load(Ordering::Relaxed), 0);
            assert!(!WATCHING.load(Ordering::Acquire));

            let restored_interrupt = disposition(libc::SIGINT);
            let restored_terminate = disposition(libc::SIGTERM);

            assert_eq!(restored_interrupt.sa_sigaction, interrupt.sa_sigaction);
            assert_eq!(flags(&restored_interrupt), flags(&interrupt));
            assert_eq!(restored_terminate.sa_sigaction, terminate.sa_sigaction);
            assert_eq!(flags(&restored_terminate), flags(&terminate));
        }
    }

    #[test]
    fn first_signal_with_a_subscriber_frames_it() {
        assert_eq!(
            on_event(State::Idle, FIRST_SIGNAL),
            (State::Signaled, Action::Frame)
        );
    }

    #[test]
    fn no_subscriber_forces_on_first_signal() {
        assert_eq!(
            on_event(State::Idle, NO_SUBSCRIBER),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn second_signal_forces_from_signaled() {
        assert_eq!(
            on_event(State::Signaled, REPEATED_SIGNAL),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn a_repeat_forces_before_the_first_delivery_byte_is_processed() {
        assert_eq!(
            on_event(State::Idle, REPEATED_SIGNAL),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn one_budget_expiry_forces_from_signaled() {
        assert_eq!(
            on_event(State::Signaled, Event::ForceExpired),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn drain_expiry_begins_cleanup_without_forcing() {
        assert_eq!(
            on_event(State::Signaled, Event::DrainExpired),
            (State::Cleaning, Action::BeginCleanup)
        );
    }

    #[test]
    fn an_undelivered_frame_forces() {
        assert_eq!(
            on_event(State::Signaled, Event::Undelivered),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn bound_expiry_after_settle_is_ignored() {
        assert_eq!(
            on_event(State::Settled, Event::ForceExpired),
            (State::Settled, Action::Nothing)
        );
    }

    #[test]
    fn cleanup_ignores_the_queued_first_signal_but_forces_on_a_repeat() {
        assert_eq!(
            on_event(State::Cleaning, FIRST_SIGNAL),
            (State::Cleaning, Action::Nothing)
        );
        assert_eq!(
            on_event(State::Cleaning, Event::ForceExpired),
            (State::Forcing, Action::Force)
        );
        assert_eq!(
            on_event(State::Cleaning, REPEATED_SIGNAL),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn handler_deliveries_keep_their_identity_when_cleanup_precedes_pipe_drain() {
        let _globals = test_globals();
        let (read, write) = self_pipe().expect("self-pipe");
        let _reset = SignalStateReset;

        // SAFETY: `getpid` has no preconditions.
        OWNER_PID.store(unsafe { libc::getpid() }, Ordering::Relaxed);
        PIPE_WRITE.store(write.as_raw_fd(), Ordering::Release);

        on_signal(libc::SIGTERM);
        let shutdown =
            SignalShutdownWatch::new(watch_with_deadline(None), Duration::from_millis(40))
                .settle()
                .expect("the handler recorded the first signal");

        assert_eq!(shutdown.signal, ObservedSignal::Terminate);
        assert_eq!(
            State::from_u8(STATE.load(Ordering::Acquire)),
            State::Cleaning
        );
        assert_eq!(
            read_signal_delivery(read.as_raw_fd()),
            SignalDelivery::First
        );
        assert_eq!(
            transition(|state| on_event(state, Event::FirstSignal { subscribed: true })),
            Action::Nothing
        );
        assert_eq!(
            State::from_u8(STATE.load(Ordering::Acquire)),
            State::Cleaning
        );

        let mut deadline_changed = 1_u8;
        // SAFETY: as above; settlement queued one watcher-control byte after the first delivery.
        assert_eq!(
            unsafe { libc::read(read.as_raw_fd(), (&raw mut deadline_changed).cast(), 1,) },
            1,
            "read the deadline-change wake"
        );
        assert_eq!(deadline_changed, DEADLINE_CHANGED);

        on_signal(libc::SIGTERM);
        assert_eq!(
            read_signal_delivery(read.as_raw_fd()),
            SignalDelivery::Repeated
        );
        assert_eq!(
            transition(|state| on_event(state, Event::RepeatedSignal)),
            Action::Force
        );
        assert_eq!(
            State::from_u8(STATE.load(Ordering::Acquire)),
            State::Forcing
        );
    }

    #[test]
    fn a_signal_after_settle_forces() {
        assert_eq!(
            on_event(State::Settled, FIRST_SIGNAL),
            (State::Forcing, Action::Force)
        );
        assert_eq!(
            on_event(State::Settled, REPEATED_SIGNAL),
            (State::Forcing, Action::Force)
        );
    }

    #[test]
    fn nothing_moves_a_forced_exit() {
        for event in [
            FIRST_SIGNAL,
            NO_SUBSCRIBER,
            REPEATED_SIGNAL,
            Event::DrainExpired,
            Event::ForceExpired,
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
        for state in [
            State::Idle,
            State::Signaled,
            State::Settled,
            State::Cleaning,
        ] {
            assert_eq!(on_settle(state), State::Settled);
        }
    }

    #[test]
    fn cleanup_starts_from_every_cooperative_state() {
        for state in [
            State::Idle,
            State::Signaled,
            State::Settled,
            State::Cleaning,
        ] {
            assert_eq!(on_cleanup(state), State::Cleaning);
        }
        assert_eq!(on_cleanup(State::Forcing), State::Forcing);
    }

    #[test]
    fn one_budget_cleanup_uses_the_tail_without_moving_the_force_deadline() {
        let now = Instant::now();
        let force = now + Duration::from_secs(2);

        assert_eq!(
            one_budget_cleanup_start(now, force, Duration::from_secs(2)),
            force - Duration::from_millis(600)
        );
        assert_eq!(
            one_budget_cleanup_start(
                now,
                now + Duration::from_millis(20),
                Duration::from_millis(20)
            ),
            now
        );
    }

    #[test]
    fn signal_delivery_bytes_distinguish_the_first_signal_from_repeats() {
        assert_eq!(
            signal_delivery(SignalDelivery::First as u8),
            Some(SignalDelivery::First)
        );
        assert_eq!(
            signal_delivery(SignalDelivery::Repeated as u8),
            Some(SignalDelivery::Repeated)
        );
        assert_eq!(signal_delivery(DEADLINE_CHANGED), None);
    }

    #[test]
    fn cleanup_reset_deadline_uses_only_the_remaining_one_budget_time() {
        let now = Instant::now();

        assert_eq!(cleanup_reset_deadline(None, None, now), None);
        assert_eq!(
            cleanup_reset_deadline(None, Some(now - Duration::from_millis(1)), now),
            None
        );
        assert_eq!(
            cleanup_reset_deadline(None, Some(now + Duration::from_millis(20)), now),
            Some(now + Duration::from_millis(20))
        );
        assert_eq!(
            cleanup_reset_deadline(None, Some(now + Duration::from_millis(200)), now),
            Some(now + Duration::from_millis(100))
        );
        assert_eq!(
            cleanup_reset_deadline(
                Some(Duration::from_millis(20)),
                Some(now + Duration::from_millis(200)),
                now
            ),
            None
        );
    }

    #[test]
    fn framing_never_lengthens_a_shorter_force_deadline() {
        let now = Instant::now();
        let cleanup = now + Duration::from_millis(20);
        let drain = now + Duration::from_secs(1);
        let force = drain + Duration::from_secs(1);
        let timing = WatchTiming::default();

        timing.shorten_force_deadline(cleanup);
        timing.set_framed(drain, force);
        assert_eq!(timing.force_deadline(), Some(cleanup));

        let timing = WatchTiming::default();

        timing.set_framed(drain, force);
        timing.shorten_force_deadline(cleanup);
        assert_eq!(timing.force_deadline(), Some(cleanup));
    }

    #[test]
    fn settle_returns_the_framed_deadline_and_no_later_grace() {
        let _globals = test_globals();
        let _reset = SignalStateReset;
        let framed = Instant::now() + Duration::from_secs(2);

        FIRST.store(libc::SIGTERM, Ordering::Release);
        STATE.store(State::Signaled as u8, Ordering::Release);

        let stop = watch_with_deadline(Some(framed))
            .settle()
            .expect("the framed signal is returned");

        assert_eq!(stop.signal, ObservedSignal::Terminate);
        assert_eq!(stop.deadline, framed);
        assert_eq!(
            State::from_u8(STATE.load(Ordering::Acquire)),
            State::Settled
        );
    }

    #[test]
    fn settle_without_a_framed_window_uses_now_only_when_a_signal_exists() {
        let _globals = test_globals();
        let _reset = SignalStateReset;

        STATE.store(State::Idle as u8, Ordering::Release);
        FIRST.store(0, Ordering::Release);
        assert!(watch_with_deadline(None).settle().is_none());

        STATE.store(State::Idle as u8, Ordering::Release);
        FIRST.store(libc::SIGINT, Ordering::Release);
        let before = Instant::now();
        let stop = watch_with_deadline(None)
            .settle()
            .expect("the signal recorded before framing is returned");
        let after = Instant::now();

        assert_eq!(stop.signal, ObservedSignal::Interrupt);
        assert!(stop.deadline >= before && stop.deadline <= after);

        for state in [State::Settled, State::Forcing] {
            STATE.store(state as u8, Ordering::Release);
            let before = Instant::now();
            let stop = watch_with_deadline(None)
                .settle()
                .expect("the recorded signal is returned");
            let after = Instant::now();

            assert!(stop.deadline >= before && stop.deadline <= after);
        }
    }

    #[test]
    fn separate_cleanup_never_borrows_or_restarts_drain_time() {
        let _globals = test_globals();
        let _reset = SignalStateReset;
        let drain = Instant::now() + Duration::from_secs(2);
        let watch = watch_with_deadline(Some(drain));

        FIRST.store(libc::SIGTERM, Ordering::Release);
        STATE.store(State::Signaled as u8, Ordering::Release);

        let before = Instant::now();
        let shutdown = SignalShutdownWatch::new(watch, Duration::from_millis(40))
            .settle()
            .expect("the framed signal is returned");
        let after = Instant::now();

        assert_eq!(shutdown.signal, ObservedSignal::Terminate);
        assert_eq!(shutdown.drain_deadline, drain);
        assert!(shutdown.cleanup_deadline >= before + Duration::from_millis(40));
        assert!(shutdown.cleanup_deadline <= after + Duration::from_millis(40));
        assert!(shutdown.cleanup_deadline < drain);
        assert_eq!(
            State::from_u8(STATE.load(Ordering::Acquire)),
            State::Cleaning
        );
    }

    #[test]
    fn cleanup_consumes_a_queued_first_signal_and_a_repeat_still_forces() {
        let _globals = test_globals();
        let _reset = SignalStateReset;
        let timing = Arc::new(WatchTiming::default());
        let watch = SignalWatch {
            timing: Arc::clone(&timing),
        };

        FIRST.store(libc::SIGTERM, Ordering::Release);
        STATE.store(State::Idle as u8, Ordering::Release);

        let shutdown = SignalShutdownWatch::new(watch, Duration::from_millis(40))
            .settle()
            .expect("the queued first signal is returned");

        assert_eq!(
            transition(|state| on_event(state, FIRST_SIGNAL)),
            Action::Nothing
        );
        assert_eq!(
            State::from_u8(STATE.load(Ordering::Acquire)),
            State::Cleaning
        );

        let later = shutdown.cleanup_deadline + Duration::from_secs(1);

        timing.set_framed(later, later);
        assert_eq!(
            timing.force_deadline(),
            Some(shutdown.cleanup_deadline),
            "late framing extended the cleanup deadline"
        );
        assert_eq!(
            transition(|state| on_event(state, REPEATED_SIGNAL)),
            Action::Force
        );
    }

    #[test]
    fn shutdown_watch_observes_the_framed_stop_without_settling_it() {
        let _globals = test_globals();
        let _reset = SignalStateReset;
        let drain = Instant::now() + Duration::from_secs(2);
        let watch =
            SignalShutdownWatch::new(watch_with_deadline(Some(drain)), Duration::from_millis(40));

        assert!(watch.observed_stop().is_none());

        FIRST.store(libc::SIGTERM, Ordering::Release);
        STATE.store(State::Signaled as u8, Ordering::Release);
        assert!(
            watch.observed_stop().is_none(),
            "a reserved deadline is not observable before frame delivery"
        );
        watch.watch.timing.publish(ObservedSignal::Terminate);

        let first = watch
            .observed_stop()
            .expect("the framed stop is observable");
        let second = watch.observed_stop().expect("observation is repeatable");

        assert_eq!(first.signal, ObservedSignal::Terminate);
        assert_eq!(first.deadline, drain);
        assert_eq!(second, first);
        assert_eq!(
            State::from_u8(STATE.load(Ordering::Acquire)),
            State::Signaled
        );

        let shutdown = watch.settle().expect("settlement keeps the same stop");

        assert_eq!(shutdown.signal, first.signal);
        assert_eq!(shutdown.drain_deadline, first.deadline);
    }

    #[test]
    fn shutdown_watch_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}

        assert_send_sync::<SignalShutdownWatch>();
    }

    #[test]
    fn shutdown_watch_does_not_report_an_unframed_signal() {
        let _globals = test_globals();
        let _reset = SignalStateReset;
        let watch = SignalShutdownWatch::new(watch_with_deadline(None), Duration::from_millis(40));

        FIRST.store(libc::SIGINT, Ordering::Release);
        STATE.store(State::Forcing as u8, Ordering::Release);

        assert!(watch.observed_stop().is_none());
    }

    #[test]
    fn late_settlement_caps_cleanup_at_drain_plus_cleanup() {
        let _globals = test_globals();
        let _reset = SignalStateReset;
        let drain = Instant::now() - Duration::from_millis(10);
        let watch = watch_with_deadline(Some(drain));

        FIRST.store(libc::SIGINT, Ordering::Release);
        STATE.store(State::Signaled as u8, Ordering::Release);

        let shutdown = SignalShutdownWatch::new(watch, Duration::from_millis(40))
            .settle()
            .expect("the framed signal is returned");

        assert_eq!(shutdown.drain_deadline, drain);
        assert_eq!(shutdown.cleanup_deadline, drain + Duration::from_millis(40));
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
            let reset_deadline = Instant::now() + Duration::from_millis(10);
            assert!(
                !reactor.reset_before(Some(reset_deadline), Duration::from_millis(2)),
                "the busy lock was reported as taken"
            );

            let started = Instant::now();
            let reset_deadline = started + Duration::from_millis(20);

            release(&held, Some(reset_deadline), Duration::from_millis(20));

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
            release(
                &held,
                Some(Instant::now() + Duration::from_millis(10)),
                Duration::from_millis(10),
            );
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

        release(
            &held,
            Some(Instant::now() + Duration::from_millis(100)),
            Duration::from_secs(5),
        );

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

    /// The descriptor the list holds for the subscriber whose write side is `fd`.
    /// It is unique while the registered stream stays open.
    fn registered_id(subscribers: &SignalSubscribers, fd: RawFd) -> Option<RawFd> {
        subscribers
            .lock()
            .iter()
            .find(|subscriber| subscriber.stream.as_raw_fd() == fd)
            .map(|subscriber| subscriber.stream.as_raw_fd())
    }

    fn still_registered(subscribers: &SignalSubscribers, id: RawFd) -> bool {
        subscribers
            .lock()
            .iter()
            .any(|subscriber| subscriber.stream.as_raw_fd() == id)
    }

    /// Reads the `subscribed` frame from `peer`. The read is bounded so that a subscriber
    /// which never acknowledges fails the test instead of hanging the test binary; nothing
    /// in production waits here.
    fn read_acknowledgment(peer: &mut UnixStream) {
        use std::io::Read;

        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("bound the acknowledgment read");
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
        let subscribers = Arc::new(SignalSubscribers::default());
        let (local, mut peer) = pair();
        let writer = local.try_clone().expect("clone");
        let fd = writer.as_raw_fd();
        let serving = Arc::clone(&subscribers);
        let server = thread::spawn(move || serve_registered(&serving, &local, writer));

        read_acknowledgment(&mut peer);
        let id = registered_id(&subscribers, fd).expect("a live subscriber is registered");
        drop(peer);
        server.join().expect("server");

        assert!(
            !still_registered(&subscribers, id),
            "the ended subscriber is still registered"
        );
    }

    /// A `subscribed` frame that cannot be written ends the subscription before it registers.
    /// The acknowledgment goes to a socket whose send buffer is full, so the write fails
    /// while the socket's peer stays open: a subscriber registered despite that keeps its
    /// write side open, and the peer never reads end of stream. The read socket's peer stays
    /// open too, so such a subscriber would still be serving. The socket is handed over in
    /// blocking mode, as `DuplexSocket::into_std` hands it to production: on macOS a write
    /// with `MSG_DONTWAIT` blocks on such a socket unless the subscriber switched its mode.
    #[test]
    fn a_subscriber_whose_acknowledgment_fails_is_never_registered() {
        use std::io::Read;

        let (local, peer) = pair();
        let subscribers = SignalSubscribers::default();
        let (writer, mut acknowledgments) = pair();
        fill_send_buffer(&writer);
        acknowledgments
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("bound the drain");
        let (returned, server) = finishes_within(Duration::from_secs(5), move || {
            serve_registered(&subscribers, &local, writer);
        });
        let mut drained = [0_u8; 4_096];
        let end = loop {
            match acknowledgments.read(&mut drained) {
                Ok(0) => break Ok(()),
                Ok(_) => {}
                Err(error) => break Err(error),
            }
        };
        drop(peer);
        drop(acknowledgments);
        server.join().expect("server");

        assert!(
            returned,
            "a subscriber whose acknowledgment failed went on serving"
        );
        assert!(
            end.is_ok(),
            "a subscriber whose acknowledgment failed stayed registered: {end:?}"
        );
    }

    /// The `subscribed` frame is written under the list's lock, as `deliver` takes it, so a
    /// signal frame never lands between the acknowledgment and the registration.
    #[test]
    fn the_acknowledgment_is_written_under_the_list_lock() {
        let subscribers = Arc::new(SignalSubscribers::default());
        use std::io::Read;

        let (local, mut peer) = pair();
        let writer = local.try_clone().expect("clone");
        let fd = writer.as_raw_fd();
        let held = subscribers.lock();
        let serving = Arc::clone(&subscribers);
        let server = thread::spawn(move || serve_registered(&serving, &local, writer));

        peer.set_read_timeout(Some(Duration::from_millis(300)))
            .expect("bound the read");
        let early = peer.read(&mut [0_u8; 64]);
        assert!(
            early.is_err(),
            "the subscription was acknowledged while the list was locked: {early:?}"
        );
        drop(held);
        read_acknowledgment(&mut peer);
        let id = registered_id(&subscribers, fd).expect("a live subscriber is registered");
        drop(peer);
        server.join().expect("server");

        assert!(
            !still_registered(&subscribers, id),
            "the ended subscriber is still registered"
        );
    }

    /// Two subscribers served at once hold distinct ids, and ending one leaves the other.
    #[test]
    fn ending_one_subscriber_leaves_another_registered() {
        let subscribers = Arc::new(SignalSubscribers::default());
        let (local_a, mut peer_a) = pair();
        let (local_b, mut peer_b) = pair();
        let writer_a = local_a.try_clone().expect("clone");
        let writer_b = local_b.try_clone().expect("clone");
        let (fd_a, fd_b) = (writer_a.as_raw_fd(), writer_b.as_raw_fd());
        let serving_a = Arc::clone(&subscribers);
        let serving_b = Arc::clone(&subscribers);
        let server_a = thread::spawn(move || serve_registered(&serving_a, &local_a, writer_a));
        let server_b = thread::spawn(move || serve_registered(&serving_b, &local_b, writer_b));

        read_acknowledgment(&mut peer_a);
        read_acknowledgment(&mut peer_b);
        let a = registered_id(&subscribers, fd_a).expect("the first subscriber is registered");
        let b = registered_id(&subscribers, fd_b).expect("the second subscriber is registered");
        assert_ne!(a, b, "two subscribers share one id");

        drop(peer_a);
        server_a.join().expect("first server");
        assert!(
            !still_registered(&subscribers, a),
            "the ended subscriber is still registered"
        );
        assert!(
            still_registered(&subscribers, b),
            "ending one subscriber removed another"
        );

        drop(peer_b);
        server_b.join().expect("second server");
        assert!(
            !still_registered(&subscribers, b),
            "the ended subscriber is still registered"
        );
    }
}
