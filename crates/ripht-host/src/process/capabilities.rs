//! Execution-scoped capabilities for synchronous host-provided PHP callbacks.
//!
//! Endpoints survive a single-threaded fork on the execution thread. Waiters never do:
//! the first callback on the surviving execution thread drops inherited waiters before
//! accessing a handle. Other callback carriers access only senders.
//! Senders alone use a synchronized execution store across callback carriers. Eligible fork
//! parents are single-threaded, outside callbacks, with that store unlocked.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::io::{Read, Write};
use std::marker::PhantomData;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

mod lease;
use lease::Lease;
use std::time::{Duration, Instant};

use super::ProcessIdentity;
use super::events::{
    ObservedSignal, ProcessEvent, ProcessEventError, ProcessEventOptions, ProcessEventWait,
    WakeReceiver, WakeSender, WakeStatus, WatchToken, WorkToken, wake_channel,
};

/// It moves with the host-counters row.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// It moves with the host-counters row.
static SENDERS: Mutex<Option<SenderState>> = Mutex::new(None);

// The calling thread's capability state; it moves with the host-counters row.
thread_local! {
    static THREAD: Cell<Option<u64>> = const { Cell::new(None) };
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// One deterministic bridge failure, independent of a PHP exception implementation.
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

    /// Returns the machine-readable failure code.
    pub const fn reason(&self) -> &'static str {
        self.reason
    }

    /// Reports terminal receiver transfer even when waiter construction failed.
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

fn next_id() -> Result<u64, CapabilityError> {
    NEXT_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| CapabilityError::new("token_exhausted", "capability identity space exhausted"))
}

/// Owns every capability issued by one host PHP execution.
///
/// Keep this guard alive through PHP request shutdown. The PHP execution and any fork
/// must enter on this thread. Senders may be used on serialized callback carriers;
/// receivers and waiters remain on this thread. Every fork parent must be single-threaded
/// and outside a capability callback, so the shared sender store cannot be inherited locked.
#[must_use]
pub struct CapabilityScope {
    scope: u64,
    _thread_bound: PhantomData<Rc<()>>,
}

impl CapabilityScope {
    /// Opens a scope before entering PHP.
    ///
    /// # Errors
    /// Fails for nested scopes, unavailable process identity, or exhausted identities.
    pub fn enter() -> Result<Self, CapabilityError> {
        let mut senders = SENDERS.lock().unwrap_or_else(|error| error.into_inner());
        if senders.is_some() {
            return Err(CapabilityError::new(
                "scope_active",
                "a capability scope is already active",
            ));
        }
        STATE.with(|cell| {
            let mut state = cell.try_borrow_mut().map_err(|_| busy())?;
            if state.is_some() {
                return Err(CapabilityError::new(
                    "scope_active",
                    "a capability scope is already active",
                ));
            }
            let thread = THREAD.with(|slot| -> Result<u64, CapabilityError> {
                match slot.get() {
                    Some(id) => Ok(id),
                    None => {
                        let id = next_id()?;
                        slot.set(Some(id));
                        Ok(id)
                    }
                }
            })?;
            let scope = next_id()?;
            let process = ProcessIdentity::current().map_err(ProcessEventError::from)?;
            *senders = Some(SenderState {
                thread,
                scope,
                process,
                senders: Table::default(),
            });
            *state = Some(State {
                thread,
                scope,
                process,
                endpoints: Table::default(),
                waiters: Table::default(),
            });

            Ok(Self {
                scope,
                _thread_bound: PhantomData,
            })
        })
    }
}

impl Drop for CapabilityScope {
    fn drop(&mut self) {
        STATE.with(|cell| {
            if let Ok(mut state) = cell.try_borrow_mut()
                && state
                    .as_ref()
                    .is_some_and(|state| state.scope == self.scope)
            {
                state.take();
            }
        });
        let mut senders = SENDERS.lock().unwrap_or_else(|error| error.into_inner());
        if senders
            .as_ref()
            .is_some_and(|state| state.scope == self.scope)
        {
            senders.take();
        }
    }
}

/// Closes unpublished capabilities or an affected waiter if PHP return delivery fails.
#[derive(Default)]
#[must_use]
pub struct DeliveryGuard {
    ids: [Option<String>; 2],
    committed: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

impl DeliveryGuard {
    /// Creates an allocation-free rollback guard outside the native panic barrier.
    pub const fn new() -> Self {
        Self {
            ids: [None, None],
            committed: false,
            _thread_bound: PhantomData,
        }
    }

    /// Protects an existing capability before beginning a mutating operation.
    pub fn protect(&mut self, id: &str) {
        self.protect_owned(id.to_owned());
    }

    /// Moves a new capability into rollback ownership without allocating.
    ///
    /// Returns its index for subsequent borrowed serialization with [`Self::id`].
    ///
    /// # Panics
    /// Panics if more than two capabilities are protected by one native operation.
    pub fn protect_owned(&mut self, id: String) -> usize {
        let index = self
            .ids
            .iter()
            .position(Option::is_none)
            .expect("at most two delivery capabilities");
        self.ids[index] = Some(id);
        index
    }

    /// Borrows a protected capability for PHP serialization.
    ///
    /// # Panics
    /// Panics for an index not returned by [`Self::protect_owned`].
    pub fn id(&self, index: usize) -> &str {
        self.ids[index].as_deref().expect("protected capability")
    }

    /// Retains capabilities after the complete PHP return value was delivered.
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DeliveryGuard {
    fn drop(&mut self) {
        if !self.committed {
            for id in self.ids.iter().flatten() {
                let _ = close(id);
            }
        }
    }
}

/// Owned facts that the host can convert to PHP arrays without exposing core tokens.
#[derive(Debug)]
pub enum Event {
    /// Consume this work token before draining durable work.
    WorkReady {
        /// Opaque authority for this one pending work notification.
        token: String,
    },
    /// One of the selected process signals was observed.
    SignalObserved(ObservedSignal),
    /// An exact watched process exited; its registration is retired.
    ProcessExited {
        /// Opaque token of the registration retired by this exit.
        watch: String,
        /// Exact identity observed by that registration.
        process: ProcessIdentity,
    },
    /// All senders closed their endpoint copies.
    WorkSourceClosed,
    /// The supplied relative timeout elapsed.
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

fn with_senders<T>(
    operation: impl FnOnce(&mut SenderState) -> Result<T, CapabilityError>,
) -> Result<T, CapabilityError> {
    STATE.with(|cell| -> Result<(), CapabilityError> {
        // Creation already holds and refreshes TLS. A standalone sender callback on
        // the surviving execution thread retires inherited waiters before accessing a
        // handle. Other carriers have no access to that thread's waiter state.
        if let Ok(mut state) = cell.try_borrow_mut()
            && let Some(state) = state.as_mut()
            && state.process.pid().get() != std::process::id()
        {
            state.waiters = Table::default();
            state.process = ProcessIdentity::current().map_err(ProcessEventError::from)?;
        }
        Ok(())
    })?;
    // Operations never call PHP or yield while holding this lock. An unwind leaves only
    // completed table operations or locally owned resources; recovering poison is safe.
    let mut store = SENDERS.lock().unwrap_or_else(|error| error.into_inner());
    let state = store.as_mut().ok_or_else(|| {
        CapabilityError::new("wrong_thread", "no execution capability scope exists")
    })?;
    if state.process.pid().get() != std::process::id() {
        state.process = ProcessIdentity::current().map_err(ProcessEventError::from)?;
    }
    operation(state)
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

fn with_state<T>(
    operation: impl FnOnce(&mut State) -> Result<T, CapabilityError>,
) -> Result<T, CapabilityError> {
    STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().map_err(|_| busy())?;
        let state = state.as_mut().ok_or_else(|| {
            CapabilityError::new(
                "wrong_thread",
                "no capability scope exists on this execution thread",
            )
        })?;
        if state.process.pid().get() != std::process::id() {
            state.waiters = Table::default();
            state.process = ProcessIdentity::current().map_err(ProcessEventError::from)?;
        }

        operation(state)
    })
}

/// Creates a wake channel before fork.
///
/// # Errors
/// Returns scope, identity, or kernel setup failures.
pub fn create_channel() -> Result<(String, String), CapabilityError> {
    create_with_claim(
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

/// Creates a channel whose receiver can be claimed by successive descendant processes.
///
/// Every successful claim still consumes its local receiver. A single-threaded manager
/// retains its inherited copy for replacements; no receiver or lease descriptor is cloned.
///
/// # Errors
/// Returns scope, identity, wake setup, or unsupported/unavailable local lease failures.
pub fn create_recoverable_channel() -> Result<(String, String), CapabilityError> {
    create_with_claim(|| Lease::create().map(Claim::Recoverable), || {})
}

fn create_with_claim(
    claim: impl FnOnce() -> Result<Claim, CapabilityError>,
    between: impl FnOnce(),
) -> Result<(String, String), CapabilityError> {
    with_state(|state| {
        let (sender, wake) = wake_channel()?;
        let claim = claim()?;
        let kind = match claim {
            Claim::Once(_) => Kind::Receiver,
            Claim::Recoverable(_) => Kind::RecoverableReceiver,
        };
        with_senders(|senders| {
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

/// Duplicates this process's sender endpoint on any callback carrier.
///
/// # Errors
/// Returns invalid capability or kernel duplication failures.
pub fn clone_sender(sender: &str) -> Result<String, CapabilityError> {
    with_senders(|state| {
        let id = state.validate(sender)?;
        let sender = state.senders.get(id)?.try_clone()?;
        Ok(state.senders.insert(state.mint(), sender).encoded)
    })
}

/// Publishes a wake hint after the producer has published its durable work.
///
/// # Errors
/// Returns invalid capability, receiver closure, or kernel failures.
pub fn notify(sender: &str) -> Result<WakeStatus, CapabilityError> {
    with_senders(|state| {
        let id = state.validate(sender)?;
        state.senders.get(id)?.notify().map_err(Into::into)
    })
}

/// Claims the sole receiver in a descendant process.
///
/// Successful claim is terminal even if platform construction subsequently fails.
/// The parent must fork while single-threaded; the child must claim before starting threads.
///
/// # Errors
/// Returns ownership, duplicate claim, or core constructor failures.
pub fn after_fork(receiver: &str, options: ProcessEventOptions) -> Result<String, CapabilityError> {
    with_state(|state| {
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
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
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
        let owner = next_id().map_err(CapabilityError::consumed)?;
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

/// Watches one exact process identity without granting signal or reap authority.
///
/// # Errors
/// Returns capability, identity, duplicate watch, or platform failures.
pub fn watch(waiter: &str, process: ProcessIdentity) -> Result<String, CapabilityError> {
    with_state(|state| {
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

/// Removes a live watch registration.
///
/// # Errors
/// Returns ownership, stale token, or platform failures.
pub fn unwatch(waiter: &str, token: &str) -> Result<(), CapabilityError> {
    with_state(|state| {
        let id = state.validate(waiter, Some(Kind::Waiter))?;
        let token_id = token_id(state, token, Kind::Watch)?;
        let waiter = state.waiters.get(id)?;
        check_token_owner(token_id, waiter)?;
        let token = *waiter.watches.get(token_id).map_err(token_error)?;
        waiter.core.unwatch(token)?;
        waiter.watches.take(token_id, false).map_err(token_error)?;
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

/// Blocks for owned facts using a relative nanosecond timeout; `None` blocks indefinitely.
///
/// # Errors
/// Returns capability, timeout, work handshake, or platform failures.
pub fn wait(waiter: &str, timeout: Option<i64>) -> Result<Vec<Event>, CapabilityError> {
    let deadline = deadline(timeout, Instant::now())?;
    with_state(|state| {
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
                        .find(|slot| slot.value == Some(watch))
                        .ok_or_else(|| {
                            CapabilityError::new("stale_token", "exit watch token is unavailable")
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

/// Consumes work readiness before PHP drains its durable work source.
///
/// # Errors
/// Returns ownership, stale token, or platform failures.
pub fn consume_work(waiter: &str, token: &str) -> Result<(), CapabilityError> {
    with_state(|state| {
        let id = state.validate(waiter, Some(Kind::Waiter))?;
        let token_id = token_id(state, token, Kind::Work)?;
        let waiter = state.waiters.get(id)?;
        check_token_owner(token_id, waiter)?;
        let token = *waiter.work.get(token_id).map_err(token_error)?;
        waiter.core.consume_work_notification(token)?;
        waiter.work.take(token_id, false).map_err(token_error)?;
        Ok(())
    })
}

/// Closes exactly one live endpoint or waiter; duplicate native close is an error.
///
/// # Errors
/// Returns malformed, stale, closed, foreign, or wrong-kind capability failures.
pub fn close(capability: &str) -> Result<(), CapabilityError> {
    if Id::parse(capability)?.kind == Kind::Sender {
        return with_senders(|state| {
            let id = state.validate(capability)?;
            state.senders.take(id, false)?;
            Ok(())
        });
    }
    with_state(|state| {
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

#[cfg(test)]
mod tests;
