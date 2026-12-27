//! Wait in one synchronous kernel call for work wakeups, `SIGINT`/`SIGTERM`,
//! exact process exits, and deadlines (Linux `epoll` + `signalfd` + `pidfd`,
//! macOS `kqueue`).
//!
//! Long-running PHP workers and queue supervisors often need to sleep with zero
//! CPU until *any* of four things happens:
//!
//! 1. Another process or thread notifies them that new work is ready
//!    ([`WakeSender::notify`] -> [`ProcessEvent::WorkReady`]).
//! 2. `SIGINT` or `SIGTERM` arrives ([`ProcessEvent::SignalObserved`]).
//! 3. A watched child or peer process exits ([`ProcessEvent::ProcessExited`]),
//!    matched by exact [`ProcessIdentity`] so a recycled PID never fires a
//!    false exit.
//! 4. A scheduled deadline expires ([`ProcessEvent::DeadlineReached`]).
//!
//! # Fork lifecycle
//!
//! 1. Call [`wake_channel`] in the parent process *before* forking to create a
//!    [`WakeSender`] / [`WakeReceiver`] pair. Producers keep or clone the
//!    [`WakeSender`] (with [`WakeSender::try_clone`]); the forked consumer
//!    inherits the [`WakeReceiver`].
//! 2. In the newly forked child (while still single-threaded), call
//!    [`ProcessEventWait::after_fork`] to claim the receiver and start
//!    observing the signals selected in [`ProcessEventOptions`].
//! 3. Call [`ProcessEventWait::wait_until`] in a loop. Whenever a batch
//!    contains [`ProcessEvent::WorkReady`], call
//!    [`ProcessEventWait::consume_work_notification`] *before* draining your
//!    queue so wakeups published during draining are never lost.
//!
//! # Example
//!
//! ```rust,no_run
//! use std::time::{Duration, Instant};
//! use ripht_host::process::events::{
//!     ProcessEvent, ProcessEventOptions, ProcessEventWait, wake_channel,
//! };
//!
//! # fn example() -> Result<(), ripht_host::process::events::ProcessEventError> {
//! // Step 1: create the wake channel before forking.
//! let (sender, receiver) = wake_channel()?;
//!
//! // Step 2: in the consumer process (single-threaded after fork), claim it.
//! let mut waiter = ProcessEventWait::after_fork(
//!     receiver,
//!     ProcessEventOptions::default(),
//! )?;
//!
//! // Any producer holding a `WakeSender` wakes the waiter after writing work.
//! sender.notify()?;
//!
//! // Step 3: wait for events up to an optional deadline.
//! let batch = waiter.wait_until(Some(Instant::now() + Duration::from_secs(5)))?;
//! for event in batch.into_events() {
//!     match event {
//!         ProcessEvent::WorkReady(token) => {
//!             // Clear the notification BEFORE draining the queue.
//!             waiter.consume_work_notification(token)?;
//!             // ... drain work from your queue/database ...
//!         }
//!         ProcessEvent::SignalObserved(sig) => println!("got signal {sig:?}"),
//!         ProcessEvent::ProcessExited { process, .. } => println!("{process} exited"),
//!         ProcessEvent::WorkSourceClosed => break,
//!         ProcessEvent::DeadlineReached => println!("timer ticked"),
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::net::Shutdown;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::rc::Rc;
use std::sync::Arc;
use std::thread::{self, ThreadId};
use std::time::Instant;

use socket2::{Domain, Socket, Type};

pub use super::ObservedSignal;
use super::{ProcessIdentity, ProcessIdentityError};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use linux::PlatformBackend;
#[cfg(target_os = "macos")]
use macos::PlatformBackend;

/// Selects which Unix signals (`SIGINT` and `SIGTERM`) a [`ProcessEventWait`]
/// captures after fork.
///
/// [`Default`] enables both `SIGINT` and `SIGTERM`. Disable both to create a
/// waiter that watches only wakeups, process exits, and deadlines without
/// touching the process's signal mask or handlers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessEventOptions {
    interrupt: bool,
    terminate: bool,
}

impl ProcessEventOptions {
    /// Sets whether the waiter observes `SIGINT` (`Ctrl-C`).
    #[must_use]
    pub const fn observe_interrupt(mut self, observe: bool) -> Self {
        self.interrupt = observe;
        self
    }

    /// Sets whether the waiter observes `SIGTERM`.
    #[must_use]
    pub const fn observe_terminate(mut self, observe: bool) -> Self {
        self.terminate = observe;
        self
    }

    pub(super) const fn observes(self, signal: ObservedSignal) -> bool {
        match signal {
            ObservedSignal::Interrupt => self.interrupt,
            ObservedSignal::Terminate => self.terminate,
        }
    }
}

impl Default for ProcessEventOptions {
    fn default() -> Self {
        Self {
            interrupt: true,
            terminate: true,
        }
    }
}

/// Outcome of [`WakeSender::notify`].
///
/// Both variants indicate success: the consumer is guaranteed to wake up and
/// see durable work you wrote before calling `notify()`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeStatus {
    /// Wrote a wake byte to the underlying Unix socket.
    ///
    /// Note that earlier wake bytes may already be queued; this is a wake hint,
    /// not a 1-to-1 counter of queued work items.
    Signaled,
    /// The nonblocking socket buffer was already full, so a wake notification
    /// is already queued for the consumer.
    ///
    /// Treat this as success: once the consumer wakes and drains your durable
    /// queue, it will see the work you just published.
    AlreadyPending,
}

/// Write end of a [`wake_channel`] used by producers to wake a sleeping
/// [`ProcessEventWait`].
///
/// Safe to clone across threads ([`WakeSender::try_clone`]) and inherit across
/// `fork`. Always commit your work to your queue, database, or shared state
/// *before* calling [`WakeSender::notify`]. When every `WakeSender` copy is
/// dropped, the consumer receives [`ProcessEvent::WorkSourceClosed`].
pub struct WakeSender {
    socket: Socket,
}

impl WakeSender {
    /// Creates a new [`WakeSender`] backed by a duplicated file descriptor for
    /// the same wake channel, without affecting the [`WakeReceiver`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessEventError::Kernel`] if the OS refuses to duplicate
    /// the socket descriptor.
    pub fn try_clone(&self) -> Result<Self, ProcessEventError> {
        self.socket
            .try_clone()
            .map(|socket| Self { socket })
            .map_err(|source| ProcessEventError::Kernel {
                operation: ProcessEventOperation::CloneWakeSender,
                source,
            })
    }

    /// Wakes the consumer's [`ProcessEventWait`] after you have written durable
    /// work to your queue or shared storage.
    ///
    /// Never blocks: if the socket buffer is full, returns
    /// [`WakeStatus::AlreadyPending`] immediately.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessEventError::WakeReceiverClosed`] if the consumer has
    /// closed or exited, or [`ProcessEventError::Kernel`] for any other OS
    /// socket error.
    pub fn notify(&self) -> Result<WakeStatus, ProcessEventError> {
        loop {
            match self.socket.send_with_flags(&[1], wake_send_flags()) {
                Ok(1) => return Ok(WakeStatus::Signaled),
                Ok(_) => return Err(ProcessEventError::WakeReceiverClosed),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(WakeStatus::AlreadyPending);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::NotConnected
                    ) =>
                {
                    return Err(ProcessEventError::WakeReceiverClosed);
                }
                Err(source) => {
                    return Err(ProcessEventError::Kernel {
                        operation: ProcessEventOperation::NotifyWake,
                        source,
                    });
                }
            }
        }
    }
}

/// Move-only read end of a [`wake_channel`], handed to
/// [`ProcessEventWait::after_fork`] in the consumer process.
///
/// Only one consumer should own and wait on a `WakeReceiver`.
pub struct WakeReceiver {
    socket: Socket,
}

impl WakeReceiver {
    pub(super) fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }

    pub(super) fn socket(&self) -> &Socket {
        &self.socket
    }

    pub(super) fn pending_bytes(&self) -> io::Result<usize> {
        let mut queued = 0_i32;
        // SAFETY: The receiver owns a valid socket descriptor and `queued` points to writable
        // storage for the integer byte count returned by FIONREAD.
        if unsafe { libc::ioctl(self.socket.as_raw_fd(), libc::FIONREAD, &raw mut queued) } == -1 {
            return Err(io::Error::last_os_error());
        }

        usize::try_from(queued)
            .map_err(|_| io::Error::other("FIONREAD returned a negative byte count"))
    }
}

/// Creates a connected `(`[`WakeSender`]`, `[`WakeReceiver`]`)` pair over a
/// nonblocking local Unix stream socket.
///
/// Call this before forking so producers keep the [`WakeSender`] and the
/// consumer inherits the [`WakeReceiver`] to pass into
/// [`ProcessEventWait::after_fork`].
///
/// # Errors
///
/// Returns [`ProcessEventError::Kernel`] if the OS cannot create or configure
/// the Unix socket pair.
pub fn wake_channel() -> Result<(WakeSender, WakeReceiver), ProcessEventError> {
    create_wake_channel(None)
}

fn create_wake_channel(
    send_buffer_size: Option<usize>,
) -> Result<(WakeSender, WakeReceiver), ProcessEventError> {
    let (receiver, sender) = Socket::pair(Domain::UNIX, Type::STREAM, None).map_err(|source| {
        ProcessEventError::Kernel {
            operation: ProcessEventOperation::CreateWakeChannel,
            source,
        }
    })?;

    if let Some(send_buffer_size) = send_buffer_size {
        sender
            .set_send_buffer_size(send_buffer_size)
            .map_err(|source| ProcessEventError::Kernel {
                operation: ProcessEventOperation::ConfigureWakeChannel,
                source,
            })?;
    }

    receiver
        .set_nonblocking(true)
        .and_then(|()| sender.set_nonblocking(true))
        .and_then(|()| sender.shutdown(Shutdown::Read))
        .and_then(|()| receiver.shutdown(Shutdown::Write))
        .map_err(|source| ProcessEventError::Kernel {
            operation: ProcessEventOperation::ConfigureWakeChannel,
            source,
        })?;

    Ok((
        WakeSender { socket: sender },
        WakeReceiver { socket: receiver },
    ))
}

/// Exact identity shared by one waiter and every token it issued.
///
/// Equality follows the allocation, not an address-derived integer. Tokens keep
/// the allocation alive, so a later waiter cannot reuse an identity while any
/// stale token still exists.
#[derive(Clone)]
struct WaiterOwner(Arc<WaiterOwnerState>);

#[derive(Debug)]
struct WaiterOwnerState {
    process: ProcessIdentity,
}

impl WaiterOwner {
    fn new(process: ProcessIdentity) -> Self {
        Self(Arc::new(WaiterOwnerState { process }))
    }

    fn process(&self) -> ProcessIdentity {
        self.0.process
    }

    fn order_key(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }
}

impl fmt::Debug for WaiterOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WaiterOwner")
            .field("process", &self.process())
            .finish_non_exhaustive()
    }
}

impl PartialEq for WaiterOwner {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for WaiterOwner {}

impl PartialOrd for WaiterOwner {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WaiterOwner {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.order_key().cmp(&other.order_key())
    }
}

/// Single-use token delivered inside [`ProcessEvent::WorkReady`] and passed
/// back to [`ProcessEventWait::consume_work_notification`].
///
/// Forces callers to acknowledge and clear pending wake bytes *before*
/// draining their work queue and calling [`ProcessEventWait::wait_until`]
/// again, preventing missed wakeups.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WorkToken {
    owner: WaiterOwner,
    generation: NonZeroU64,
}

/// Handle returned by [`ProcessEventWait::watch`] identifying one active
/// process-exit watch.
///
/// Pass this token to [`ProcessEventWait::unwatch`] to cancel the watch early,
/// or compare it against [`ProcessEvent::ProcessExited::watch`] when the
/// watched process exits.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WatchToken {
    owner: WaiterOwner,
    generation: NonZeroU64,
}

/// A single event returned inside an [`EventBatch`] from
/// [`ProcessEventWait::wait_until`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessEvent {
    /// One or more producers called [`WakeSender::notify`].
    ///
    /// Pass the contained [`WorkToken`] to
    /// [`ProcessEventWait::consume_work_notification`] *before* draining your
    /// durable work queue so wakeups sent while you drain are preserved.
    WorkReady(WorkToken),
    /// At least one `SIGINT` or `SIGTERM` arrived since the previous wait.
    SignalObserved(ObservedSignal),
    /// A process registered via [`ProcessEventWait::watch`] has exited.
    ///
    /// This watch is automatically retired after delivery. Note that observing
    /// exit does *not* call `waitpid`; if the process is your child, you still
    /// reap it separately.
    ProcessExited {
        /// Token originally returned by [`ProcessEventWait::watch`].
        watch: WatchToken,
        /// Exact [`ProcessIdentity`] of the process that exited.
        process: ProcessIdentity,
    },
    /// Every [`WakeSender`] connected to this waiter's [`WakeReceiver`] has
    /// been dropped.
    WorkSourceClosed,
    /// The optional deadline passed to [`ProcessEventWait::wait_until`] was
    /// reached.
    DeadlineReached,
}

/// Non-empty, deduplicated list of [`ProcessEvent`]s returned by one
/// [`ProcessEventWait::wait_until`] call.
///
/// Events are always emitted in a fixed canonical order:
/// `WorkReady` -> `SignalObserved(Interrupt)` -> `SignalObserved(Terminate)` ->
/// `ProcessExited` (sorted by [`WatchToken`]) -> `WorkSourceClosed` ->
/// `DeadlineReached`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventBatch {
    events: Vec<ProcessEvent>,
}

impl EventBatch {
    /// Returns the events in canonical order as a slice.
    pub fn as_slice(&self) -> &[ProcessEvent] {
        &self.events
    }

    /// Consumes the batch and returns its underlying `Vec<ProcessEvent>`.
    pub fn into_events(self) -> Vec<ProcessEvent> {
        self.events
    }
}

/// Identifies which internal token counter reached `u64::MAX` in
/// [`ProcessEventError::TokenExhausted`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TokenKind {
    /// Waiter identity counter.
    Waiter,
    /// [`WatchToken`] generation counter.
    Watch,
    /// [`WorkToken`] generation counter.
    Work,
}

impl fmt::Display for TokenKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Waiter => formatter.write_str("waiter"),
            Self::Watch => formatter.write_str("watch"),
            Self::Work => formatter.write_str("work"),
        }
    }
}

/// Kernel step that failed inside [`ProcessEventError::Kernel`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessEventOperation {
    /// Creating the Unix socket pair in [`wake_channel`].
    CreateWakeChannel,
    /// Configuring nonblocking and half-closed flags on the wake socket pair.
    ConfigureWakeChannel,
    /// Duplicating the socket descriptor in [`WakeSender::try_clone`].
    CloneWakeSender,
    /// Sending a wake byte in [`WakeSender::notify`].
    NotifyWake,
    /// Creating the `epoll` (Linux) or `kqueue` (macOS) wait set.
    CreateWaitSet,
    /// Configuring `signalfd` / `sigaction` / `EVFILT_SIGNAL` for selected
    /// signals.
    RegisterSignals,
    /// Adding the [`WakeReceiver`] descriptor to the wait set.
    RegisterWakeSource,
    /// Removing the [`WakeReceiver`] descriptor after all senders closed.
    UnregisterWakeSource,
    /// Opening a `pidfd` or registering `EVFILT_PROC` for a watched process.
    RegisterProcess,
    /// Removing an active process watch from `epoll` or `kqueue`.
    UnregisterProcess,
    /// Waiting in `epoll_wait` or `kevent`.
    Wait,
    /// Draining queued wake bytes in
    /// [`ProcessEventWait::consume_work_notification`].
    ConsumeWake,
}

impl fmt::Display for ProcessEventOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateWakeChannel => formatter.write_str("create wake channel"),
            Self::ConfigureWakeChannel => formatter.write_str("configure wake channel"),
            Self::CloneWakeSender => formatter.write_str("clone wake sender"),
            Self::NotifyWake => formatter.write_str("notify wake receiver"),
            Self::CreateWaitSet => formatter.write_str("create process-event wait set"),
            Self::RegisterSignals => formatter.write_str("register process signals"),
            Self::RegisterWakeSource => formatter.write_str("register wake source"),
            Self::UnregisterWakeSource => formatter.write_str("unregister wake source"),
            Self::RegisterProcess => formatter.write_str("register exact process"),
            Self::UnregisterProcess => formatter.write_str("unregister exact process"),
            Self::Wait => formatter.write_str("wait for process events"),
            Self::ConsumeWake => formatter.write_str("consume work notification"),
        }
    }
}

/// Error returned by [`wake_channel`], [`WakeSender`], or [`ProcessEventWait`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ProcessEventError {
    /// Failed to read or validate a [`ProcessIdentity`].
    Identity(ProcessIdentityError),
    /// The [`ProcessEventWait`] was used inside a different process after a
    /// `fork`. Create a fresh waiter in the child instead.
    WrongProcess {
        /// Exact process that created this waiter.
        owner: ProcessIdentity,
        /// PID of the process attempting to call the inherited waiter.
        current: NonZeroU32,
    },
    /// The [`ProcessEventWait`] was used on a different thread than the one
    /// that created it.
    WrongThread,
    /// The [`WakeReceiver`] has already been closed or its process exited.
    WakeReceiverClosed,
    /// Another [`ProcessEventWait`] in this process already owns `SIGINT` /
    /// `SIGTERM` observation.
    SignalAuthorityInUse,
    /// The process passed to [`ProcessEventWait::watch`] exited before the
    /// kernel watch could be attached.
    ProcessGone(ProcessIdentity),
    /// Another process reused the PID while [`ProcessEventWait::watch`] was
    /// attaching to it.
    StaleProcessIdentity {
        /// Process identity requested by the caller.
        expected: ProcessIdentity,
        /// Different process instance now occupying that PID.
        actual: ProcessIdentity,
    },
    /// This exact process is already being watched by this waiter.
    AlreadyWatched(ProcessIdentity),
    /// The [`WatchToken`] passed to [`ProcessEventWait::unwatch`] was created
    /// by a different [`ProcessEventWait`].
    ForeignWatchToken,
    /// The [`WatchToken`] was already unwatched or already fired
    /// [`ProcessEvent::ProcessExited`].
    StaleWatchToken,
    /// The [`WorkToken`] passed to
    /// [`ProcessEventWait::consume_work_notification`] was created by a
    /// different [`ProcessEventWait`].
    ForeignWorkToken,
    /// The [`WorkToken`] was already consumed or superseded.
    StaleWorkToken,
    /// [`ProcessEventWait::wait_until`] was called before consuming the
    /// [`WorkToken`] from the previous [`ProcessEvent::WorkReady`] event.
    WorkNotificationPending(WorkToken),
    /// An internal `u64` token generation counter wrapped.
    TokenExhausted(TokenKind),
    /// The deadline passed to [`ProcessEventWait::wait_until`] could not be
    /// represented as an OS timeout (for example, overflows `timespec`).
    DeadlineOutOfRange,
    /// The running kernel does not support exact process watches (for example,
    /// a Linux kernel without `pidfd_open`).
    ExactProcessWatchUnsupported,
    /// An underlying OS system call failed.
    Kernel {
        /// Which operation was being performed.
        operation: ProcessEventOperation,
        /// Underlying operating-system error.
        source: io::Error,
    },
}

impl fmt::Display for ProcessEventError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Identity(error) => error.fmt(formatter),
            Self::WrongProcess { owner, current } => {
                write!(
                    formatter,
                    "process-event waiter belongs to {owner}, not PID {current}"
                )
            }
            Self::WrongThread => {
                formatter.write_str("process-event waiter belongs to another thread")
            }
            Self::WakeReceiverClosed => formatter.write_str("work-notification receiver is closed"),
            Self::SignalAuthorityInUse => {
                formatter.write_str("this process already has a process-event signal waiter")
            }
            Self::ProcessGone(process) => write!(formatter, "process {process} is no longer live"),
            Self::StaleProcessIdentity { expected, actual } => write!(
                formatter,
                "process {expected} was replaced by {actual} during registration"
            ),
            Self::AlreadyWatched(process) => {
                write!(formatter, "process {process} is already watched")
            }
            Self::ForeignWatchToken => formatter.write_str("watch token belongs to another waiter"),
            Self::StaleWatchToken => formatter.write_str("watch token is no longer registered"),
            Self::ForeignWorkToken => formatter.write_str("work token belongs to another waiter"),
            Self::StaleWorkToken => formatter.write_str("work token is no longer pending"),
            Self::WorkNotificationPending(_) => {
                formatter.write_str("consume the pending work notification before waiting again")
            }
            Self::TokenExhausted(kind) => write!(formatter, "{kind} token space is exhausted"),
            Self::DeadlineOutOfRange => {
                formatter.write_str("process-event deadline is outside the platform range")
            }
            Self::ExactProcessWatchUnsupported => {
                formatter.write_str("this kernel cannot watch an exact process identity")
            }
            Self::Kernel { operation, source } => {
                write!(formatter, "could not {operation}: {source}")
            }
        }
    }
}

impl std::error::Error for ProcessEventError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Identity(error) => Some(error),
            Self::Kernel { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<ProcessIdentityError> for ProcessEventError {
    fn from(error: ProcessIdentityError) -> Self {
        Self::Identity(error)
    }
}

/// Synchronous, thread-bound event waiter backed by `epoll` (Linux) or
/// `kqueue` (macOS).
///
/// Waits in one blocking kernel call for:
///
/// - wakeups sent via [`WakeSender::notify`],
/// - `SIGINT` and/or `SIGTERM` (configured via [`ProcessEventOptions`]),
/// - exact process exits registered with [`Self::watch`], and
/// - an optional monotonic deadline passed to [`Self::wait_until`].
///
/// `ProcessEventWait` is `!Send` and `!Sync`: it must stay on the thread that
/// created it and cannot be reused in a child process after another `fork`.
pub struct ProcessEventWait {
    owner: WaiterOwner,
    owner_thread: ThreadId,
    backend: ManuallyDrop<PlatformBackend>,
    watches: BTreeMap<WatchToken, ProcessIdentity>,
    next_watch_generation: Option<NonZeroU64>,
    next_work_generation: Option<NonZeroU64>,
    pending_work: Option<WorkToken>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl ProcessEventWait {
    /// Claims `wake` and sets up kernel observation for the signals enabled in
    /// `options`.
    ///
    /// # Fork and signal rules
    ///
    /// - The parent process must be **single-threaded** when it forks.
    /// - Call `after_fork` as the forked child's first step, before spawning
    ///   threads or publishing its PID for signals.
    /// - While this waiter is alive, it temporarily owns the process-wide
    ///   signal handling for the signals selected in `options`: on macOS it
    ///   sets them to `SIG_IGN` so `kqueue` receives them; on Linux it sets
    ///   them to `SIG_DFL` and blocks them on this thread for `signalfd`. Any
    ///   threads spawned afterward inherit that signal mask, so join them
    ///   before dropping the waiter, and reset signal handlers/masks in any
    ///   grandchild before `exec`.
    /// - Dropping the waiter restores the previous signal handlers and mask
    ///   in the creating process.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessEventError::SignalAuthorityInUse`] if another waiter
    /// in this process already observes signals, [`ProcessEventError::Identity`]
    /// if the current process identity is unavailable, or
    /// [`ProcessEventError::Kernel`] if setting up `epoll`/`kqueue`/`signalfd`
    /// fails.
    pub fn after_fork(
        wake: WakeReceiver,
        options: ProcessEventOptions,
    ) -> Result<Self, ProcessEventError> {
        let owner = WaiterOwner::new(ProcessIdentity::current()?);
        let owner_thread = thread::current().id();
        let backend = PlatformBackend::after_fork(wake, options)?;

        Ok(Self {
            owner,
            owner_thread,
            backend: ManuallyDrop::new(backend),
            watches: BTreeMap::new(),
            next_watch_generation: NonZeroU64::new(1),
            next_work_generation: NonZeroU64::new(1),
            pending_work: None,
            _thread_bound: PhantomData,
        })
    }

    /// Creates a thread-bound exit observer without claiming process signal policy.
    pub(crate) fn observer(wake: WakeReceiver) -> Result<Self, ProcessEventError> {
        Self::after_fork(
            wake,
            ProcessEventOptions::default()
                .observe_interrupt(false)
                .observe_terminate(false),
        )
    }

    /// Starts a one-shot exit watch for `process`, returning a [`WatchToken`].
    ///
    /// When `process` exits, [`Self::wait_until`] delivers
    /// [`ProcessEvent::ProcessExited`] and automatically retires the watch.
    /// Watching a process never sends signals or calls `waitpid`.
    ///
    /// On Linux, `ProcessIdentity` is re-checked before and after `pidfd_open`
    /// (at OS start-token precision), after which the `pidfd` pins that exact
    /// kernel process object. On macOS, `EVFILT_PROC` (`NOTE_EXIT`) is
    /// bracketed by identity validation before and after registration.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessEventError::ProcessGone`] or
    /// [`ProcessEventError::StaleProcessIdentity`] if the process exited or
    /// its PID was reused, [`ProcessEventError::AlreadyWatched`] if it is
    /// already watched, [`ProcessEventError::ExactProcessWatchUnsupported`] if
    /// the kernel lacks `pidfd_open`, or a thread/process ownership or kernel
    /// error.
    pub fn watch(&mut self, process: ProcessIdentity) -> Result<WatchToken, ProcessEventError> {
        self.assert_owner()?;
        if self.watches.values().any(|watched| *watched == process) {
            return Err(ProcessEventError::AlreadyWatched(process));
        }

        let generation = take_generation(&mut self.next_watch_generation, TokenKind::Watch)?;
        let token = WatchToken {
            owner: self.owner.clone(),
            generation,
        };
        self.backend.watch(token.clone(), process)?;
        self.watches.insert(token.clone(), process);

        Ok(token)
    }

    /// Cancels an active watch previously registered with [`Self::watch`].
    ///
    /// Does not signal or reap the watched process.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessEventError::ForeignWatchToken`] if `token` came from
    /// another waiter, [`ProcessEventError::StaleWatchToken`] if it was already
    /// unwatched or fired, or a thread/process ownership or kernel error.
    pub fn unwatch(&mut self, token: WatchToken) -> Result<(), ProcessEventError> {
        self.assert_owner()?;
        let process = self.watched_process(&token)?;
        self.backend.unwatch(token.clone(), process)?;
        self.watches.remove(&token);

        Ok(())
    }

    /// Blocks the current thread until at least one event arrives or `deadline`
    /// passes (passing `None` waits indefinitely).
    ///
    /// If a previous call returned [`ProcessEvent::WorkReady`], you must pass
    /// its [`WorkToken`] to [`Self::consume_work_notification`] before calling
    /// `wait_until` again.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessEventError::WorkNotificationPending`] if the prior
    /// [`WorkToken`] has not been consumed yet,
    /// [`ProcessEventError::DeadlineOutOfRange`] if `deadline` overflows the OS
    /// timeout type, or an ownership/token/kernel error.
    pub fn wait_until(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<EventBatch, ProcessEventError> {
        self.assert_owner()?;
        if let Some(token) = &self.pending_work {
            return Err(ProcessEventError::WorkNotificationPending(token.clone()));
        }

        loop {
            let batch = self.backend.wait_until(deadline)?;
            if let Some(batch) = normalize_batch(
                &self.owner,
                &mut self.next_work_generation,
                &mut self.pending_work,
                &mut self.watches,
                batch,
            )? {
                return Ok(batch);
            }
        }
    }

    /// Drains the queued wake bytes represented by `token` so subsequent
    /// [`Self::wait_until`] calls can block cleanly.
    ///
    /// **Order matters**: call this *before* draining your durable work queue,
    /// then drain the queue until empty before calling `wait_until` again. Any
    /// [`WakeSender::notify`] that arrives while you are draining will leave a
    /// fresh byte in the socket so the next `wait_until` wakes immediately.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessEventError::ForeignWorkToken`] if `token` belongs to
    /// another waiter, [`ProcessEventError::StaleWorkToken`] if it was already
    /// consumed, or an ownership/kernel error.
    pub fn consume_work_notification(&mut self, token: WorkToken) -> Result<(), ProcessEventError> {
        self.assert_owner()?;
        if token.owner != self.owner {
            return Err(ProcessEventError::ForeignWorkToken);
        }
        if self.pending_work.as_ref() != Some(&token) {
            return Err(ProcessEventError::StaleWorkToken);
        }

        self.backend.consume_work_notification()?;
        self.pending_work = None;

        Ok(())
    }

    fn assert_owner(&self) -> Result<(), ProcessEventError> {
        let current = NonZeroU32::new(std::process::id())
            .expect("the operating system process id must be nonzero");
        if current != self.owner.process().pid() {
            return Err(ProcessEventError::WrongProcess {
                owner: self.owner.process(),
                current,
            });
        }
        if thread::current().id() != self.owner_thread {
            return Err(ProcessEventError::WrongThread);
        }

        Ok(())
    }

    fn watched_process(&self, token: &WatchToken) -> Result<ProcessIdentity, ProcessEventError> {
        if token.owner != self.owner {
            return Err(ProcessEventError::ForeignWatchToken);
        }

        self.watches
            .get(token)
            .copied()
            .ok_or(ProcessEventError::StaleWatchToken)
    }
}

impl Drop for ProcessEventWait {
    fn drop(&mut self) {
        // SAFETY: The backend is initialized exactly once in `after_fork`, and this is its only
        // explicit drop site. Its platform Drop implementation owns the distinction between
        // ordinary teardown and safe cleanup of a stale inherited backend in a descendant.
        unsafe { ManuallyDrop::drop(&mut self.backend) };
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum BackendEvent {
    WorkReady,
    SignalObserved(ObservedSignal),
    ProcessExited(WatchToken),
    WorkSourceClosed,
    DeadlineReached,
}

#[derive(Debug, Default)]
pub(super) struct BackendBatch {
    pub(super) events: Vec<BackendEvent>,
}

fn normalize_batch(
    owner: &WaiterOwner,
    next_work_generation: &mut Option<NonZeroU64>,
    pending_work: &mut Option<WorkToken>,
    watches: &mut BTreeMap<WatchToken, ProcessIdentity>,
    batch: BackendBatch,
) -> Result<Option<EventBatch>, ProcessEventError> {
    let work_token = batch
        .events
        .iter()
        .any(|event| matches!(event, BackendEvent::WorkReady))
        .then(|| {
            take_generation(next_work_generation, TokenKind::Work).map(|generation| WorkToken {
                owner: owner.clone(),
                generation,
            })
        })
        .transpose()?;
    let mut interrupt = false;
    let mut terminate = false;
    let mut exited = BTreeMap::new();
    let mut source_closed = false;
    let mut deadline_reached = false;

    for event in batch.events {
        match event {
            BackendEvent::WorkReady => {}
            BackendEvent::SignalObserved(ObservedSignal::Interrupt) => interrupt = true,
            BackendEvent::SignalObserved(ObservedSignal::Terminate) => terminate = true,
            BackendEvent::ProcessExited(token) => {
                if let Some(process) = watches.remove(&token) {
                    exited.insert(token, process);
                }
            }
            BackendEvent::WorkSourceClosed => source_closed = true,
            BackendEvent::DeadlineReached => deadline_reached = true,
        }
    }

    let mut events = Vec::with_capacity(
        usize::from(work_token.is_some())
            + usize::from(interrupt)
            + usize::from(terminate)
            + exited.len()
            + usize::from(source_closed)
            + usize::from(deadline_reached),
    );

    if let Some(token) = work_token {
        *pending_work = Some(token.clone());
        events.push(ProcessEvent::WorkReady(token));
    }
    if interrupt {
        events.push(ProcessEvent::SignalObserved(ObservedSignal::Interrupt));
    }
    if terminate {
        events.push(ProcessEvent::SignalObserved(ObservedSignal::Terminate));
    }
    events.extend(
        exited
            .into_iter()
            .map(|(watch, process)| ProcessEvent::ProcessExited { watch, process }),
    );
    if source_closed {
        events.push(ProcessEvent::WorkSourceClosed);
    }
    if deadline_reached {
        events.push(ProcessEvent::DeadlineReached);
    }

    Ok((!events.is_empty()).then_some(EventBatch { events }))
}

fn take_generation(
    next: &mut Option<NonZeroU64>,
    kind: TokenKind,
) -> Result<NonZeroU64, ProcessEventError> {
    let generation = next.ok_or(ProcessEventError::TokenExhausted(kind))?;
    *next = generation.get().checked_add(1).and_then(NonZeroU64::new);

    Ok(generation)
}

#[cfg(target_os = "linux")]
const fn wake_send_flags() -> libc::c_int {
    libc::MSG_NOSIGNAL
}

#[cfg(target_os = "macos")]
const fn wake_send_flags() -> libc::c_int {
    0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::*;

    assert_impl_all!(WakeSender: Send, Sync);
    assert_not_impl_any!(ProcessEventWait: Send, Sync);
    assert_impl_all!(WatchToken: Clone, Send, Sync);
    assert_impl_all!(WorkToken: Clone, Send, Sync);
    assert_not_impl_any!(WatchToken: Copy);
    assert_not_impl_any!(WorkToken: Copy);

    #[test]
    fn waiter_owner_identity_is_exact_and_clone_stable() {
        let process = ProcessIdentity::current().expect("current process identity");
        let first = WaiterOwner::new(process);
        let same = first.clone();
        let second = WaiterOwner::new(process);
        let generation = NonZeroU64::new(1).expect("nonzero generation");

        assert_eq!(first, same);
        assert_ne!(first, second);
        assert_ne!(
            WatchToken {
                owner: first,
                generation,
            },
            WatchToken {
                owner: second,
                generation,
            }
        );
    }

    struct FixtureChild(std::process::Child);

    impl FixtureChild {
        fn spawn() -> Self {
            Self(
                std::process::Command::new("/bin/sh")
                    .args(["-c", "exec sleep 30"])
                    .spawn()
                    .unwrap(),
            )
        }
    }

    impl Drop for FixtureChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = super::super::registry::collect_child_until(
                &mut self.0,
                Instant::now() + Duration::from_secs(2),
            );
        }
    }

    #[test]
    fn observer_fixture_collects_its_child_when_the_body_unwinds() {
        let mut identity = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let child = FixtureChild::spawn();

            identity = ProcessIdentity::read(child.0.id()).unwrap();

            panic!("injected observer fixture failure");
        }));

        assert!(result.is_err());

        assert!(!identity.unwrap().is_current().unwrap());
    }

    #[test]
    fn ordinary_thread_observer_preserves_signal_policy_and_waits_for_exit() {
        let worker = std::thread::spawn(|| {
            fn signal_policy() -> (Vec<i32>, Vec<(usize, i32)>) {
                let mut mask = std::mem::MaybeUninit::<libc::sigset_t>::zeroed();

                // SAFETY: a null new mask only reads this thread's mask into
                // initialized, writable storage without changing signal policy.
                assert_eq!(
                    unsafe { libc::pthread_sigmask(0, std::ptr::null(), mask.as_mut_ptr()) },
                    0
                );

                // SAFETY: pthread_sigmask initialized the output above.
                let mask = unsafe { mask.assume_init() };
                let mut selected = Vec::new();
                let mut actions = Vec::new();

                for signal in [libc::SIGINT, libc::SIGTERM] {
                    let mut action = std::mem::MaybeUninit::<libc::sigaction>::zeroed();

                    // SAFETY: both calls only inspect this valid signal's
                    // current policy; no disposition or mask is changed.
                    unsafe {
                        selected.push(libc::sigismember(&mask, signal));

                        assert_eq!(
                            libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()),
                            0
                        );
                    }

                    // SAFETY: sigaction initialized the output above.
                    let action = unsafe { action.assume_init() };

                    actions.push((action.sa_sigaction, action.sa_flags));
                }

                (selected, actions)
            }

            let before = signal_policy();
            let (_sender, receiver) = wake_channel().unwrap();
            let mut observer = ProcessEventWait::observer(receiver).unwrap();

            assert_eq!(signal_policy(), before);

            let mut child = FixtureChild::spawn();
            let identity = ProcessIdentity::read(child.0.id()).unwrap().unwrap();
            let watch = observer.watch(identity).unwrap();
            let deadline = Instant::now() + Duration::from_millis(10);
            let events = observer.wait_until(Some(deadline)).unwrap();

            assert!(events.as_slice().contains(&ProcessEvent::DeadlineReached));

            child.0.kill().unwrap();

            let events = observer
                .wait_until(Some(Instant::now() + Duration::from_secs(2)))
                .unwrap();

            assert!(events.as_slice().contains(&ProcessEvent::ProcessExited {
                watch,
                process: identity
            }));

            super::super::registry::collect_child_until(
                &mut child.0,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();

            drop(observer);

            assert_eq!(signal_policy(), before);
        });

        worker.join().unwrap();
    }

    #[test]
    fn default_options_observe_both_supported_signals() {
        let options = ProcessEventOptions::default();

        assert!(options.observes(ObservedSignal::Interrupt));
        assert!(options.observes(ObservedSignal::Terminate));
        assert!(
            !options
                .observe_interrupt(false)
                .observes(ObservedSignal::Interrupt)
        );
        assert!(
            !options
                .observe_terminate(false)
                .observes(ObservedSignal::Terminate)
        );
    }

    #[test]
    fn normalization_is_deduplicated_ordered_and_discards_stale_watches() {
        let owner = WaiterOwner::new(ProcessIdentity::current().expect("current identity"));
        let current_watch = WatchToken {
            owner: owner.clone(),
            generation: NonZeroU64::new(2).expect("nonzero generation"),
        };
        let stale_watch = WatchToken {
            owner: owner.clone(),
            generation: NonZeroU64::new(1).expect("nonzero generation"),
        };
        let process = ProcessIdentity::current().expect("current process identity");
        let mut watches = BTreeMap::from([(current_watch.clone(), process)]);
        let mut next_work = NonZeroU64::new(4);
        let mut pending_work = None;

        let batch = normalize_batch(
            &owner,
            &mut next_work,
            &mut pending_work,
            &mut watches,
            BackendBatch {
                events: vec![
                    BackendEvent::DeadlineReached,
                    BackendEvent::ProcessExited(stale_watch),
                    BackendEvent::SignalObserved(ObservedSignal::Terminate),
                    BackendEvent::WorkSourceClosed,
                    BackendEvent::ProcessExited(current_watch.clone()),
                    BackendEvent::SignalObserved(ObservedSignal::Interrupt),
                    BackendEvent::SignalObserved(ObservedSignal::Interrupt),
                    BackendEvent::WorkReady,
                    BackendEvent::WorkReady,
                ],
            },
        )
        .expect("normalize batch")
        .expect("nonempty batch");
        let work = WorkToken {
            owner: owner.clone(),
            generation: NonZeroU64::new(4).expect("nonzero generation"),
        };

        assert_eq!(
            batch.as_slice(),
            [
                ProcessEvent::WorkReady(work.clone()),
                ProcessEvent::SignalObserved(ObservedSignal::Interrupt),
                ProcessEvent::SignalObserved(ObservedSignal::Terminate),
                ProcessEvent::ProcessExited {
                    watch: current_watch.clone(),
                    process,
                },
                ProcessEvent::WorkSourceClosed,
                ProcessEvent::DeadlineReached,
            ]
        );
        assert_eq!(pending_work, Some(work));
        assert!(watches.is_empty());
    }

    #[test]
    fn stale_backend_facts_do_not_create_an_empty_public_batch() {
        let owner = WaiterOwner::new(ProcessIdentity::current().expect("current identity"));
        let stale = WatchToken {
            owner: owner.clone(),
            generation: NonZeroU64::new(8).expect("nonzero generation"),
        };
        let mut watches = BTreeMap::new();
        let mut next_work = NonZeroU64::new(1);
        let mut pending_work = None;

        let batch = normalize_batch(
            &owner,
            &mut next_work,
            &mut pending_work,
            &mut watches,
            BackendBatch {
                events: vec![BackendEvent::ProcessExited(stale)],
            },
        )
        .expect("normalize stale fact");

        assert!(batch.is_none());
    }

    #[test]
    fn work_token_exhaustion_does_not_consume_observed_exit_registration() {
        let owner = WaiterOwner::new(ProcessIdentity::current().expect("current identity"));
        let watch = WatchToken {
            owner: owner.clone(),
            generation: NonZeroU64::new(3).expect("nonzero generation"),
        };
        let process = ProcessIdentity::current().expect("current process identity");
        let mut watches = BTreeMap::from([(watch.clone(), process)]);
        let mut next_work = None;
        let mut pending_work = None;

        let result = normalize_batch(
            &owner,
            &mut next_work,
            &mut pending_work,
            &mut watches,
            BackendBatch {
                events: vec![
                    BackendEvent::ProcessExited(watch.clone()),
                    BackendEvent::WorkReady,
                ],
            },
        );

        assert!(matches!(
            result,
            Err(ProcessEventError::TokenExhausted(TokenKind::Work))
        ));
        assert_eq!(watches, BTreeMap::from([(watch, process)]));
        assert_eq!(pending_work, None);
    }

    #[test]
    fn generation_allows_its_final_value_before_exhaustion() {
        let mut next = NonZeroU64::new(u64::MAX);

        assert_eq!(
            take_generation(&mut next, TokenKind::Work).expect("final generation"),
            NonZeroU64::new(u64::MAX).expect("maximum is nonzero")
        );
        assert!(matches!(
            take_generation(&mut next, TokenKind::Work),
            Err(ProcessEventError::TokenExhausted(TokenKind::Work))
        ));
    }

    #[test]
    fn bounded_wake_transport_reports_saturation_and_recovers_after_consumption() {
        let (sender, receiver) =
            create_wake_channel(Some(1_024)).expect("create bounded test wake channel");
        let send_buffer_size = sender
            .socket
            .send_buffer_size()
            .expect("read effective send buffer size");
        let mut accepted = 0_usize;

        for _ in 0..=send_buffer_size {
            match sender.notify().expect("publish bounded wake") {
                WakeStatus::Signaled => accepted += 1,
                WakeStatus::AlreadyPending => break,
            }
        }

        assert!(accepted > 0);
        assert!(accepted <= send_buffer_size);
        assert_eq!(
            receiver
                .pending_bytes()
                .expect("snapshot queued wake bytes"),
            accepted
        );
        assert_eq!(
            sender.notify().expect("report saturated wake transport"),
            WakeStatus::AlreadyPending
        );

        let mut waiter = ProcessEventWait::after_fork(
            receiver,
            ProcessEventOptions::default()
                .observe_interrupt(false)
                .observe_terminate(false),
        )
        .expect("claim bounded wake receiver");
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(1))
            .expect("represent test deadline");
        let batch = waiter.wait_until(Some(deadline)).expect("observe wake");
        let token = match batch.as_slice() {
            [ProcessEvent::WorkReady(token)] => token.clone(),
            events => panic!("expected one work event, got {events:?}"),
        };
        waiter
            .consume_work_notification(token)
            .expect("consume queued wake bytes");

        assert_eq!(
            sender.notify().expect("publish after consumption"),
            WakeStatus::Signaled
        );
    }
}
