//! Kernel-backed process, signal, work, and deadline observation.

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

/// Post-fork signal sources claimed by a process-event waiter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessEventOptions {
    interrupt: bool,
    terminate: bool,
}

impl ProcessEventOptions {
    /// Chooses whether the waiter observes interrupt requests.
    #[must_use]
    pub const fn observe_interrupt(mut self, observe: bool) -> Self {
        self.interrupt = observe;
        self
    }

    /// Chooses whether the waiter observes graceful termination requests.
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

/// Whether one wake notification was accepted by the bounded transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeStatus {
    /// This call enqueued one notification byte.
    ///
    /// The receiver may already have been readable; this status does not represent a unique work
    /// item or an unreadable-to-readable transition.
    Signaled,
    /// The nonblocking transport was full, so an already-queued notification remains the wake hint.
    ///
    /// This is a successful notification outcome, not a transport failure. Durable work remains
    /// the source of truth in both cases.
    AlreadyPending,
}

/// The fork-shareable write capability for one work-notification channel.
pub struct WakeSender {
    socket: Socket,
}

impl WakeSender {
    /// Duplicates this sender without duplicating its peer receiver.
    ///
    /// # Errors
    ///
    /// Returns a kernel error when the descriptor cannot be duplicated.
    pub fn try_clone(&self) -> Result<Self, ProcessEventError> {
        self.socket
            .try_clone()
            .map(|socket| Self { socket })
            .map_err(|source| ProcessEventError::Kernel {
                operation: ProcessEventOperation::CloneWakeSender,
                source,
            })
    }

    /// Publishes one work notification after the caller has made its durable work visible.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessEventError::WakeReceiverClosed`] when the receiver is gone,
    /// or a typed kernel error for another transport failure.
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

/// The move-only read capability claimed by one post-fork waiter.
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

/// Creates the work-notification capabilities that must exist before a process fork.
///
/// # Errors
///
/// Returns a typed kernel error when the local socket pair cannot be created or configured.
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

/// Opaque authority to consume one observed work-notification generation.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WorkToken {
    owner: WaiterOwner,
    generation: NonZeroU64,
}

/// Opaque identity for one exact-process registration.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WatchToken {
    owner: WaiterOwner,
    generation: NonZeroU64,
}

/// One normalized fact from a kernel wait.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessEvent {
    /// Durable work is ready; the notification must be consumed before that work is drained.
    WorkReady(WorkToken),
    /// At least one request for this standard signal was observed.
    SignalObserved(ObservedSignal),
    /// One registered exact process exited without being reaped by this subsystem.
    ProcessExited {
        /// The registration that produced this one-shot fact.
        watch: WatchToken,
        /// The exact process instance that exited.
        process: ProcessIdentity,
    },
    /// Every writer for the work-notification source has closed.
    WorkSourceClosed,
    /// The absolute deadline supplied to this wait was reached.
    DeadlineReached,
}

/// A nonempty, deterministically ordered set of facts from one wait turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventBatch {
    events: Vec<ProcessEvent>,
}

impl EventBatch {
    /// Borrows the normalized facts in canonical order.
    pub fn as_slice(&self) -> &[ProcessEvent] {
        &self.events
    }

    /// Consumes the batch and returns its normalized facts.
    pub fn into_events(self) -> Vec<ProcessEvent> {
        self.events
    }
}

/// The token family whose finite generation space was exhausted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TokenKind {
    /// Process-event waiter identities.
    Waiter,
    /// Exact-process watch registrations.
    Watch,
    /// Work-notification observations.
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

/// Kernel operation associated with a process-event transport failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessEventOperation {
    /// Create the pre-fork wake channel.
    CreateWakeChannel,
    /// Configure wake-channel descriptor behavior.
    ConfigureWakeChannel,
    /// Duplicate a wake sender.
    CloneWakeSender,
    /// Publish a wake notification.
    NotifyWake,
    /// Create the post-fork platform wait set.
    CreateWaitSet,
    /// Claim process-local signal observation.
    RegisterSignals,
    /// Register the work-notification receiver.
    RegisterWakeSource,
    /// Remove the work-notification receiver after its writers close.
    UnregisterWakeSource,
    /// Register an exact-process watch.
    RegisterProcess,
    /// Remove an exact-process watch.
    UnregisterProcess,
    /// Block for kernel facts.
    Wait,
    /// Consume observed work notifications.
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

/// Why a process-event operation failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProcessEventError {
    /// Exact process identity was unavailable.
    Identity(ProcessIdentityError),
    /// The waiter was inherited by a different process.
    WrongProcess {
        /// Exact process that created the waiter.
        owner: ProcessIdentity,
        /// PID attempting to use the inherited waiter.
        current: NonZeroU32,
    },
    /// The waiter was called from a thread other than its creating thread.
    WrongThread,
    /// The work-notification receiver no longer exists.
    WakeReceiverClosed,
    /// Another waiter already owns the selected process signals.
    SignalAuthorityInUse,
    /// The exact process disappeared before its watch could be established.
    ProcessGone(ProcessIdentity),
    /// A different process instance replaced the requested identity during registration.
    StaleProcessIdentity {
        /// Exact identity requested by the caller.
        expected: ProcessIdentity,
        /// Current identity now using the PID.
        actual: ProcessIdentity,
    },
    /// The exact process is already registered with this waiter.
    AlreadyWatched(ProcessIdentity),
    /// A watch token belongs to another waiter.
    ForeignWatchToken,
    /// A watch token no longer names a live registration.
    StaleWatchToken,
    /// A work token belongs to another waiter.
    ForeignWorkToken,
    /// A work token no longer names the pending notification.
    StaleWorkToken,
    /// The prior work notification must be consumed before waiting again.
    WorkNotificationPending(WorkToken),
    /// A finite opaque token generation was exhausted.
    TokenExhausted(TokenKind),
    /// The deadline cannot be represented by the selected platform backend.
    DeadlineOutOfRange,
    /// This kernel cannot provide an exact, reuse-safe process watch.
    ExactProcessWatchUnsupported,
    /// A platform operation failed.
    Kernel {
        /// Operation that failed.
        operation: ProcessEventOperation,
        /// Operating-system failure.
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

/// One synchronous, thread-bound owner of the selected platform wait set.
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
    /// Claims one inherited wake receiver and process-local signal authority after fork.
    ///
    /// The parent must be single-threaded when it forks. This must then be the newly forked
    /// child's first operation, before the child is published as signalable or creates threads.
    ///
    /// The waiter owns the selected process-wide `SIGINT` and `SIGTERM` dispositions for its
    /// lifetime: macOS temporarily ignores them for kqueue observation, while Linux temporarily
    /// installs their default dispositions and blocks them on this thread for signalfd. Every
    /// thread created later inherits the selected mask. Join every such thread before dropping the
    /// waiter so no thread retains signal state after the owner restores it. A child launched while
    /// the waiter lives must reset the inherited dispositions and signal mask before `exec`.
    ///
    /// The returned waiter must remain on this thread and may not be used after another fork.
    ///
    /// # Errors
    ///
    /// Returns identity, signal-authority, or platform setup failures.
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

    /// Registers one exact process instance for one-shot exit observation.
    ///
    /// On Linux, the initial PID association is distinguished at the platform start token's
    /// clock-tick precision. A successful association then uses a pidfd to pin the exact kernel
    /// process object for the lifetime of the watch.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, identity-race, duplicate-registration, token,
    /// or platform failure. Registration never grants signal or reap authority.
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

    /// Removes one live exact-process watch without signaling or reaping it.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, foreign/stale token, or platform failure.
    pub fn unwatch(&mut self, token: WatchToken) -> Result<(), ProcessEventError> {
        self.assert_owner()?;
        let process = self.watched_process(&token)?;
        self.backend.unwatch(token.clone(), process)?;
        self.watches.remove(&token);

        Ok(())
    }

    /// Blocks until at least one normalized fact or the optional absolute deadline.
    ///
    /// A prior [`ProcessEvent::WorkReady`] token must be consumed before the next wait.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, handshake, deadline, or platform failure.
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

    /// Clears the work notification represented by one current observation token.
    ///
    /// Call this before draining the durable work published by producers, then drain that durable
    /// source until it is empty before waiting again.
    ///
    /// # Errors
    ///
    /// Returns a typed ownership, foreign/stale token, or platform failure.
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
