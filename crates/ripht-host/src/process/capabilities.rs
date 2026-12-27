//! String-handle bridge for exposing [`crate::process::events`] to synchronous
//! PHP callbacks.
//!
//! PHP scripts cannot hold Rust structs directly, so this module stores
//! [`WakeSender`], [`WakeReceiver`], [`ProcessEventWait`], [`WatchToken`], and
//! [`WorkToken`] values in an execution-scoped table and hands PHP opaque
//! handle strings (such as `"pe1-s-..."`). Each handle encodes its kind,
//! thread, execution scope, process identity, slot, and generation so stale,
//! closed, cross-thread, or cross-process handles are rejected with a
//! deterministic [`CapabilityError`] code.
//!
//! # Lifecycle and fork rules
//!
//! 1. Create one [`CapabilityRuntime`] per engine process (clone it for
//!    background threads that only call sender methods like
//!    [`CapabilityRuntime::notify`]).
//! 2. Before running PHP on the execution thread, call
//!    [`CapabilityRuntime::enter`] to obtain a [`CapabilityScope`] guard and
//!    keep it alive until PHP request shutdown finishes.
//! 3. Wake senders and receivers survive a single-threaded `fork` on the
//!    execution thread; existing waiters do not (the first callback in the
//!    child automatically drops inherited waiters before running). Fork parents
//!    must be single-threaded and outside any capability callback so the
//!    shared sender lock is never inherited locked.

use std::fmt;
use std::io::{Read, Write};
use std::marker::PhantomData;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

mod lease;
use lease::Lease;
use std::time::{Duration, Instant};

use super::ProcessIdentity;
use super::events::{
    ObservedSignal, ProcessEvent, ProcessEventError, ProcessEventOptions, ProcessEventWait,
    WakeReceiver, WakeSender, WakeStatus, WatchToken, WorkToken, wake_channel,
};

/// Registry backing the opaque string handles handed to PHP callbacks during
/// one PHP execution.
///
/// Open a [`CapabilityScope`] on the PHP execution thread with
/// [`CapabilityRuntime::enter`]. You can clone `CapabilityRuntime` to call
/// sender operations ([`Self::clone_sender`], [`Self::notify`], closing a
/// sender) from other threads; receiver and waiter operations stay restricted
/// to the execution thread that entered the scope.
#[derive(Clone)]
pub struct CapabilityRuntime {
    inner: Arc<Runtime>,
}

struct Runtime {
    senders: Mutex<Option<SenderState>>,
    state: AtomicPtr<State>,
    state_busy: AtomicBool,
    next_id: AtomicU64,
}

impl Default for CapabilityRuntime {
    fn default() -> Self {
        Self {
            inner: Arc::new(Runtime {
                senders: Mutex::new(None),
                state: AtomicPtr::new(std::ptr::null_mut()),
                state_busy: AtomicBool::new(false),
                next_id: AtomicU64::new(1),
            }),
        }
    }
}

impl fmt::Debug for CapabilityRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CapabilityRuntime")
            .finish_non_exhaustive()
    }
}

/// Structured error returned by [`CapabilityRuntime`] and [`CapabilityScope`]
/// methods so host bridges can map failures cleanly to PHP exceptions.
#[derive(Debug)]
pub struct CapabilityError {
    reason: &'static str,
    message: String,
    receiver_consumed: bool,
}

impl CapabilityError {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            receiver_consumed: false,
        }
    }

    /// Returns the stable machine-readable error code (for example,
    /// `"invalid_handle"`, `"stale_token"`, `"wrong_thread"`, or
    /// `"receiver_in_use"`).
    pub const fn reason(&self) -> &'static str {
        self.reason
    }

    /// Returns `true` when [`CapabilityRuntime::after_fork`] already consumed
    /// the receiver handle even though creating the waiter failed afterward.
    pub const fn receiver_consumed(&self) -> bool {
        self.receiver_consumed
    }

    fn consumed(mut self) -> Self {
        self.receiver_consumed = true;
        self
    }
}

impl fmt::Display for CapabilityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CapabilityError {}

impl From<ProcessEventError> for CapabilityError {
    fn from(error: ProcessEventError) -> Self {
        let reason = match &error {
            ProcessEventError::Identity(_) => "identity_unavailable",
            ProcessEventError::WrongProcess { .. } => "wrong_process",
            ProcessEventError::WrongThread => "wrong_thread",
            ProcessEventError::WakeReceiverClosed => "receiver_closed",
            ProcessEventError::SignalAuthorityInUse => "signal_authority_in_use",
            ProcessEventError::ProcessGone(_) => "process_gone",
            ProcessEventError::StaleProcessIdentity { .. } => "stale_process_identity",
            ProcessEventError::AlreadyWatched(_) => "already_watched",
            ProcessEventError::ForeignWatchToken | ProcessEventError::ForeignWorkToken => {
                "foreign_token"
            }
            ProcessEventError::StaleWatchToken | ProcessEventError::StaleWorkToken => "stale_token",
            ProcessEventError::WorkNotificationPending(_) => "work_notification_pending",
            ProcessEventError::TokenExhausted(_) => "token_exhausted",
            ProcessEventError::DeadlineOutOfRange => "timeout_out_of_range",
            ProcessEventError::ExactProcessWatchUnsupported => "exact_watch_unsupported",
            ProcessEventError::Kernel { .. } => "kernel_error",
        };

        Self::new(reason, error.to_string())
    }
}

fn kernel(error: std::io::Error) -> CapabilityError {
    CapabilityError::new("kernel_error", error.to_string())
}

impl Runtime {
    fn next_id(&self) -> Result<u64, CapabilityError> {
        self.next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .map_err(|_| {
                CapabilityError::new("token_exhausted", "capability identity space exhausted")
            })
    }
}

struct StateClaim<'a>(&'a AtomicBool);

impl<'a> StateClaim<'a> {
    fn acquire(runtime: &'a Runtime) -> Result<Self, CapabilityError> {
        runtime
            .state_busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| busy())?;

        Ok(Self(&runtime.state_busy))
    }
}

impl Drop for StateClaim<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Guard owning all process-event handles created during a single PHP
/// execution.
///
/// Created by [`CapabilityRuntime::enter`] on the PHP execution thread. Keep
/// this guard alive until PHP request shutdown completes; dropping it closes
/// every remaining sender, receiver, and waiter created in that execution.
///
/// `CapabilityScope` is `!Send` and `!Sync` because receiver and waiter tables
/// belong strictly to the execution thread. Any fork must happen while the
/// parent is single-threaded and outside any capability callback, so the
/// shared sender store can't be inherited locked.
#[must_use]
pub struct CapabilityScope {
    runtime: CapabilityRuntime,
    scope: u64,
    _thread_bound: PhantomData<Rc<()>>,
}

impl CapabilityScope {
    /// Opens a scope before entering PHP.
    ///
    /// # Errors
    /// Fails for nested scopes, unavailable process identity, or exhausted identities.
    fn enter(runtime: &CapabilityRuntime) -> Result<Self, CapabilityError> {
        let inner = &runtime.inner;
        let mut senders = inner
            .senders
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if senders.is_some() {
            return Err(CapabilityError::new(
                "scope_active",
                "a capability scope is already active",
            ));
        }
        let _claim = StateClaim::acquire(inner)?;
        if !inner.state.load(Ordering::Acquire).is_null() {
            return Err(CapabilityError::new(
                "scope_active",
                "a capability scope is already active",
            ));
        }
        let thread = inner.next_id()?;
        let scope = inner.next_id()?;
        let process = ProcessIdentity::current().map_err(ProcessEventError::from)?;
        let owner_thread = std::thread::current().id();
        *senders = Some(SenderState {
            owner_thread,
            thread,
            scope,
            process,
            senders: Table::default(),
        });
        let state = Box::new(State {
            thread,
            scope,
            process,
            endpoints: Table::default(),
            waiters: Table::default(),
        });
        inner.state.store(Box::into_raw(state), Ordering::Release);

        Ok(Self {
            runtime: runtime.clone(),
            scope,
            _thread_bound: PhantomData,
        })
    }

    /// Creates a pre-fork wake channel, returning `(sender_handle, receiver_handle)`.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if no scope is active or OS socket setup
    /// fails.
    pub fn create_channel(&self) -> Result<(String, String), CapabilityError> {
        self.runtime.create_channel()
    }

    /// Creates a pre-fork wake channel backed by a local file-lock lease so a
    /// replacement child process can claim the receiver after the previous
    /// child exits.
    ///
    /// Returns `(sender_handle, receiver_handle)`.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if no scope is active, socket setup fails,
    /// or the temp directory is not on a supported local filesystem.
    pub fn create_recoverable_channel(&self) -> Result<(String, String), CapabilityError> {
        self.runtime.create_recoverable_channel()
    }

    /// Duplicates a sender handle for use on another thread or in another
    /// component.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `sender` is invalid/closed or OS
    /// descriptor duplication fails.
    pub fn clone_sender(&self, sender: &str) -> Result<String, CapabilityError> {
        self.runtime.clone_sender(sender)
    }

    /// Sends a wake notification on `sender` after writing durable work.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `sender` is invalid/closed, the
    /// receiver has closed, or the OS socket send fails.
    pub fn notify(&self, sender: &str) -> Result<WakeStatus, CapabilityError> {
        self.runtime.notify(sender)
    }

    /// Claims `receiver` inside a forked child process and returns a new
    /// waiter handle configured with `options`.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if called in the parent process, if
    /// another child already claimed `receiver`, or if setting up the OS wait
    /// set fails.
    pub fn after_fork(
        &self,
        receiver: &str,
        options: ProcessEventOptions,
    ) -> Result<String, CapabilityError> {
        self.runtime.after_fork(receiver, options)
    }

    /// Registers an exact [`ProcessIdentity`] on `waiter` for one-shot exit
    /// notification, returning a watch-token handle.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `waiter` is invalid, `process` is
    /// already gone/reused/watched, or OS watch registration fails.
    pub fn watch(&self, waiter: &str, process: ProcessIdentity) -> Result<String, CapabilityError> {
        self.runtime.watch(waiter, process)
    }

    /// Cancels an active watch registration identified by `token` on `waiter`.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `waiter` or `token` is invalid,
    /// foreign, or stale, or if OS unregistration fails.
    pub fn unwatch(&self, waiter: &str, token: &str) -> Result<(), CapabilityError> {
        self.runtime.unwatch(waiter, token)
    }

    /// Blocks `waiter` for up to `timeout` nanoseconds (`None` waits
    /// indefinitely) and returns the resulting [`Event`] batch.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `waiter` is invalid, `timeout` is
    /// negative or overflows, a previous work token was not consumed yet, or
    /// the OS wait fails.
    pub fn wait(&self, waiter: &str, timeout: Option<i64>) -> Result<Vec<Event>, CapabilityError> {
        self.runtime.wait(waiter, timeout)
    }

    /// Consumes a [`Event::WorkReady`] `token` on `waiter` before draining the
    /// durable work source.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `waiter` or `token` is invalid,
    /// foreign, or stale, or if draining the wake socket fails.
    pub fn consume_work(&self, waiter: &str, token: &str) -> Result<(), CapabilityError> {
        self.runtime.consume_work(waiter, token)
    }

    /// Closes a live sender, receiver, or waiter handle.
    ///
    /// Closing an already-closed handle or passing a watch/work token returns
    /// an error.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `capability` is malformed, closed,
    /// stale, wrong-kind, or owned by another scope/thread/process.
    pub fn close(&self, capability: &str) -> Result<(), CapabilityError> {
        self.runtime.close(capability)
    }
}

impl Drop for CapabilityScope {
    fn drop(&mut self) {
        let inner = &self.runtime.inner;
        let mut senders = inner
            .senders
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if senders
            .as_ref()
            .is_some_and(|state| state.scope == self.scope)
        {
            assert_eq!(
                senders.as_ref().map(|state| state.owner_thread),
                Some(std::thread::current().id()),
                "a capability scope must drop on its owner thread"
            );
            let _claim = StateClaim::acquire(inner)
                .expect("a capability scope cannot drop during its own callback");
            let state = inner.state.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !state.is_null() {
                // SAFETY: this non-Send guard drops on its recorded owner thread
                // while holding the sender mutex, and `StateClaim` excludes every
                // other owner-thread access. The pointer came from `Box::into_raw`
                // in `enter` and is swapped out exactly once here.
                drop(unsafe { Box::from_raw(state) });
            }
            senders.take();
        }
    }
}

/// Rollback guard that automatically closes newly minted handles (or a mutated
/// waiter) if converting the result into a PHP return value fails or unwinds.
///
/// Construct with [`DeliveryGuard::new`], register up to two handle IDs via
/// [`Self::protect`] or [`Self::protect_owned`], and call [`Self::commit`]
/// only after the PHP return value has been written. If dropped uncommitted,
/// every protected handle is closed automatically.
#[must_use]
pub struct DeliveryGuard {
    runtime: CapabilityRuntime,
    ids: [Option<String>; 2],
    committed: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

impl DeliveryGuard {
    /// Creates an empty rollback guard without heap allocation.
    pub fn new(runtime: &CapabilityRuntime) -> Self {
        Self {
            runtime: runtime.clone(),
            ids: [None, None],
            committed: false,
            _thread_bound: PhantomData,
        }
    }

    /// Adds an existing handle ID to the rollback list before mutating it.
    pub fn protect(&mut self, id: &str) {
        self.protect_owned(id.to_owned());
    }

    /// Moves a newly created handle ID into rollback protection without
    /// cloning, returning its slot index (`0` or `1`) for [`Self::id`].
    ///
    /// # Panics
    ///
    /// Panics if more than two handles are protected in the same guard.
    pub fn protect_owned(&mut self, id: String) -> usize {
        let index = self
            .ids
            .iter()
            .position(Option::is_none)
            .expect("at most two delivery capabilities");
        self.ids[index] = Some(id);
        index
    }

    /// Borrows the handle ID stored at `index` (from [`Self::protect_owned`]).
    ///
    /// # Panics
    ///
    /// Panics if `index` does not refer to a previously protected slot.
    pub fn id(&self, index: usize) -> &str {
        self.ids[index].as_deref().expect("protected capability")
    }

    /// Disarms rollback after the return value has been delivered to PHP,
    /// keeping the protected handles open.
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DeliveryGuard {
    fn drop(&mut self) {
        if !self.committed {
            for id in self.ids.iter().flatten() {
                let _ = self.runtime.close(id);
            }
        }
    }
}

/// String-handle equivalent of [`ProcessEvent`] returned by
/// [`CapabilityRuntime::wait`] and [`CapabilityScope::wait`].
#[derive(Debug)]
pub enum Event {
    /// A wake notification arrived; pass `token` to
    /// [`CapabilityRuntime::consume_work`] before draining your durable queue.
    WorkReady {
        /// Opaque handle identifying this pending work notification.
        token: String,
    },
    /// One of the configured signals (`SIGINT` or `SIGTERM`) arrived.
    SignalObserved(ObservedSignal),
    /// A watched process exited and its watch handle has been retired.
    ProcessExited {
        /// Opaque watch handle originally returned by [`CapabilityRuntime::watch`].
        watch: String,
        /// Exact [`ProcessIdentity`] of the process that exited.
        process: ProcessIdentity,
    },
    /// Every sender handle for this channel has been closed.
    WorkSourceClosed,
    /// The relative timeout supplied to `wait` expired.
    DeadlineReached,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Sender,
    Receiver,
    RecoverableReceiver,
    Waiter,
    Watch,
    Work,
}

impl Kind {
    const fn code(self) -> &'static str {
        match self {
            Self::Sender => "s",
            Self::Receiver => "r",
            Self::RecoverableReceiver => "q",
            Self::Waiter => "e",
            Self::Watch => "t",
            Self::Work => "w",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Id {
    kind: Kind,
    thread: u64,
    scope: u64,
    pid: u32,
    birth: u64,
    owner: u64,
    slot: usize,
    generation: u64,
}

impl Id {
    fn parse(value: &str) -> Result<Self, CapabilityError> {
        let invalid = || CapabilityError::new("invalid_handle", "invalid capability identifier");
        if value.len() > 180 {
            return Err(invalid());
        }
        let mut fields = value.split('-');
        if fields.next() != Some("pe1") {
            return Err(invalid());
        }
        let kind = match fields.next() {
            Some("s") => Kind::Sender,
            Some("r") => Kind::Receiver,
            Some("q") => Kind::RecoverableReceiver,
            Some("e") => Kind::Waiter,
            Some("t") => Kind::Watch,
            Some("w") => Kind::Work,
            _ => return Err(invalid()),
        };
        let mut number = || {
            let text = fields.next().ok_or_else(invalid)?;
            let value = u64::from_str_radix(text, 16).map_err(|_| invalid())?;
            if format!("{value:x}") != text {
                return Err(invalid());
            }
            Ok(value)
        };
        let thread = number()?;
        let scope = number()?;
        let pid = u32::try_from(number()?).map_err(|_| invalid())?;
        let birth = number()?;
        let owner = number()?;
        let slot = usize::try_from(number()?).map_err(|_| invalid())?;
        let generation = number()?;
        if fields.next().is_some() || thread == 0 || scope == 0 || pid == 0 || generation == 0 {
            return Err(invalid());
        }

        Ok(Self {
            kind,
            thread,
            scope,
            pid,
            birth,
            owner,
            slot,
            generation,
        })
    }

    fn encode(self) -> String {
        format!(
            "pe1-{}-{:x}-{:x}-{:x}-{:x}-{:x}-{:x}-{:x}",
            self.kind.code(),
            self.thread,
            self.scope,
            self.pid,
            self.birth,
            self.owner,
            self.slot,
            self.generation
        )
    }
}

struct Slot<T> {
    id: Id,
    value: Option<T>,
    consumed: bool,
}

struct Table<T> {
    slots: Vec<Slot<T>>,
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self { slots: Vec::new() }
    }
}

impl<T> Table<T> {
    fn insert(&mut self, mut id: Id, value: T) -> IssuedId {
        let vacant = self
            .slots
            .iter()
            .position(|slot| slot.value.is_none() && slot.id.generation < u64::MAX);
        id.slot = vacant.unwrap_or(self.slots.len());
        id.generation = vacant.map_or(1, |index| self.slots[index].id.generation + 1);
        let encoded = id.encode();
        let slot = Slot {
            id,
            value: Some(value),
            consumed: false,
        };
        if let Some(index) = vacant {
            self.slots[index] = slot;
        } else {
            self.slots.reserve(1);
            self.slots.push(slot);
        }

        IssuedId { id, encoded }
    }

    fn slot_mut(&mut self, id: Id) -> Result<&mut Slot<T>, CapabilityError> {
        let Some(slot) = self.slots.get_mut(id.slot) else {
            return Err(stale());
        };
        if slot.id.generation != id.generation
            || slot.id.scope != id.scope
            || slot.id.thread != id.thread
            || slot.id.owner != id.owner
        {
            return Err(stale());
        }
        if slot.id.pid != id.pid || slot.id.birth != id.birth {
            return Err(CapabilityError::new(
                "wrong_process",
                "capability was not inherited by this process",
            ));
        }
        if slot.id.kind != id.kind {
            return Err(wrong_kind());
        }
        if slot.value.is_none() {
            return Err(if slot.consumed {
                CapabilityError::new("receiver_consumed", "receiver was consumed").consumed()
            } else {
                CapabilityError::new("closed", "capability is closed")
            });
        }

        Ok(slot)
    }

    fn get(&mut self, id: Id) -> Result<&mut T, CapabilityError> {
        Ok(self
            .slot_mut(id)?
            .value
            .as_mut()
            .expect("validated occupied slot"))
    }

    fn take(&mut self, id: Id, consumed: bool) -> Result<T, CapabilityError> {
        let slot = self.slot_mut(id)?;
        slot.consumed = consumed;
        Ok(slot.value.take().expect("validated occupied slot"))
    }
}

struct IssuedId {
    id: Id,
    encoded: String,
}

struct SlotRollback<'a, T> {
    table: &'a mut Table<T>,
    id: Option<Id>,
}

impl<T> Drop for SlotRollback<'_, T> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.table.slots[id.slot].value.take();
        }
    }
}

enum Claim {
    Once(UnixStream),
    Recoverable(Lease),
}

struct Endpoint {
    wake: WakeReceiver,
    claim: Claim,
}

struct SenderState {
    owner_thread: ThreadId,
    thread: u64,
    scope: u64,
    process: ProcessIdentity,
    senders: Table<WakeSender>,
}

impl SenderState {
    fn validate(&self, value: &str) -> Result<Id, CapabilityError> {
        let id = Id::parse(value)?;
        if id.kind != Kind::Sender || id.owner != 0 {
            return Err(wrong_kind());
        }
        if id.scope != self.scope || id.thread != self.thread {
            return Err(stale());
        }
        Ok(id)
    }

    fn mint(&self) -> Id {
        Id {
            kind: Kind::Sender,
            thread: self.thread,
            scope: self.scope,
            pid: self.process.pid().get(),
            birth: self.process.start_token(),
            owner: 0,
            slot: 0,
            generation: 1,
        }
    }
}

impl CapabilityRuntime {
    /// Opens an execution-scoped [`CapabilityScope`] on the calling thread.
    ///
    /// Only one scope may be active per [`CapabilityRuntime`] at a time.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if a scope is already active, the current
    /// process identity cannot be read, or the internal ID space is exhausted.
    pub fn enter(&self) -> Result<CapabilityScope, CapabilityError> {
        CapabilityScope::enter(self)
    }

    fn with_senders<T>(
        &self,
        operation: impl FnOnce(&mut SenderState) -> Result<T, CapabilityError>,
    ) -> Result<T, CapabilityError> {
        // Operations never call PHP or yield while holding this lock. An unwind
        // leaves completed table operations or locally owned resources; poison
        // recovery preserves those invariants.
        let mut store = self
            .inner
            .senders
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let state = store.as_mut().ok_or_else(|| {
            CapabilityError::new("wrong_thread", "no execution capability scope exists")
        })?;

        // A sender callback on the surviving execution thread retires inherited
        // waiters before using the sender store. A nested sender operation skips
        // this because the outer state callback already owns the state claim.
        if state.owner_thread == std::thread::current().id()
            && let Ok(_claim) = StateClaim::acquire(&self.inner)
        {
            let owner_state = self.inner.state.load(Ordering::Acquire);
            if !owner_state.is_null() {
                // SAFETY: the active sender state proves this is the owner thread
                // and `StateClaim` excludes a simultaneous owner-thread access.
                let owner_state = unsafe { &mut *owner_state };
                if owner_state.process.pid().get() != std::process::id() {
                    owner_state.waiters = Table::default();
                    owner_state.process =
                        ProcessIdentity::current().map_err(ProcessEventError::from)?;
                }
            }
        }
        if state.process.pid().get() != std::process::id() {
            state.process = ProcessIdentity::current().map_err(ProcessEventError::from)?;
        }
        operation(state)
    }
}

struct Waiter {
    core: ProcessEventWait,
    // Field order releases all reading/signal authority before the process lock.
    _lease: Option<Lease>,
    owner: u64,
    watches: Table<WatchToken>,
    work: Table<WorkToken>,
}

struct State {
    thread: u64,
    scope: u64,
    process: ProcessIdentity,
    endpoints: Table<Endpoint>,
    waiters: Table<Waiter>,
}

impl State {
    fn mint(&self, kind: Kind, owner: u64) -> Id {
        Id {
            kind,
            thread: self.thread,
            scope: self.scope,
            pid: self.process.pid().get(),
            birth: self.process.start_token(),
            owner,
            slot: 0,
            generation: 1,
        }
    }

    fn validate(&self, value: &str, kind: Option<Kind>) -> Result<Id, CapabilityError> {
        let id = Id::parse(value)?;
        if kind.is_some_and(|expected| expected != id.kind) {
            return Err(wrong_kind());
        }
        if id.thread != self.thread {
            return Err(CapabilityError::new(
                "wrong_thread",
                "capability belongs to another execution thread",
            ));
        }
        if id.scope != self.scope {
            return Err(stale());
        }
        if !matches!(
            id.kind,
            Kind::Sender | Kind::Receiver | Kind::RecoverableReceiver
        ) && (id.pid != self.process.pid().get() || id.birth != self.process.start_token())
        {
            return Err(CapabilityError::new(
                "wrong_process",
                "capability belongs to another process",
            ));
        }
        if matches!(
            id.kind,
            Kind::Sender | Kind::Receiver | Kind::RecoverableReceiver | Kind::Waiter
        ) && id.owner != 0
        {
            return Err(wrong_kind());
        }
        Ok(id)
    }
}

fn busy() -> CapabilityError {
    CapabilityError::new("reentrant_call", "capability callback is already active")
}
fn stale() -> CapabilityError {
    CapabilityError::new("stale_handle", "capability generation is stale")
}
fn wrong_kind() -> CapabilityError {
    CapabilityError::new("wrong_kind", "incorrect capability kind")
}

impl CapabilityRuntime {
    fn with_state<T>(
        &self,
        operation: impl FnOnce(&mut State) -> Result<T, CapabilityError>,
    ) -> Result<T, CapabilityError> {
        {
            let store = self
                .inner
                .senders
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let active = store.as_ref().ok_or_else(|| {
                CapabilityError::new(
                    "wrong_thread",
                    "no capability scope exists on this execution thread",
                )
            })?;
            if active.owner_thread != std::thread::current().id() {
                return Err(CapabilityError::new(
                    "wrong_thread",
                    "no capability scope exists on this execution thread",
                ));
            }
        }

        let _claim = StateClaim::acquire(&self.inner)?;
        let state = self.inner.state.load(Ordering::Acquire);
        if state.is_null() {
            return Err(CapabilityError::new(
                "wrong_thread",
                "no capability scope exists on this execution thread",
            ));
        }
        // SAFETY: the sender state proved this is the active owner thread and
        // `StateClaim` excludes reentrant access on that thread. The non-Send
        // scope that allocated the pointer remains alive for the call.
        let state = unsafe { &mut *state };
        if state.process.pid().get() != std::process::id() {
            state.waiters = Table::default();
            state.process = ProcessIdentity::current().map_err(ProcessEventError::from)?;
        }

        operation(state)
    }
}

impl CapabilityRuntime {
    /// Creates a pre-fork wake channel, returning `(sender_handle, receiver_handle)`.
    ///
    /// The receiver handle can be claimed at most once by a forked child via
    /// [`Self::after_fork`].
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if called outside an active scope or if
    /// OS socket setup fails.
    pub fn create_channel(&self) -> Result<(String, String), CapabilityError> {
        self.create_with_claim(
            || {
                let (claim, mut writer) = UnixStream::pair().map_err(kernel)?;
                writer.write_all(&[1]).map_err(kernel)?;
                drop(writer);
                claim.set_nonblocking(true).map_err(kernel)?;
                Ok(Claim::Once(claim))
            },
            || {},
        )
    }

    /// Creates a pre-fork wake channel whose receiver is guarded by an
    /// unlinked local file lock so successive replacement children can claim
    /// it one at a time.
    ///
    /// Each child that calls [`Self::after_fork`] consumes its own local
    /// receiver handle and holds the lock until its waiter drops or the child
    /// exits, while the single-threaded parent keeps its inherited handle for
    /// future replacements.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if no scope is active, wake socket setup
    /// fails, or the system temp directory does not support local file locks.
    pub fn create_recoverable_channel(&self) -> Result<(String, String), CapabilityError> {
        self.create_with_claim(|| Lease::create().map(Claim::Recoverable), || {})
    }

    fn create_with_claim(
        &self,
        claim: impl FnOnce() -> Result<Claim, CapabilityError>,
        between: impl FnOnce(),
    ) -> Result<(String, String), CapabilityError> {
        self.with_state(|state| {
            let (sender, wake) = wake_channel()?;
            let claim = claim()?;
            let kind = match claim {
                Claim::Once(_) => Kind::Receiver,
                Claim::Recoverable(_) => Kind::RecoverableReceiver,
            };
            self.with_senders(|senders| {
                let sender = senders.senders.insert(senders.mint(), sender);
                let mut rollback = SlotRollback {
                    table: &mut senders.senders,
                    id: Some(sender.id),
                };
                between();
                let receiver = state
                    .endpoints
                    .insert(state.mint(kind, 0), Endpoint { wake, claim });
                rollback.id = None;
                Ok((sender.encoded, receiver.encoded))
            })
        })
    }

    /// Duplicates a sender handle for use on any thread.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `sender` is invalid/closed or OS
    /// descriptor duplication fails.
    pub fn clone_sender(&self, sender: &str) -> Result<String, CapabilityError> {
        self.with_senders(|state| {
            let id = state.validate(sender)?;
            let sender = state.senders.get(id)?.try_clone()?;
            Ok(state.senders.insert(state.mint(), sender).encoded)
        })
    }

    /// Sends a wake notification through `sender` after writing durable work.
    ///
    /// Safe to call from any thread sharing this [`CapabilityRuntime`].
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `sender` is invalid/closed, the
    /// receiver has closed, or sending fails.
    pub fn notify(&self, sender: &str) -> Result<WakeStatus, CapabilityError> {
        self.with_senders(|state| {
            let id = state.validate(sender)?;
            state.senders.get(id)?.notify().map_err(Into::into)
        })
    }

    /// Claims `receiver` inside a forked descendant process and returns a new
    /// waiter handle.
    ///
    /// Once claimed, the receiver handle is consumed even if constructing the
    /// underlying [`ProcessEventWait`] fails afterward (check
    /// [`CapabilityError::receiver_consumed`]). The parent must fork while
    /// single-threaded, and the child must call this before spawning threads.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if called in the parent process, if
    /// another child already owns the receiver, or if [`ProcessEventWait::after_fork`]
    /// fails.
    pub fn after_fork(
        &self,
        receiver: &str,
        options: ProcessEventOptions,
    ) -> Result<String, CapabilityError> {
        self.with_state(|state| {
            let id = state.validate(receiver, None)?;
            if !matches!(id.kind, Kind::Receiver | Kind::RecoverableReceiver) {
                return Err(wrong_kind());
            }
            if id.pid == state.process.pid().get() && id.birth == state.process.start_token() {
                return Err(CapabilityError::new(
                    "parent_process",
                    "receiver must be claimed after fork",
                ));
            }
            // Local ownership closes a newly acquired lease even if later construction unwinds.
            // A failed lock attempt restores the same slot without allocating or changing generation.
            let endpoint = state.endpoints.take(id, true)?;
            let claimed = match &endpoint.claim {
                Claim::Once(claim) => {
                    let mut claim = claim;
                    let mut byte = [0];
                    loop {
                        match claim.read(&mut byte) {
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                continue;
                            }
                            result => break result.map(|read| read != 0).map_err(kernel),
                        }
                    }
                }
                Claim::Recoverable(lease) => lease.acquire().map(|()| true),
            };
            match claimed {
                Err(error) => {
                    let slot = &mut state.endpoints.slots[id.slot];
                    slot.value = Some(endpoint);
                    slot.consumed = false;
                    return Err(error);
                }
                Ok(false) => {
                    return Err(CapabilityError::new(
                        "receiver_already_claimed",
                        "another descendant claimed the receiver",
                    )
                    .consumed());
                }
                Ok(true) => {}
            }
            let Endpoint { wake, claim } = endpoint;
            let lease = match claim {
                Claim::Once(_) => None,
                Claim::Recoverable(lease) => Some(lease),
            };
            let owner = self.inner.next_id().map_err(CapabilityError::consumed)?;
            let core = ProcessEventWait::after_fork(wake, options)
                .map_err(CapabilityError::from)
                .map_err(CapabilityError::consumed)?;
            let waiter = Waiter {
                core,
                _lease: lease,
                owner,
                watches: Table::default(),
                work: Table::default(),
            };
            Ok(state
                .waiters
                .insert(state.mint(Kind::Waiter, 0), waiter)
                .encoded)
        })
    }

    /// Registers a one-shot exit watch for `process` on `waiter`, returning a
    /// watch-token handle.
    ///
    /// Watching never grants permission to signal or reap the target process.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `waiter` is invalid, `process` is
    /// already gone/reused/watched, or OS watch setup fails.
    pub fn watch(&self, waiter: &str, process: ProcessIdentity) -> Result<String, CapabilityError> {
        self.with_state(|state| {
            let id = state.validate(waiter, Some(Kind::Waiter))?;
            let mut token_id = state.mint(Kind::Watch, 0);
            let waiter = state.waiters.get(id)?;
            token_id.owner = waiter.owner;
            let token = waiter.core.watch(process)?;
            Ok(waiter.watches.insert(token_id, token).encoded)
        })
    }

    fn token_id(state: &State, value: &str, kind: Kind) -> Result<Id, CapabilityError> {
        state.validate(value, Some(kind))
    }

    fn token_error(error: CapabilityError) -> CapabilityError {
        if matches!(error.reason(), "closed" | "stale_handle") {
            CapabilityError::new("stale_token", "token is no longer active")
        } else {
            error
        }
    }

    fn check_token_owner(id: Id, waiter: &Waiter) -> Result<(), CapabilityError> {
        if id.owner != waiter.owner {
            return Err(CapabilityError::new(
                "foreign_token",
                "token belongs to another waiter",
            ));
        }
        Ok(())
    }

    /// Cancels an active watch registration identified by `token` on `waiter`.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `waiter` or `token` is invalid,
    /// foreign, or stale, or if OS unregistration fails.
    pub fn unwatch(&self, waiter: &str, token: &str) -> Result<(), CapabilityError> {
        self.with_state(|state| {
            let id = state.validate(waiter, Some(Kind::Waiter))?;
            let token_id = Self::token_id(state, token, Kind::Watch)?;
            let waiter = state.waiters.get(id)?;
            Self::check_token_owner(token_id, waiter)?;
            let token = waiter
                .watches
                .get(token_id)
                .map_err(Self::token_error)?
                .clone();
            waiter.core.unwatch(token)?;
            waiter
                .watches
                .take(token_id, false)
                .map_err(Self::token_error)?;
            Ok(())
        })
    }

    fn deadline(timeout: Option<i64>, now: Instant) -> Result<Option<Instant>, CapabilityError> {
        timeout
            .map(|nanoseconds| {
                let nanoseconds = u64::try_from(nanoseconds).map_err(|_| {
                    CapabilityError::new("invalid_timeout", "timeout must be nonnegative")
                })?;
                now.checked_add(Duration::from_nanos(nanoseconds))
                    .ok_or_else(|| {
                        CapabilityError::new(
                            "timeout_out_of_range",
                            "timeout exceeds the monotonic clock range",
                        )
                    })
            })
            .transpose()
    }

    /// Blocks `waiter` for up to `timeout` nanoseconds (`None` waits
    /// indefinitely) and returns the resulting [`Event`] list.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `waiter` is invalid, `timeout` is
    /// negative or overflows, a previous work token was not consumed yet, or
    /// the OS wait fails.
    pub fn wait(&self, waiter: &str, timeout: Option<i64>) -> Result<Vec<Event>, CapabilityError> {
        let deadline = Self::deadline(timeout, Instant::now())?;
        self.with_state(|state| {
            let id = state.validate(waiter, Some(Kind::Waiter))?;
            let mut work_id = state.mint(Kind::Work, 0);
            let waiter = state.waiters.get(id)?;
            work_id.owner = waiter.owner;
            waiter
                .core
                .wait_until(deadline)?
                .into_events()
                .into_iter()
                .map(|event| match event {
                    ProcessEvent::WorkReady(token) => Ok(Event::WorkReady {
                        token: waiter.work.insert(work_id, token).encoded,
                    }),
                    ProcessEvent::SignalObserved(signal) => Ok(Event::SignalObserved(signal)),
                    ProcessEvent::ProcessExited { watch, process } => {
                        let slot = waiter
                            .watches
                            .slots
                            .iter_mut()
                            .find(|slot| slot.value.as_ref() == Some(&watch))
                            .ok_or_else(|| {
                                CapabilityError::new(
                                    "stale_token",
                                    "exit watch token is unavailable",
                                )
                            })?;
                        slot.value.take();
                        Ok(Event::ProcessExited {
                            watch: slot.id.encode(),
                            process,
                        })
                    }
                    ProcessEvent::WorkSourceClosed => Ok(Event::WorkSourceClosed),
                    ProcessEvent::DeadlineReached => Ok(Event::DeadlineReached),
                })
                .collect()
        })
    }

    /// Consumes a [`Event::WorkReady`] `token` on `waiter` before PHP drains
    /// its durable work source.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `waiter` or `token` is invalid,
    /// foreign, or stale, or if draining the wake socket fails.
    pub fn consume_work(&self, waiter: &str, token: &str) -> Result<(), CapabilityError> {
        self.with_state(|state| {
            let id = state.validate(waiter, Some(Kind::Waiter))?;
            let token_id = Self::token_id(state, token, Kind::Work)?;
            let waiter = state.waiters.get(id)?;
            Self::check_token_owner(token_id, waiter)?;
            let token = waiter
                .work
                .get(token_id)
                .map_err(Self::token_error)?
                .clone();
            waiter.core.consume_work_notification(token)?;
            waiter
                .work
                .take(token_id, false)
                .map_err(Self::token_error)?;
            Ok(())
        })
    }

    /// Closes one live sender, receiver, or waiter handle.
    ///
    /// Closing the same handle twice or passing a watch/work token returns an
    /// error.
    ///
    /// # Errors
    ///
    /// Returns a [`CapabilityError`] if `capability` is malformed, closed,
    /// stale, wrong-kind, or owned by another scope/thread/process.
    pub fn close(&self, capability: &str) -> Result<(), CapabilityError> {
        if Id::parse(capability)?.kind == Kind::Sender {
            return self.with_senders(|state| {
                let id = state.validate(capability)?;
                state.senders.take(id, false)?;
                Ok(())
            });
        }
        self.with_state(|state| {
            let id = state.validate(capability, None)?;
            match id.kind {
                Kind::Receiver | Kind::RecoverableReceiver => {
                    state.endpoints.take(id, false)?;
                }
                Kind::Waiter => {
                    state.waiters.take(id, false)?;
                }
                Kind::Sender | Kind::Watch | Kind::Work => return Err(wrong_kind()),
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
