//! Fixed-size PHP worker pool state machine.
//!
//! [`WorkerPool`] tracks each worker slot's [`WorkerState`], queues requests up
//! to the configured limit when all workers are busy, decides when a worker is
//! recycled or retired (after `max_requests`, idle timeout, soft memory limit,
//! or a rolling reload), and coordinates graceful draining. It performs no
//! process or socket I/O itself; [`HostRuntime`](crate::HostRuntime) drives it
//! for you in normal servers.

use std::collections::VecDeque;
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{PoolConfig, RestartPolicy, WorkerCount};
use crate::control::{
    ShutdownError, ShutdownPhase, ShutdownRequest, ShutdownSnapshot, ShutdownTracker,
};
use ripht_php_protocol::WorkerIdentity;

const MAX_MEMORY_RECYCLES: u8 = 3;
/// Pause before the second start of a slot that completes no request between
/// starts. Each further start doubles it, up to [`MAX_RESTART_PAUSE`].
const FIRST_RESTART_PAUSE: Duration = Duration::from_millis(100);
const MAX_RESTART_PAUSE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
/// Lifecycle state of one PHP worker slot in the pool.
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    /// Spawning a worker process and waiting for its startup handshake.
    Starting,
    /// Ready and waiting to handle the next PHP request.
    Idle,
    /// Currently executing one PHP request.
    Leased,
    /// Shutting down: may finish already-queued requests but accepts no new ones.
    Draining,
    /// Being stopped for recycling, rolling reload, or host shutdown.
    Stopping,
    /// Worker process is still alive after a failed stop or spawn and cannot take requests.
    Unavailable,
    /// No worker process is running; the host starts another after a pause,
    /// because workers in this slot keep ending before they complete a request.
    Waiting,
    /// No worker process is running in this slot and none is due to start.
    Dead,
}

impl WorkerState {
    /// Returns the lowercase name used in status JSON and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Idle => "idle",
            Self::Leased => "leased",
            Self::Draining => "draining",
            Self::Stopping => "stopping",
            Self::Unavailable => "unavailable",
            Self::Waiting => "waiting",
            Self::Dead => "dead",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
/// Point-in-time status of one fixed worker slot, returned in [`HostSnapshot::workers`](crate::HostSnapshot::workers).
#[non_exhaustive]
pub struct WorkerStatus {
    /// Zero-based index of this worker slot.
    pub slot_id: u32,
    /// Monotonic generation counter incremented each time this slot spawns a new worker process.
    pub generation: NonZeroU64,
    /// OS process ID of the current worker process, if one is running.
    pub pid: Option<u32>,
    /// Current lifecycle state of this slot.
    pub state: WorkerState,
    /// Total PHP requests completed by this slot across all worker generations.
    pub request_count: u64,
    /// ID of the most recent request leased to this slot, if any.
    pub last_request_id: Option<u64>,
    /// How many PHP children the current worker had booted when it first held
    /// every child it starts ahead of requests; `0` until then, and for a
    /// worker that starts none.
    pub prespawned: u32,
}

struct WorkerSlot {
    status: WorkerStatus,
    requests_in_generation: u32,
    active_request: Option<u64>,
    memory_recycle_pending: Option<PendingMemoryAction>,
    configuration_recycle_pending: bool,
    /// Set by the worker's own request through the host request port; consumed
    /// when that request completes.
    host_recycle_pending: bool,
    memory_recycle_streak: u8,
    memory_recycle_triggered: bool,
    /// Replacements started since this slot last completed a request.
    restarts: u32,
    /// Roll epoch the current generation was started in.
    epoch: u64,
    /// Set on a leased stale slot by a roll; consumed when its request completes.
    roll_pending: bool,
    /// The slot is dead because the memory circuit breaker retired it.
    retired: bool,
}

impl WorkerSlot {
    /// Whether an admitted request can expect this slot to run it. A start
    /// that follows a failed one doesn't count: requests would wait for as
    /// long as the failure takes and still be refused.
    fn is_serviceable(&self) -> bool {
        match self.status.state {
            WorkerState::Starting => self.restarts <= 1,
            WorkerState::Idle
            | WorkerState::Leased
            | WorkerState::Draining
            | WorkerState::Stopping => true,
            WorkerState::Unavailable | WorkerState::Waiting | WorkerState::Dead => false,
        }
    }

    /// Moves to the next generation: at once for the first replacement since
    /// the slot last completed a request, after a growing pause for later ones.
    fn restart(&mut self) -> Result<ExitAction, PoolError> {
        let generation = self
            .status
            .generation
            .checked_add(1)
            .ok_or(PoolError::GenerationExhausted)?;
        let earlier = self.restarts;

        self.status.generation = generation;
        self.restarts = earlier.saturating_add(1);
        self.retired = false;
        if earlier == 0 {
            self.status.state = WorkerState::Starting;
            return Ok(ExitAction::Restart { generation });
        }

        self.status.state = WorkerState::Waiting;
        Ok(ExitAction::Retry {
            generation,
            after: FIRST_RESTART_PAUSE
                .saturating_mul(2_u32.saturating_pow(earlier - 1))
                .min(MAX_RESTART_PAUSE),
        })
    }
}

/// How a roll left every slot once none is stale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RollTally {
    pub(crate) replaced: u32,
    pub(crate) retired: u32,
    pub(crate) stopped_by_policy: u32,
}

/// The generation every slot must reach, and while a roll runs, how many
/// slots it may hold out of service.
#[derive(Default)]
struct Roll {
    epoch: u64,
    /// The epoch workers start in: `epoch`, or the one before while a roll
    /// still prepares what its workers start with.
    start_epoch: u64,
    max_unavailable: Option<NonZeroU32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingMemoryAction {
    Recycle,
    Retire,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemoryAction {
    Recycle,
    Retire,
    Deferred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfigurationFailureAction {
    Recycle,
    Deferred,
}

/// One queued request waiting to be leased to an idle worker.
pub(crate) struct Job<T> {
    /// Host-unique request identifier.
    pub request_id: u64,
    /// Request payload handed to the worker transport.
    pub payload: T,
}

/// Exclusive assignment of one [`Job`] to one exact worker process generation.
pub(crate) struct Lease<T> {
    /// Slot, generation, and PID of the worker executing this request.
    pub worker: WorkerIdentity,
    /// Assigned request.
    pub job: Job<T>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Reason the host refused a new request (mapped to `503 Service Unavailable` by [`host_router`](crate::host_router)).
#[non_exhaustive]
pub enum AdmissionError {
    /// The host is draining or shutting down and no longer accepts new requests.
    Draining,
    /// All workers are busy and the bounded queue is full.
    QueueFull,
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Draining => "worker pool is draining",
            Self::QueueFull => "worker queue is full",
        };

        formatter.write_str(message)
    }
}

impl std::error::Error for AdmissionError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Invalid worker-pool state transition.
#[non_exhaustive]
pub enum PoolError {
    /// The supplied slot identifier does not exist.
    UnknownSlot,
    /// The nonzero worker generation counter cannot advance.
    GenerationExhausted,
    /// The worker PID or generation does not match the slot.
    InvalidWorkerIdentity,
    /// The slot cannot perform the requested transition.
    InvalidState,
    /// The request does not own the active lease.
    InvalidRequest,
}

/// Pool construction failure caused by a mismatched worker-count policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PoolBuildError {
    /// Fixed construction requires a fixed count in the validated config.
    FixedCountRequired,
    /// Automatic construction requires the automatic count policy.
    AutoCountRequired,
}

impl std::fmt::Display for PoolBuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FixedCountRequired => formatter.write_str("pool config must use a fixed count"),
            Self::AutoCountRequired => formatter.write_str("pool config must use automatic count"),
        }
    }
}

impl std::error::Error for PoolBuildError {}

impl std::fmt::Display for PoolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::UnknownSlot => "worker slot does not exist",
            Self::GenerationExhausted => "worker generation is exhausted",
            Self::InvalidWorkerIdentity => "worker identity does not match the active generation",
            Self::InvalidState => "worker slot is not in the required state",
            Self::InvalidRequest => "request does not hold the active worker lease",
        };

        formatter.write_str(message)
    }
}

impl std::error::Error for PoolError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// What the host should do with a worker process after a request finishes.
#[non_exhaustive]
pub(crate) enum CompletionAction {
    /// Keep the worker alive and lease the next request to it.
    Reuse,
    /// Stop this worker and spawn a fresh replacement (for example `max_requests`
    /// reached, soft memory limit exceeded, or a rolling reload).
    Recycle,
    /// Stop this worker and leave the slot dead without restarting (triggered
    /// after three consecutive memory-limit recycles).
    Retire,
    /// Stop this worker without spawning a replacement (for example during shutdown).
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Whether the host should spawn a replacement after a worker process exits or
/// fails to start.
pub(crate) enum ExitAction {
    /// Spawn a new worker process assigned `generation`.
    Restart {
        /// Next monotonic generation number for this slot.
        generation: NonZeroU64,
    },
    /// Spawn a new worker process assigned `generation` after a pause, during
    /// which the slot is [`WorkerState::Waiting`].
    Retry {
        /// Next monotonic generation number for this slot.
        generation: NonZeroU64,
        /// The pause.
        after: Duration,
    },
    /// Leave the slot [`WorkerState::Dead`] with no replacement.
    Stop,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
/// Classification of why a worker process exited.
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum WorkerExit {
    /// The worker exited with status `0` without being asked to recycle.
    Clean,
    /// The worker crashed (non-zero exit, fatal signal, segfault, or hard memory limit).
    Crash,
    /// The host stopped the worker to replace it with a fresh process.
    Recycled,
    /// The host stopped the worker permanently (shutdown or memory circuit breaker).
    Retired,
}

/// Fixed-size worker pool state machine with bounded FIFO queueing.
///
/// Typical lifecycle for one request:
///
/// 1. [`Self::admit_reserved`] — enqueue the request (fails with [`AdmissionError::QueueFull`]
///    when the queue is full or [`AdmissionError::Draining`] during shutdown).
/// 2. [`Self::mark_ready`] — mark a starting slot idle once its worker handshake succeeds.
/// 3. [`Self::lease_next`] — hand the oldest queued request to an idle slot.
/// 4. [`Self::complete`] — finish the request and inspect the returned
///    [`CompletionAction`] (`Reuse`, `Recycle`, `Retire`, or `Stop`).
/// 5. [`Self::worker_exited`] — record a worker process exit (at any time,
///    including a mid-request crash) and inspect [`ExitAction`].
pub(crate) struct WorkerPool<T> {
    config: PoolConfig,
    queue: VecDeque<Job<T>>,
    slots: Vec<WorkerSlot>,
    control: ShutdownTracker,
    trace_demoted: u64,
    roll: Roll,
}

impl<T> WorkerPool<T> {
    /// Creates slots from a validated fixed-count policy.
    ///
    /// # Errors
    ///
    /// - [`PoolBuildError::FixedCountRequired`] — the config worker count is
    ///   not [`WorkerCount::Fixed`].
    pub fn from_fixed(config: PoolConfig) -> Result<Self, PoolBuildError> {
        let WorkerCount::Fixed(workers) = config.workers() else {
            return Err(PoolBuildError::FixedCountRequired);
        };

        Ok(Self::with_count(config, workers))
    }

    /// Resolves an automatic count once and creates fixed runtime slots.
    ///
    /// # Errors
    ///
    /// - [`PoolBuildError::AutoCountRequired`] — the config worker count is
    ///   not [`WorkerCount::Auto`].
    pub fn from_auto(
        config: PoolConfig,
        resolve: impl FnOnce() -> NonZeroU32,
    ) -> Result<Self, PoolBuildError> {
        if config.workers() != WorkerCount::Auto {
            return Err(PoolBuildError::AutoCountRequired);
        }

        Ok(Self::with_count(config, resolve()))
    }

    fn with_count(config: PoolConfig, workers: NonZeroU32) -> Self {
        let slots = (0..workers.get())
            .map(|slot_id| WorkerSlot {
                status: WorkerStatus {
                    slot_id,
                    generation: NonZeroU64::MIN,
                    pid: None,
                    state: WorkerState::Starting,
                    request_count: 0,
                    last_request_id: None,
                    prespawned: 0,
                },
                requests_in_generation: 0,
                active_request: None,
                memory_recycle_pending: None,
                configuration_recycle_pending: false,
                host_recycle_pending: false,
                memory_recycle_streak: 0,
                memory_recycle_triggered: false,
                restarts: 0,
                epoch: 0,
                roll_pending: false,
                retired: false,
            })
            .collect();

        Self {
            config,
            queue: VecDeque::new(),
            slots,
            control: ShutdownTracker::running(0),
            trace_demoted: 0,
            roll: Roll::default(),
        }
    }

    /// Admits a job when the host is running and a worker or queue place remains.
    ///
    /// # Errors
    ///
    /// - [`AdmissionError::Draining`] — shutdown has been requested, so new
    ///   admission is refused.
    /// - [`AdmissionError::QueueFull`] — active and queued jobs already fill
    ///   every serviceable worker and the configured queue.
    pub(crate) fn admit_reserved(&mut self, job: Job<T>) -> Result<(), AdmissionError> {
        if !self.control.snapshot().admits_work() {
            return Err(AdmissionError::Draining);
        }
        let serviceable = self
            .slots
            .iter()
            .filter(|slot| slot.is_serviceable())
            .count();
        let active = self
            .slots
            .iter()
            .filter(|slot| slot.active_request.is_some())
            .count();
        let capacity = serviceable.saturating_add(self.config.queue().get() as usize);
        if active.saturating_add(self.queue.len()) >= capacity {
            return Err(AdmissionError::QueueFull);
        }

        self.queue.push_back(job);

        Ok(())
    }

    /// Records a successful handshake for the exact starting generation.
    ///
    /// # Errors
    ///
    /// - [`PoolError::UnknownSlot`] — the identity names no configured slot.
    /// - [`PoolError::InvalidWorkerIdentity`] — the generation does not match
    ///   the slot, or the slot is not starting.
    pub fn mark_ready(&mut self, identity: WorkerIdentity) -> Result<(), PoolError> {
        self.mark_ready_from(identity, self.roll.epoch)
    }

    /// Records a handshake for a generation started in roll `epoch`: forked
    /// from a template of that epoch, or executed while it was current.
    pub(crate) fn mark_ready_from(
        &mut self,
        identity: WorkerIdentity,
        epoch: u64,
    ) -> Result<(), PoolError> {
        let slot = self.slot_mut(identity.slot_id())?;

        if slot.status.generation != identity.generation()
            || slot.status.state != WorkerState::Starting
        {
            return Err(PoolError::InvalidWorkerIdentity);
        }

        slot.status.pid = Some(identity.pid().get());
        slot.status.state = WorkerState::Idle;
        slot.memory_recycle_pending = None;
        slot.configuration_recycle_pending = false;
        slot.host_recycle_pending = false;
        slot.memory_recycle_triggered = false;
        slot.epoch = epoch;

        Ok(())
    }

    /// Records that `worker` has booted all PHP children it starts ahead of
    /// requests.
    pub(crate) fn children_prespawned(&mut self, worker: WorkerIdentity, children: u32) {
        if let Ok(slot) = self.slot_mut(worker.slot_id())
            && slot.status.generation == worker.generation()
            && slot.status.pid == Some(worker.pid().get())
        {
            slot.status.prespawned = children;
        }
    }

    /// Leases the oldest admitted job to an idle worker slot.
    ///
    /// Returns `Ok(None)` when no job is queued.
    ///
    /// # Errors
    ///
    /// - [`PoolError::UnknownSlot`] — `slot_id` names no configured slot.
    /// - [`PoolError::InvalidState`] — the slot is neither idle nor
    ///   draining, or a job is available but the slot has no live PID.
    pub fn lease_next(&mut self, slot_id: u32) -> Result<Option<Lease<T>>, PoolError> {
        let slot = self.slot(slot_id)?;

        if !matches!(slot.status.state, WorkerState::Idle | WorkerState::Draining) {
            return Err(PoolError::InvalidState);
        }

        let Some(job) = self.queue.pop_front() else {
            return Ok(None);
        };
        let request_id = job.request_id;
        let slot = self.slot_mut(slot_id)?;
        let worker = slot
            .status
            .pid
            .and_then(NonZeroU32::new)
            .map(|pid| WorkerIdentity::new(slot_id, slot.status.generation, pid))
            .ok_or(PoolError::InvalidState)?;

        slot.status.state = WorkerState::Leased;
        slot.status.last_request_id = Some(request_id);
        slot.active_request = Some(request_id);

        Ok(Some(Lease { worker, job }))
    }

    /// Completes an exact request lease and returns the required process action.
    ///
    /// # Errors
    ///
    /// - [`PoolError::UnknownSlot`] — the identity names no configured slot.
    /// - [`PoolError::InvalidWorkerIdentity`] — the generation or PID does
    ///   not match the slot.
    /// - [`PoolError::InvalidRequest`] — the slot is not leased, or
    ///   `request_id` does not own the active lease.
    pub fn complete(
        &mut self,
        worker: WorkerIdentity,
        request_id: u64,
    ) -> Result<CompletionAction, PoolError> {
        let draining = !self.control.snapshot().admits_work();
        let queue_empty = self.queue.is_empty();
        let max_requests = self.config.max_requests().get();
        let roll_room = self.roll_has_room_besides(worker.slot_id());
        let slot = self.slot_mut(worker.slot_id())?;

        ensure_owned_lease(slot, worker, request_id)?;

        let roll_pending = std::mem::take(&mut slot.roll_pending);
        slot.active_request = None;
        slot.restarts = 0;
        slot.status.request_count = slot.status.request_count.saturating_add(1);
        slot.requests_in_generation = slot.requests_in_generation.saturating_add(1);

        let action = if slot.status.state == WorkerState::Stopping {
            CompletionAction::Stop
        } else if slot.configuration_recycle_pending {
            slot.configuration_recycle_pending = false;
            slot.status.state = WorkerState::Stopping;
            CompletionAction::Recycle
        } else if let Some(action) = slot.memory_recycle_pending.take() {
            slot.status.state = WorkerState::Stopping;
            match action {
                PendingMemoryAction::Recycle => CompletionAction::Recycle,
                PendingMemoryAction::Retire => CompletionAction::Retire,
            }
        } else if slot.host_recycle_pending {
            slot.host_recycle_pending = false;
            slot.status.state = WorkerState::Stopping;
            CompletionAction::Recycle
        } else if roll_pending && roll_room {
            slot.status.state = WorkerState::Stopping;
            CompletionAction::Recycle
        } else if draining && queue_empty {
            slot.status.state = WorkerState::Draining;
            CompletionAction::Stop
        } else if draining {
            slot.status.state = WorkerState::Draining;
            CompletionAction::Reuse
        } else if slot.requests_in_generation >= max_requests {
            slot.status.state = WorkerState::Stopping;
            CompletionAction::Recycle
        } else {
            slot.status.state = WorkerState::Idle;
            CompletionAction::Reuse
        };

        Ok(action)
    }

    /// Records process exit and decides whether to start another generation.
    /// A drain starts one while requests are queued, unless it needs a pause.
    ///
    /// # Errors
    ///
    /// - [`PoolError::UnknownSlot`] — the identity names no configured slot.
    /// - [`PoolError::InvalidWorkerIdentity`] — the generation or PID does
    ///   not match the slot.
    /// - [`PoolError::GenerationExhausted`] — the next `u64` generation
    ///   number would overflow.
    pub fn worker_exited(
        &mut self,
        worker: WorkerIdentity,
        exit: WorkerExit,
    ) -> Result<ExitAction, PoolError> {
        let restart = self.config.restart();
        let phase = self.control.snapshot().phase;
        let has_queued_jobs = !self.queue.is_empty();
        let slot = self.slot_mut(worker.slot_id())?;

        if slot.status.generation != worker.generation()
            || slot.status.pid != Some(worker.pid().get())
        {
            return Err(PoolError::InvalidWorkerIdentity);
        }

        slot.status.pid = None;
        slot.status.prespawned = 0;
        slot.active_request = None;
        slot.requests_in_generation = 0;
        slot.memory_recycle_pending = None;
        slot.configuration_recycle_pending = false;
        slot.host_recycle_pending = false;
        slot.roll_pending = false;
        let preserve_memory_streak = slot.memory_recycle_triggered
            && matches!(exit, WorkerExit::Recycled | WorkerExit::Retired);
        slot.memory_recycle_triggered = false;
        if !preserve_memory_streak {
            slot.memory_recycle_streak = 0;
        }

        if exit == WorkerExit::Recycled {
            slot.restarts = 0;
        }
        let may_restart = match phase {
            ShutdownPhase::Running => true,
            ShutdownPhase::Draining => has_queued_jobs && slot.restarts == 0,
            ShutdownPhase::Canceling | ShutdownPhase::Forced | ShutdownPhase::Stopped => false,
        };
        let should_restart = may_restart
            && match (exit, restart) {
                (WorkerExit::Retired, _) => false,
                (WorkerExit::Recycled, _) | (_, RestartPolicy::Always) => true,
                (WorkerExit::Crash, RestartPolicy::OnCrash) => true,
                (WorkerExit::Clean | WorkerExit::Crash, RestartPolicy::Never)
                | (WorkerExit::Clean, RestartPolicy::OnCrash) => false,
            };

        if should_restart {
            slot.restart()
        } else {
            slot.status.state = WorkerState::Dead;
            slot.retired = exit == WorkerExit::Retired;

            Ok(ExitAction::Stop)
        }
    }

    /// Marks the exact leased worker for replacement once its request completes.
    ///
    /// Nothing is stopped here: [`Self::complete`] consumes the mark and returns
    /// [`CompletionAction::Recycle`], so the request that asked still finishes
    /// on the worker it is running on. A memory retirement pending on the same
    /// slot takes precedence when the request completes.
    ///
    /// # Errors
    ///
    /// - [`PoolError::UnknownSlot`] — the identity names no configured slot.
    /// - [`PoolError::InvalidWorkerIdentity`] — the generation or PID does
    ///   not match the slot.
    /// - [`PoolError::InvalidRequest`] — the slot is not leased, or
    ///   `request_id` does not own the active lease.
    pub(crate) fn recycle_after_request(
        &mut self,
        worker: WorkerIdentity,
        request_id: u64,
    ) -> Result<(), PoolError> {
        let slot = self.slot_mut(worker.slot_id())?;

        ensure_lease(slot, worker, request_id)?;
        slot.host_recycle_pending = true;

        Ok(())
    }

    pub(crate) fn cleanup_pending(
        &mut self,
        worker: WorkerIdentity,
        request_id: u64,
    ) -> Result<(), PoolError> {
        let slot = self.slot_mut(worker.slot_id())?;

        ensure_owned_lease(slot, worker, request_id)?;
        slot.active_request = None;
        slot.roll_pending = false;
        slot.status.state = WorkerState::Stopping;

        Ok(())
    }

    /// Records a start that left no process behind and decides whether to
    /// start another generation.
    pub(crate) fn start_failed(
        &mut self,
        slot_id: u32,
        generation: NonZeroU64,
    ) -> Result<ExitAction, PoolError> {
        let may_retry = self.may_retry_starts();
        let slot = self.failed_start(slot_id, generation)?;

        if may_retry {
            return slot.restart();
        }
        slot.status.state = WorkerState::Dead;

        Ok(ExitAction::Stop)
    }

    /// Records a start whose process is still to be reaped.
    pub(crate) fn retain_failed_start(
        &mut self,
        slot_id: u32,
        generation: NonZeroU64,
        identity: Option<WorkerIdentity>,
    ) -> Result<(), PoolError> {
        let slot = self.failed_start(slot_id, generation)?;

        if let Some(identity) = identity {
            if identity.slot_id() != slot_id || identity.generation() != generation {
                return Err(PoolError::InvalidWorkerIdentity);
            }
            slot.status.pid = Some(identity.pid().get());
        }
        slot.status.state = WorkerState::Unavailable;

        Ok(())
    }

    fn failed_start(
        &mut self,
        slot_id: u32,
        generation: NonZeroU64,
    ) -> Result<&mut WorkerSlot, PoolError> {
        let slot = self.slot_mut(slot_id)?;

        if slot.status.generation != generation
            || slot.status.state != WorkerState::Starting
            || slot.status.pid.is_some()
        {
            return Err(PoolError::InvalidState);
        }

        Ok(slot)
    }

    fn may_retry_starts(&self) -> bool {
        self.control.snapshot().admits_work() && self.config.restart() != RestartPolicy::Never
    }

    /// Starts a waiting slot's next generation once its pause has ended.
    pub(crate) fn start_waiting(&mut self, slot_id: u32) -> Result<(), PoolError> {
        let slot = self.slot_mut(slot_id)?;
        if slot.status.state != WorkerState::Waiting {
            return Err(PoolError::InvalidState);
        }
        slot.status.state = WorkerState::Starting;

        Ok(())
    }

    pub(crate) fn retain_unexpected_worker(
        &mut self,
        slot_id: u32,
        expected_generation: NonZeroU64,
        actual: WorkerIdentity,
    ) -> Result<(), PoolError> {
        let slot = self.slot_mut(slot_id)?;
        if slot.status.generation != expected_generation
            || slot.status.state != WorkerState::Starting
            || actual.slot_id() != slot_id
        {
            return Err(PoolError::InvalidState);
        }

        slot.status.generation = actual.generation();
        slot.status.pid = Some(actual.pid().get());
        slot.status.state = WorkerState::Unavailable;
        slot.active_request = None;

        Ok(())
    }

    /// Records the reaped process of a failed start and decides whether to
    /// start another generation.
    pub(crate) fn failed_spawn_reaped(
        &mut self,
        slot_id: u32,
        generation: NonZeroU64,
    ) -> Result<ExitAction, PoolError> {
        let may_retry = self.may_retry_starts();
        let slot = self.slot_mut(slot_id)?;
        if slot.status.generation != generation || slot.status.state != WorkerState::Unavailable {
            return Err(PoolError::InvalidState);
        }
        slot.status.pid = None;

        if may_retry {
            return slot.restart();
        }
        slot.status.state = WorkerState::Dead;

        Ok(ExitAction::Stop)
    }

    pub(crate) fn stop_failed(&mut self, identity: WorkerIdentity) -> Result<(), PoolError> {
        let slot = self.slot_mut(identity.slot_id())?;

        if slot.status.generation != identity.generation()
            || slot.status.pid != Some(identity.pid().get())
            || slot.status.state != WorkerState::Stopping
        {
            return Err(PoolError::InvalidWorkerIdentity);
        }

        slot.status.state = WorkerState::Unavailable;

        Ok(())
    }

    /// Stops admission and begins draining admitted work.
    ///
    /// # Errors
    ///
    /// - [`ShutdownError::RevisionExhausted`] — the `u64` shutdown-request
    ///   generation would overflow.
    pub(crate) fn request_shutdown_at(
        &mut self,
        request: ShutdownRequest,
        origin: std::time::Instant,
    ) -> Result<ShutdownSnapshot, ShutdownError> {
        let snapshot = self.control.request_shutdown_at(request, origin)?;

        for slot in &mut self.slots {
            match slot.status.state {
                WorkerState::Idle => slot.status.state = WorkerState::Draining,
                WorkerState::Waiting => slot.status.state = WorkerState::Dead,
                WorkerState::Starting
                | WorkerState::Leased
                | WorkerState::Draining
                | WorkerState::Stopping
                | WorkerState::Unavailable
                | WorkerState::Dead => {}
            }
        }

        Ok(snapshot)
    }

    /// Marks an idle worker for recycling after its configured idle interval.
    ///
    /// Returns `Ok(false)` when no idle timeout is configured or the
    /// interval has not yet elapsed.
    ///
    /// # Errors
    ///
    /// - [`PoolError::UnknownSlot`] — the identity names no configured slot.
    /// - [`PoolError::InvalidWorkerIdentity`] — the generation or PID does
    ///   not match the slot.
    /// - [`PoolError::InvalidState`] — the slot is not idle.
    pub fn recycle_if_idle(
        &mut self,
        worker: WorkerIdentity,
        idle_for: Duration,
    ) -> Result<bool, PoolError> {
        let Some(idle_timeout) = self.config.idle_timeout() else {
            return Ok(false);
        };
        let slot = self.slot_mut(worker.slot_id())?;

        if slot.status.generation != worker.generation()
            || slot.status.pid != Some(worker.pid().get())
        {
            return Err(PoolError::InvalidWorkerIdentity);
        }

        if slot.status.state != WorkerState::Idle {
            return Err(PoolError::InvalidState);
        }

        if idle_for < idle_timeout {
            return Ok(false);
        }

        slot.status.state = WorkerState::Stopping;

        Ok(true)
    }

    pub(crate) fn live_memory_workers(&self) -> impl Iterator<Item = WorkerIdentity> + '_ {
        self.slots.iter().filter_map(|slot| {
            if !matches!(slot.status.state, WorkerState::Idle | WorkerState::Leased) {
                return None;
            }

            slot.status
                .pid
                .and_then(NonZeroU32::new)
                .map(|pid| WorkerIdentity::new(slot.status.slot_id, slot.status.generation, pid))
        })
    }

    pub(crate) fn worker_memory_exceeded(
        &mut self,
        worker: WorkerIdentity,
    ) -> Result<MemoryAction, PoolError> {
        let slot = self.slot_mut(worker.slot_id())?;

        if slot.status.generation != worker.generation()
            || slot.status.pid != Some(worker.pid().get())
        {
            return Err(PoolError::InvalidWorkerIdentity);
        }

        let action = if slot.memory_recycle_pending.is_some()
            || slot.status.state == WorkerState::Stopping
        {
            return Ok(MemoryAction::Deferred);
        } else {
            slot.memory_recycle_triggered = true;
            slot.memory_recycle_streak = slot.memory_recycle_streak.saturating_add(1);
            if slot.memory_recycle_streak >= MAX_MEMORY_RECYCLES {
                PendingMemoryAction::Retire
            } else {
                PendingMemoryAction::Recycle
            }
        };

        match slot.status.state {
            WorkerState::Idle => {
                slot.status.state = WorkerState::Stopping;
                Ok(match action {
                    PendingMemoryAction::Retire => MemoryAction::Retire,
                    PendingMemoryAction::Recycle => MemoryAction::Recycle,
                })
            }
            WorkerState::Leased => {
                slot.memory_recycle_pending = Some(action);
                Ok(MemoryAction::Deferred)
            }
            _ => Err(PoolError::InvalidState),
        }
    }

    pub(crate) fn trace_configuration_failed(
        &mut self,
        worker: WorkerIdentity,
    ) -> Result<ConfigurationFailureAction, PoolError> {
        let slot = self.slot_mut(worker.slot_id())?;

        if slot.status.generation != worker.generation()
            || slot.status.pid != Some(worker.pid().get())
        {
            return Err(PoolError::InvalidWorkerIdentity);
        }

        match slot.status.state {
            WorkerState::Idle | WorkerState::Draining => {
                slot.status.state = WorkerState::Stopping;
                Ok(ConfigurationFailureAction::Recycle)
            }
            WorkerState::Leased => {
                slot.configuration_recycle_pending = true;
                Ok(ConfigurationFailureAction::Deferred)
            }
            WorkerState::Stopping | WorkerState::Unavailable => {
                Ok(ConfigurationFailureAction::Deferred)
            }
            _ => Err(PoolError::InvalidState),
        }
    }

    pub(crate) fn worker_memory_healthy(
        &mut self,
        worker: WorkerIdentity,
    ) -> Result<(), PoolError> {
        let slot = self.slot_mut(worker.slot_id())?;

        if slot.status.generation != worker.generation()
            || slot.status.pid != Some(worker.pid().get())
        {
            return Err(PoolError::InvalidWorkerIdentity);
        }

        if slot.memory_recycle_pending.is_none() {
            slot.memory_recycle_streak = 0;
        }

        Ok(())
    }

    /// Starts a roll, or extends the one running: every slot whose generation
    /// started before the returned epoch is stale until replaced. Rolls that
    /// overlap share the smaller `max_unavailable`.
    pub(crate) fn begin_roll(&mut self, max_unavailable: NonZeroU32) -> Result<u64, PoolError> {
        self.roll.epoch = self
            .roll
            .epoch
            .checked_add(1)
            .ok_or(PoolError::GenerationExhausted)?;
        self.roll.max_unavailable = Some(
            self.roll
                .max_unavailable
                .map_or(max_unavailable, |current| current.min(max_unavailable)),
        );

        Ok(self.roll.epoch)
    }

    pub(crate) fn roll_epoch(&self) -> u64 {
        self.roll.epoch
    }

    /// The epoch a worker started now belongs to.
    pub(crate) fn start_epoch(&self) -> u64 {
        self.roll.start_epoch
    }

    /// Records that workers now start in the latest roll's epoch.
    pub(crate) fn roll_prepared(&mut self) {
        self.roll.start_epoch = self.roll.epoch;
    }

    /// Whether a worker started in `epoch` or later can run requests.
    pub(crate) fn has_ready_worker_since(&self, epoch: u64) -> bool {
        self.slots.iter().any(|slot| {
            slot.epoch >= epoch
                && matches!(slot.status.state, WorkerState::Idle | WorkerState::Leased)
        })
    }

    /// Whether a roll runs and may replace workers.
    pub(crate) fn is_replacing(&self) -> bool {
        self.roll.max_unavailable.is_some() && self.roll.start_epoch == self.roll.epoch
    }

    /// Starts every stale slot that has no worker: one waiting for its pause
    /// to end, or stopped by its restart policy or memory limit.
    pub(crate) fn roll_starts(&mut self) -> Vec<(u32, ExitAction)> {
        let epoch = self.roll.epoch;

        self.slots
            .iter_mut()
            .filter(|slot| {
                slot.epoch < epoch
                    && matches!(slot.status.state, WorkerState::Waiting | WorkerState::Dead)
            })
            .filter_map(|slot| {
                slot.restarts = 0;
                slot.memory_recycle_streak = 0;
                slot.restart()
                    .ok()
                    .map(|action| (slot.status.slot_id, action))
            })
            .collect()
    }

    /// Stops selecting stale slots and clears every completion mark.
    pub(crate) fn end_roll(&mut self) {
        self.roll.max_unavailable = None;
        for slot in &mut self.slots {
            slot.roll_pending = false;
        }
    }

    /// Takes stale slots out of service while the roll's budget has room:
    /// idle ones first, returned to be stopped now, then leased ones, marked
    /// to stop when their request completes.
    pub(crate) fn roll_stops(&mut self) -> Vec<WorkerIdentity> {
        let Some(limit) = self.roll_limit() else {
            return Vec::new();
        };
        let mut out_of_service = self.out_of_service(None);
        let epoch = self.roll.epoch;
        let mut stops = Vec::new();

        for state in [WorkerState::Idle, WorkerState::Leased] {
            for slot in &mut self.slots {
                if out_of_service >= limit {
                    return stops;
                }
                if slot.status.state != state || slot.epoch >= epoch || slot.roll_pending {
                    continue;
                }
                let Some(pid) = slot.status.pid.and_then(NonZeroU32::new) else {
                    continue;
                };
                if state == WorkerState::Idle {
                    slot.status.state = WorkerState::Stopping;
                    stops.push(WorkerIdentity::new(
                        slot.status.slot_id,
                        slot.status.generation,
                        pid,
                    ));
                } else {
                    slot.roll_pending = true;
                }
                out_of_service += 1;
            }
        }

        stops
    }

    /// Returns how the roll left the pool once every slot serves a generation
    /// of the current epoch or is dead.
    pub(crate) fn roll_progress(&self) -> Option<RollTally> {
        let mut tally = RollTally::default();

        for slot in &self.slots {
            match slot.status.state {
                WorkerState::Dead if slot.retired => tally.retired += 1,
                WorkerState::Dead => tally.stopped_by_policy += 1,
                WorkerState::Idle | WorkerState::Leased
                    if slot.epoch >= self.roll.epoch && !slot.roll_pending =>
                {
                    tally.replaced += 1;
                }
                _ => return None,
            }
        }

        Some(tally)
    }

    /// How many slots a roll may hold out of service: its budget, less one
    /// while two or more slots can serve, so one worker always answers.
    fn roll_limit(&self) -> Option<usize> {
        let budget = self.roll.max_unavailable?.get() as usize;
        let serving = self
            .slots
            .iter()
            .filter(|slot| slot.is_serviceable())
            .count();

        Some(budget.min(serving.saturating_sub(1).max(1)))
    }

    fn out_of_service(&self, besides: Option<u32>) -> usize {
        self.slots
            .iter()
            .filter(|slot| Some(slot.status.slot_id) != besides)
            .filter(|slot| {
                slot.roll_pending
                    || matches!(
                        slot.status.state,
                        WorkerState::Starting | WorkerState::Stopping
                    )
            })
            .count()
    }

    fn roll_has_room_besides(&self, slot_id: u32) -> bool {
        self.roll_limit()
            .is_some_and(|limit| self.out_of_service(Some(slot_id)) < limit)
    }

    /// Advances soft and hard shutdown deadlines.
    pub fn advance_shutdown(&mut self, elapsed: Duration) -> ShutdownSnapshot {
        let unfinished = self.queue.len()
            + self
                .slots
                .iter()
                .filter(|slot| slot.active_request.is_some())
                .count()
            + self
                .slots
                .iter()
                .filter(|slot| slot.status.pid.is_some())
                .count();
        let snapshot = self.control.advance(elapsed, unfinished);

        if matches!(
            snapshot.phase,
            ShutdownPhase::Canceling | ShutdownPhase::Forced
        ) {
            for slot in &mut self.slots {
                if slot.active_request.is_some() {
                    slot.status.state = WorkerState::Stopping;
                }
            }
        }

        snapshot
    }

    /// Marks all workers stopped and returns jobs that could not be drained.
    pub fn finish_shutdown(&mut self) -> (ShutdownSnapshot, Vec<Job<T>>) {
        let abandoned = self.queue.drain(..).collect();

        for slot in &mut self.slots {
            slot.status.pid = None;
            slot.status.prespawned = 0;
            slot.status.state = WorkerState::Dead;
            slot.active_request = None;
        }

        (self.control.mark_stopped(), abandoned)
    }

    /// Iterates current fixed-slot status in slot order.
    pub fn status(&self) -> impl ExactSizeIterator<Item = &WorkerStatus> {
        self.slots.iter().map(|slot| &slot.status)
    }

    /// Returns the current number of admitted, unleased jobs.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// The oldest admitted job, which the next lease takes.
    pub(crate) fn queued_front(&self) -> Option<&Job<T>> {
        self.queue.front()
    }

    /// Counts a sampled request that ran on an untraced worker.
    pub(crate) fn count_trace_demoted(&mut self) {
        self.trace_demoted = self.trace_demoted.saturating_add(1);
    }

    /// Sampled requests that ran on an untraced worker.
    pub(crate) fn trace_demoted(&self) -> u64 {
        self.trace_demoted
    }

    pub(crate) fn idle_slots(&self) -> impl Iterator<Item = u32> + '_ {
        self.slots.iter().filter_map(|slot| {
            matches!(slot.status.state, WorkerState::Idle | WorkerState::Draining)
                .then_some(slot.status.slot_id)
        })
    }

    pub(crate) fn has_active_leases(&self) -> bool {
        self.slots.iter().any(|slot| slot.active_request.is_some())
    }

    pub(crate) fn has_owned_workers(&self) -> bool {
        self.slots.iter().any(|slot| {
            slot.status.pid.is_some()
                || matches!(
                    slot.status.state,
                    WorkerState::Starting | WorkerState::Unavailable
                )
        })
    }

    pub(crate) fn has_serviceable_workers(&self) -> bool {
        self.slots.iter().any(WorkerSlot::is_serviceable)
    }

    pub(crate) fn unavailable_workers(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| {
                matches!(
                    slot.status.state,
                    WorkerState::Dead | WorkerState::Unavailable | WorkerState::Waiting
                )
            })
            .count()
    }

    pub(crate) fn remove_queued_if(
        &mut self,
        mut predicate: impl FnMut(&Job<T>) -> bool,
    ) -> Vec<Job<T>> {
        let mut removed = Vec::new();
        let count = self.queue.len();

        for _ in 0..count {
            let Some(job) = self.queue.pop_front() else {
                break;
            };
            if predicate(&job) {
                removed.push(job);
            } else {
                self.queue.push_back(job);
            }
        }

        removed
    }

    pub(crate) fn queued_jobs(&self) -> impl Iterator<Item = &Job<T>> {
        self.queue.iter()
    }

    pub(crate) fn abandon_queued(&mut self) -> Vec<Job<T>> {
        self.queue.drain(..).collect()
    }

    /// Returns the current shutdown control state.
    pub fn shutdown_snapshot(&self) -> ShutdownSnapshot {
        self.control.snapshot()
    }

    fn slot(&self, slot_id: u32) -> Result<&WorkerSlot, PoolError> {
        self.slots
            .get(slot_id as usize)
            .ok_or(PoolError::UnknownSlot)
    }

    fn slot_mut(&mut self, slot_id: u32) -> Result<&mut WorkerSlot, PoolError> {
        self.slots
            .get_mut(slot_id as usize)
            .ok_or(PoolError::UnknownSlot)
    }
}

fn ensure_lease(
    slot: &WorkerSlot,
    worker: WorkerIdentity,
    request_id: u64,
) -> Result<(), PoolError> {
    if slot.status.generation != worker.generation() || slot.status.pid != Some(worker.pid().get())
    {
        return Err(PoolError::InvalidWorkerIdentity);
    }

    if slot.status.state != WorkerState::Leased || slot.active_request != Some(request_id) {
        return Err(PoolError::InvalidRequest);
    }

    Ok(())
}

/// Like [`ensure_lease`], but also accepts a lease that a canceling or
/// forced shutdown marked `Stopping` while its request was still running.
fn ensure_owned_lease(
    slot: &WorkerSlot,
    worker: WorkerIdentity,
    request_id: u64,
) -> Result<(), PoolError> {
    if slot.status.state == WorkerState::Stopping && slot.active_request == Some(request_id) {
        if slot.status.generation != worker.generation()
            || slot.status.pid != Some(worker.pid().get())
        {
            return Err(PoolError::InvalidWorkerIdentity);
        }
        return Ok(());
    }

    ensure_lease(slot, worker, request_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::{NonZeroU32, NonZeroU64};
    use std::time::Instant;

    use crate::config::{PoolConfigBuilder, WorkerCount};

    fn config_builder(max_requests: u32) -> PoolConfigBuilder {
        PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(1).expect("one")))
            .queue(NonZeroU32::new(1).expect("one"))
            .max_requests(NonZeroU32::new(max_requests).expect("nonzero"))
            .request_timeout(Duration::from_secs(1))
            .startup_timeout(Duration::from_secs(2))
            .shutdown_grace(Duration::from_secs(1))
            .restart(RestartPolicy::OnCrash)
    }

    fn config(max_requests: u32) -> PoolConfig {
        config_builder(max_requests).build().expect("pool config")
    }

    fn ready(pool: &mut WorkerPool<&'static str>) -> WorkerIdentity {
        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(42).expect("pid"));

        pool.mark_ready(identity).expect("ready");

        identity
    }

    #[test]
    fn reserved_admission_tracks_serviceable_worker_capacity() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.admit_reserved(Job {
            request_id: 1,
            payload: "active",
        })
        .expect("active reservation");
        pool.lease_next(0).expect("lease").expect("active job");
        pool.cleanup_pending(identity, 1).expect("cleanup pending");
        pool.stop_failed(identity).expect("unavailable worker");

        pool.admit_reserved(Job {
            request_id: 2,
            payload: "queued",
        })
        .expect("configured queue slot");
        assert_eq!(
            pool.admit_reserved(Job {
                request_id: 3,
                payload: "excess",
            }),
            Err(AdmissionError::QueueFull)
        );
    }

    #[test]
    fn construction_cannot_override_validated_worker_count_policy() {
        let fixed = config(10);
        let auto = PoolConfig::builder(WorkerCount::Auto)
            .queue(NonZeroU32::MIN)
            .max_requests(NonZeroU32::MIN)
            .request_timeout(Duration::from_secs(1))
            .startup_timeout(Duration::from_secs(2))
            .shutdown_grace(Duration::from_secs(1))
            .restart(RestartPolicy::OnCrash)
            .build()
            .expect("auto config");

        assert!(matches!(
            WorkerPool::<()>::from_auto(fixed, || NonZeroU32::MIN),
            Err(PoolBuildError::AutoCountRequired)
        ));
        assert!(matches!(
            WorkerPool::<()>::from_fixed(auto),
            Err(PoolBuildError::FixedCountRequired)
        ));
    }

    #[test]
    fn lease_completion_requires_exact_identity_and_request() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "job",
        })
        .expect("job");
        pool.lease_next(0).expect("lease").expect("job");

        assert_eq!(
            pool.complete(
                WorkerIdentity::new(
                    0,
                    NonZeroU64::new(2).expect("generation"),
                    NonZeroU32::new(42).expect("pid"),
                ),
                7,
            ),
            Err(PoolError::InvalidWorkerIdentity)
        );
        assert_eq!(pool.complete(identity, 8), Err(PoolError::InvalidRequest));
        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Reuse));
    }

    #[test]
    fn max_requests_recycles_the_generation() {
        let mut pool = WorkerPool::from_fixed(config(1)).expect("fixed pool");
        let identity = ready(&mut pool);

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "job",
        })
        .expect("job");
        pool.lease_next(0).expect("lease").expect("job");

        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Recycle));
        assert_eq!(
            pool.worker_exited(identity, WorkerExit::Recycled),
            Ok(ExitAction::Restart {
                generation: NonZeroU64::new(2).expect("generation")
            })
        );
    }

    #[test]
    fn memory_breach_defers_until_request_completion() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.admit_reserved(Job {
            request_id: 7,
            payload: "job",
        })
        .expect("job");
        pool.lease_next(0).expect("lease").expect("job");

        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Deferred)
        );
        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Recycle));
    }

    #[test]
    fn pending_memory_action_precedes_drain_reuse() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.admit_reserved(Job {
            request_id: 7,
            payload: "active",
        })
        .expect("active job");
        pool.lease_next(0).expect("lease").expect("active job");
        pool.admit_reserved(Job {
            request_id: 8,
            payload: "queued",
        })
        .expect("queued job");
        pool.request_shutdown_at(
            ShutdownRequest::graceful().build().expect("shutdown"),
            Instant::now(),
        )
        .expect("shutdown");

        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Deferred)
        );
        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Recycle));
        assert_eq!(
            pool.status().next().expect("slot").state,
            WorkerState::Stopping
        );
        assert_eq!(pool.queued(), 1);
    }

    #[test]
    fn pending_memory_retirement_precedes_drain_reuse() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let mut identity = ready(&mut pool);

        for generation in 1..=2 {
            assert_eq!(
                pool.worker_memory_exceeded(identity),
                Ok(MemoryAction::Recycle)
            );
            let next = match pool
                .worker_exited(identity, WorkerExit::Recycled)
                .expect("recycle exit")
            {
                ExitAction::Restart { generation } => generation,
                other => panic!("{other:?}: recycle should restart"),
            };
            identity = WorkerIdentity::new(0, next, NonZeroU32::new(42 + generation).expect("pid"));
            pool.mark_ready(identity).expect("replacement ready");
        }

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "active",
        })
        .expect("active job");
        pool.lease_next(0).expect("lease").expect("active job");
        pool.admit_reserved(Job {
            request_id: 8,
            payload: "queued",
        })
        .expect("queued job");
        pool.request_shutdown_at(
            ShutdownRequest::graceful().build().expect("shutdown"),
            Instant::now(),
        )
        .expect("shutdown");

        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Deferred)
        );
        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Retire));
        assert_eq!(
            pool.status().next().expect("slot").state,
            WorkerState::Stopping
        );
        assert_eq!(pool.queued(), 1);
    }

    #[test]
    fn repeated_memory_breaches_retire_without_restarting() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let mut identity = ready(&mut pool);

        for generation in 1..=2 {
            assert_eq!(
                pool.worker_memory_exceeded(identity),
                Ok(MemoryAction::Recycle),
                "generation {generation} should recycle"
            );
            let action = pool
                .worker_exited(identity, WorkerExit::Recycled)
                .expect("recycle exit");
            let next = match action {
                ExitAction::Restart { generation } => generation,
                other => panic!("{other:?}: recycle should restart"),
            };
            identity = WorkerIdentity::new(0, next, NonZeroU32::new(42 + generation).expect("pid"));
            pool.mark_ready(identity).expect("replacement ready");
        }

        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Retire)
        );
        assert_eq!(
            pool.worker_exited(identity, WorkerExit::Retired),
            Ok(ExitAction::Stop)
        );
        assert_eq!(pool.status().next().expect("slot").state, WorkerState::Dead);
    }

    #[test]
    fn stale_memory_observation_cannot_mutate_the_slot() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        let stale = WorkerIdentity::new(
            identity.slot_id(),
            identity.generation(),
            NonZeroU32::new(43).expect("pid"),
        );

        assert_eq!(
            pool.worker_memory_exceeded(stale),
            Err(PoolError::InvalidWorkerIdentity)
        );
        assert_eq!(pool.status().next().expect("slot").state, WorkerState::Idle);
    }

    #[test]
    fn failed_memory_stop_keeps_worker_owned_without_stranding_it() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);

        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Recycle)
        );
        assert_eq!(
            pool.status().next().expect("slot").state,
            WorkerState::Stopping
        );

        pool.stop_failed(identity).expect("record stop failure");

        let status = pool.status().next().expect("slot");
        assert_eq!(status.state, WorkerState::Unavailable);
        assert_eq!(status.pid, Some(identity.pid().get()));
        assert!(pool.has_owned_workers());
    }

    #[test]
    fn healthy_memory_sample_resets_recycle_streak_after_replacement() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let mut identity = ready(&mut pool);

        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Recycle)
        );
        let generation = match pool
            .worker_exited(identity, WorkerExit::Recycled)
            .expect("recycle exit")
        {
            ExitAction::Restart { generation } => generation,
            other => panic!("{other:?}: recycle should restart"),
        };
        identity = WorkerIdentity::new(0, generation, NonZeroU32::new(43).expect("pid"));
        pool.mark_ready(identity).expect("replacement ready");
        pool.worker_memory_healthy(identity)
            .expect("healthy sample");

        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Recycle)
        );
    }

    #[test]
    fn non_memory_exit_resets_the_memory_recycle_streak() {
        let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .queue(NonZeroU32::MIN)
            .max_requests(NonZeroU32::new(10).expect("max requests"))
            .request_timeout(Duration::from_secs(1))
            .startup_timeout(Duration::from_secs(2))
            .shutdown_grace(Duration::from_secs(1))
            .restart(RestartPolicy::Always)
            .build()
            .expect("pool config");
        let mut pool = WorkerPool::from_fixed(config).expect("fixed pool");
        let identity = ready(&mut pool);

        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Recycle)
        );
        let generation = match pool
            .worker_exited(identity, WorkerExit::Clean)
            .expect("clean exit")
        {
            ExitAction::Restart { generation } => generation,
            other => panic!("{other:?}: always restart should replace the worker"),
        };
        let replacement = WorkerIdentity::new(0, generation, NonZeroU32::new(43).expect("pid"));
        pool.mark_ready(replacement).expect("replacement ready");

        assert_eq!(
            pool.worker_memory_exceeded(replacement),
            Ok(MemoryAction::Recycle)
        );
    }

    #[test]
    fn crash_policy_restarts_only_unexpected_exits() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);

        assert_eq!(
            pool.worker_exited(identity, WorkerExit::Crash),
            Ok(ExitAction::Restart {
                generation: NonZeroU64::new(2).expect("generation")
            })
        );
    }

    #[test]
    fn configured_idle_timeout_marks_only_expired_idle_workers() {
        let config = config_builder(10)
            .idle_timeout(Duration::from_secs(5))
            .build()
            .expect("pool config");
        let mut pool = WorkerPool::from_fixed(config).expect("fixed pool");
        let identity = ready(&mut pool);

        assert!(
            !pool
                .recycle_if_idle(identity, Duration::from_secs(4))
                .expect("idle")
        );
        assert!(
            pool.recycle_if_idle(identity, Duration::from_secs(5))
                .expect("expired")
        );
    }

    #[test]
    fn drain_rejects_admission_and_stops_completed_lease() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "job",
        })
        .expect("job");
        pool.lease_next(0).expect("lease").expect("job");
        let request = ShutdownRequest::graceful().build().expect("shutdown");

        pool.request_shutdown_at(request, Instant::now())
            .expect("shutdown");

        assert_eq!(
            pool.admit_reserved(Job {
                request_id: 8,
                payload: "other",
            }),
            Err(AdmissionError::Draining)
        );
        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Stop));
        assert_eq!(
            pool.advance_shutdown(Duration::ZERO).phase,
            ShutdownPhase::Draining,
            "live worker PID keeps the pool draining"
        );
        pool.worker_exited(identity, WorkerExit::Clean)
            .expect("worker stopped");
        assert_eq!(
            pool.advance_shutdown(Duration::ZERO).phase,
            ShutdownPhase::Stopped
        );
    }

    #[test]
    fn a_lease_completing_after_forced_shutdown_marked_it_stopping_releases_its_request() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "job",
        })
        .expect("job");
        pool.lease_next(0).expect("lease").expect("job");
        pool.request_shutdown_at(ShutdownRequest::forced(None), Instant::now())
            .expect("shutdown");
        assert_eq!(
            pool.advance_shutdown(Duration::ZERO).phase,
            ShutdownPhase::Forced
        );

        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Stop));
        assert!(!pool.has_active_leases());
        assert_eq!(
            pool.status().next().expect("slot").state,
            WorkerState::Stopping
        );
        assert_eq!(
            pool.complete(identity, 7),
            Err(PoolError::InvalidRequest),
            "a second completion is refused"
        );
    }

    #[test]
    fn cleanup_after_forced_shutdown_marked_a_lease_stopping_releases_its_request() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "job",
        })
        .expect("job");
        pool.lease_next(0).expect("lease").expect("job");
        pool.request_shutdown_at(ShutdownRequest::forced(None), Instant::now())
            .expect("shutdown");
        pool.advance_shutdown(Duration::ZERO);

        assert_eq!(pool.cleanup_pending(identity, 7), Ok(()));
        assert!(!pool.has_active_leases());
    }

    #[test]
    fn drain_finishes_jobs_admitted_before_shutdown() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "active",
        })
        .expect("active job");
        pool.lease_next(0).expect("lease").expect("active job");
        pool.admit_reserved(Job {
            request_id: 8,
            payload: "queued",
        })
        .expect("queued job");
        let request = ShutdownRequest::graceful().build().expect("shutdown");

        pool.request_shutdown_at(request, Instant::now())
            .expect("shutdown");

        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Reuse));
        assert_eq!(
            pool.lease_next(0)
                .expect("lease")
                .expect("queued job")
                .job
                .request_id,
            8
        );
        assert_eq!(pool.complete(identity, 8), Ok(CompletionAction::Stop));
        pool.worker_exited(identity, WorkerExit::Clean)
            .expect("worker stopped");
        assert_eq!(
            pool.advance_shutdown(Duration::ZERO).phase,
            ShutdownPhase::Stopped
        );
    }

    #[test]
    fn drain_restarts_crashed_worker_when_admitted_jobs_remain() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "queued",
        })
        .expect("queued job");
        let request = ShutdownRequest::graceful().build().expect("shutdown");

        pool.request_shutdown_at(request, Instant::now())
            .expect("shutdown");

        assert_eq!(
            pool.worker_exited(identity, WorkerExit::Crash),
            Ok(ExitAction::Restart {
                generation: NonZeroU64::new(2).expect("generation")
            })
        );
    }

    #[test]
    fn forced_stop_returns_jobs_that_could_not_be_drained() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");

        pool.admit_reserved(Job {
            request_id: 7,
            payload: "queued",
        })
        .expect("queued job");
        pool.request_shutdown_at(ShutdownRequest::forced(None), Instant::now())
            .expect("forced shutdown");

        let (snapshot, abandoned) = pool.finish_shutdown();

        assert_eq!(snapshot.phase, ShutdownPhase::Stopped);
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].request_id, 7);
    }

    #[test]
    fn failed_spawn_remains_owned_until_confirmed_reap() {
        let mut pool = WorkerPool::<()>::from_fixed(never_restart_config()).expect("fixed pool");
        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);

        pool.retain_failed_start(0, NonZeroU64::MIN, Some(identity))
            .expect("retained failed spawn");
        assert!(pool.has_owned_workers());
        assert_eq!(
            pool.status().next().expect("slot").state,
            WorkerState::Unavailable
        );

        pool.failed_spawn_reaped(0, NonZeroU64::MIN)
            .expect("confirmed reap");
        assert!(!pool.has_owned_workers());
        assert_eq!(pool.status().next().expect("slot").state, WorkerState::Dead);
    }

    #[test]
    fn failed_spawn_without_pid_is_unavailable_until_confirmed_reap() {
        let mut pool = WorkerPool::<()>::from_fixed(never_restart_config()).expect("fixed pool");

        pool.retain_failed_start(0, NonZeroU64::MIN, None)
            .expect("retained failed spawn without pid");
        let status = pool.status().next().expect("slot");
        assert_eq!(status.state, WorkerState::Unavailable);
        assert_eq!(status.pid, None);
        assert!(pool.has_owned_workers());

        pool.failed_spawn_reaped(0, NonZeroU64::MIN)
            .expect("confirmed reap");
        assert_eq!(pool.status().next().expect("slot").state, WorkerState::Dead);
        assert!(!pool.has_owned_workers());
    }

    fn never_restart_config() -> PoolConfig {
        PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .queue(NonZeroU32::MIN)
            .max_requests(NonZeroU32::new(10).expect("max requests"))
            .request_timeout(Duration::from_secs(1))
            .startup_timeout(Duration::from_secs(2))
            .shutdown_grace(Duration::from_secs(1))
            .restart(RestartPolicy::Never)
            .build()
            .expect("pool config")
    }

    fn lease(pool: &mut WorkerPool<&'static str>, request_id: u64) {
        pool.admit_reserved(Job {
            request_id,
            payload: "job",
        })
        .expect("job");
        pool.lease_next(0).expect("lease").expect("job");
    }

    #[test]
    fn a_host_recycle_mark_is_consumed_at_completion_and_restarts_under_never() {
        let mut pool = WorkerPool::from_fixed(never_restart_config()).expect("fixed pool");
        let identity = ready(&mut pool);
        lease(&mut pool, 7);

        pool.recycle_after_request(identity, 7)
            .expect("recycle mark");

        assert_eq!(
            pool.status().next().expect("slot").state,
            WorkerState::Leased,
            "the mark stops nothing while the request runs"
        );
        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Recycle));
        assert_eq!(
            pool.status().next().expect("slot").state,
            WorkerState::Stopping
        );
        assert_eq!(
            pool.worker_exited(identity, WorkerExit::Recycled),
            Ok(ExitAction::Restart {
                generation: NonZeroU64::new(2).expect("generation")
            }),
            "a recycle restarts even when the restart policy is never"
        );
    }

    #[test]
    fn a_host_recycle_mark_requires_the_exact_leased_worker_and_request() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        let stale = WorkerIdentity::new(0, NonZeroU64::new(2).expect("generation"), identity.pid());

        assert_eq!(
            pool.recycle_after_request(identity, 7),
            Err(PoolError::InvalidRequest),
            "an idle worker holds no lease"
        );

        lease(&mut pool, 7);

        assert_eq!(
            pool.recycle_after_request(stale, 7),
            Err(PoolError::InvalidWorkerIdentity)
        );
        assert_eq!(
            pool.recycle_after_request(identity, 8),
            Err(PoolError::InvalidRequest)
        );
        assert_eq!(
            pool.recycle_after_request(
                WorkerIdentity::new(5, identity.generation(), identity.pid()),
                7
            ),
            Err(PoolError::UnknownSlot)
        );
        assert_eq!(
            pool.complete(identity, 7),
            Ok(CompletionAction::Reuse),
            "a refused mark leaves no flag behind"
        );
    }

    #[test]
    fn a_host_recycle_mark_does_not_survive_the_worker_it_named() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        lease(&mut pool, 7);
        pool.recycle_after_request(identity, 7)
            .expect("recycle mark");

        let ExitAction::Restart { generation } = pool
            .worker_exited(identity, WorkerExit::Crash)
            .expect("crash exit")
        else {
            panic!("on-crash policy restarts a crash");
        };
        let replacement = WorkerIdentity::new(0, generation, NonZeroU32::new(43).expect("pid"));

        pool.mark_ready(replacement).expect("replacement ready");
        lease(&mut pool, 8);

        assert_eq!(pool.complete(replacement, 8), Ok(CompletionAction::Reuse));
    }

    #[test]
    fn a_host_recycle_mark_under_drain_completes_and_leaves_the_slot_dead() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        lease(&mut pool, 7);
        pool.recycle_after_request(identity, 7)
            .expect("recycle mark");
        pool.request_shutdown_at(
            ShutdownRequest::graceful().build().expect("shutdown"),
            Instant::now(),
        )
        .expect("shutdown");

        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Recycle));
        assert_eq!(
            pool.worker_exited(identity, WorkerExit::Recycled),
            Ok(ExitAction::Stop),
            "a drain with no queued work has nothing to restart for"
        );
        assert_eq!(pool.status().next().expect("slot").state, WorkerState::Dead);
    }

    #[test]
    fn a_pending_memory_retirement_beats_the_host_recycle_mark() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let mut identity = ready(&mut pool);

        for generation in 1..=2 {
            assert_eq!(
                pool.worker_memory_exceeded(identity),
                Ok(MemoryAction::Recycle)
            );
            let ExitAction::Restart { generation: next } = pool
                .worker_exited(identity, WorkerExit::Recycled)
                .expect("recycle exit")
            else {
                panic!("recycle should restart");
            };
            identity = WorkerIdentity::new(0, next, NonZeroU32::new(42 + generation).expect("pid"));
            pool.mark_ready(identity).expect("replacement ready");
        }

        lease(&mut pool, 7);
        assert_eq!(
            pool.worker_memory_exceeded(identity),
            Ok(MemoryAction::Deferred)
        );
        pool.recycle_after_request(identity, 7)
            .expect("recycle mark");

        assert_eq!(pool.complete(identity, 7), Ok(CompletionAction::Retire));
    }

    /// Fails the start of `generation` and returns the action.
    fn fail_start(pool: &mut WorkerPool<&'static str>, generation: u64) -> ExitAction {
        pool.start_failed(0, NonZeroU64::new(generation).expect("generation"))
            .expect("failed start")
    }

    fn restart(generation: u64) -> ExitAction {
        ExitAction::Restart {
            generation: NonZeroU64::new(generation).expect("generation"),
        }
    }

    fn retry(generation: u64, after: Duration) -> ExitAction {
        ExitAction::Retry {
            generation: NonZeroU64::new(generation).expect("generation"),
            after,
        }
    }

    #[test]
    fn failed_starts_double_the_pause_up_to_ten_seconds() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        assert_eq!(
            pool.worker_exited(identity, WorkerExit::Crash),
            Ok(restart(2))
        );

        for (generation, pause) in
            (2..).zip([100, 200, 400, 800, 1_600, 3_200, 6_400, 10_000, 10_000])
        {
            assert_eq!(
                fail_start(&mut pool, generation),
                retry(generation + 1, Duration::from_millis(pause))
            );
            assert_eq!(state(&pool, 0), WorkerState::Waiting);
            pool.start_waiting(0).expect("start after the pause");
            assert_eq!(state(&pool, 0), WorkerState::Starting);
        }
    }

    #[test]
    fn a_completed_request_ends_the_pauses() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.worker_exited(identity, WorkerExit::Crash)
            .expect("crash");
        for generation in 2..5 {
            fail_start(&mut pool, generation);
            pool.start_waiting(0).expect("start after the pause");
        }
        let replacement = WorkerIdentity::new(
            0,
            NonZeroU64::new(5).expect("generation"),
            NonZeroU32::new(43).expect("pid"),
        );
        pool.mark_ready(replacement).expect("replacement ready");
        lease(&mut pool, 7);
        pool.complete(replacement, 7).expect("completed request");

        assert_eq!(
            pool.worker_exited(replacement, WorkerExit::Crash),
            Ok(restart(6))
        );
        assert_eq!(
            fail_start(&mut pool, 6),
            retry(7, Duration::from_millis(100))
        );
    }

    #[test]
    fn a_worker_that_crashes_before_completing_a_request_pauses_like_a_failed_start() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.worker_exited(identity, WorkerExit::Crash)
            .expect("crash");
        let replacement = WorkerIdentity::new(
            0,
            NonZeroU64::new(2).expect("generation"),
            NonZeroU32::new(43).expect("pid"),
        );
        pool.mark_ready(replacement).expect("replacement ready");
        lease(&mut pool, 7);

        assert_eq!(
            pool.worker_exited(replacement, WorkerExit::Crash),
            Ok(retry(3, Duration::from_millis(100)))
        );
    }

    #[test]
    fn a_waiting_slot_neither_serves_nor_owns_a_process() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.worker_exited(identity, WorkerExit::Crash)
            .expect("crash");
        assert!(
            pool.has_serviceable_workers(),
            "requests wait for a crashed worker's first replacement"
        );

        fail_start(&mut pool, 2);

        assert!(!pool.has_serviceable_workers());
        assert!(!pool.has_owned_workers());
        assert_eq!(pool.unavailable_workers(), 1);

        pool.start_waiting(0).expect("start after the pause");

        assert!(
            !pool.has_serviceable_workers(),
            "no request waits for a start that follows a failed one"
        );
        assert!(pool.has_owned_workers());
    }

    #[test]
    fn a_shutdown_starts_no_waiting_slot() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.worker_exited(identity, WorkerExit::Crash)
            .expect("crash");
        fail_start(&mut pool, 2);

        pool.request_shutdown_at(
            ShutdownRequest::graceful().build().expect("shutdown"),
            Instant::now(),
        )
        .expect("shutdown");

        assert_eq!(state(&pool, 0), WorkerState::Dead);
        assert_eq!(pool.start_waiting(0), Err(PoolError::InvalidState));
    }

    #[test]
    fn a_drain_starts_no_worker_that_needs_a_pause() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.admit_reserved(Job {
            request_id: 7,
            payload: "queued",
        })
        .expect("queued job");
        pool.request_shutdown_at(
            ShutdownRequest::graceful().build().expect("shutdown"),
            Instant::now(),
        )
        .expect("shutdown");
        assert_eq!(
            pool.worker_exited(identity, WorkerExit::Crash),
            Ok(restart(2))
        );
        assert!(pool.has_serviceable_workers());

        assert_eq!(fail_start(&mut pool, 2), ExitAction::Stop);

        assert_eq!(state(&pool, 0), WorkerState::Dead);
        assert!(!pool.has_serviceable_workers());
    }

    #[test]
    fn a_failed_start_stays_dead_when_the_policy_never_restarts() {
        let config = config_builder(10)
            .restart(RestartPolicy::Never)
            .build()
            .expect("pool config");
        let mut pool = WorkerPool::<&'static str>::from_fixed(config).expect("fixed pool");

        assert_eq!(fail_start(&mut pool, 1), ExitAction::Stop);
        assert_eq!(state(&pool, 0), WorkerState::Dead);
    }

    #[test]
    fn a_failed_start_pauses_once_its_process_is_reaped() {
        let mut pool = WorkerPool::from_fixed(config(10)).expect("fixed pool");
        let identity = ready(&mut pool);
        pool.worker_exited(identity, WorkerExit::Crash)
            .expect("crash");
        let generation = NonZeroU64::new(2).expect("generation");

        pool.retain_failed_start(0, generation, None)
            .expect("retained failed start");
        assert_eq!(state(&pool, 0), WorkerState::Unavailable);
        assert_eq!(
            pool.failed_spawn_reaped(0, generation),
            Ok(retry(3, Duration::from_millis(100)))
        );
    }

    fn roll_pool(
        workers: u32,
        restart: RestartPolicy,
    ) -> (WorkerPool<&'static str>, Vec<WorkerIdentity>) {
        let config = PoolConfig::builder(WorkerCount::Fixed(
            NonZeroU32::new(workers).expect("workers"),
        ))
        .queue(NonZeroU32::new(16).expect("queue"))
        .max_requests(NonZeroU32::new(100).expect("max requests"))
        .request_timeout(Duration::from_secs(1))
        .startup_timeout(Duration::from_secs(2))
        .shutdown_grace(Duration::from_secs(1))
        .restart(restart)
        .build()
        .expect("pool config");
        let mut pool = WorkerPool::from_fixed(config).expect("fixed pool");
        let workers = (0..workers)
            .map(|slot_id| {
                let pid = NonZeroU32::new(100 + slot_id).expect("pid");
                let identity = WorkerIdentity::new(slot_id, NonZeroU64::MIN, pid);
                pool.mark_ready(identity).expect("ready");
                identity
            })
            .collect();

        (pool, workers)
    }

    fn lease_slot(pool: &mut WorkerPool<&'static str>, slot_id: u32, request_id: u64) {
        pool.admit_reserved(Job {
            request_id,
            payload: "job",
        })
        .expect("job");
        pool.lease_next(slot_id).expect("lease").expect("job");
    }

    /// Exits `worker` for recycling and readies its replacement, forked or
    /// executed in `epoch`.
    fn replace(
        pool: &mut WorkerPool<&'static str>,
        worker: WorkerIdentity,
        epoch: u64,
    ) -> WorkerIdentity {
        let ExitAction::Restart { generation } = pool
            .worker_exited(worker, WorkerExit::Recycled)
            .expect("recycle exit")
        else {
            panic!("a recycle restarts");
        };
        let pid = NonZeroU32::new(worker.pid().get() + 1_000).expect("pid");
        let replacement = WorkerIdentity::new(worker.slot_id(), generation, pid);
        pool.mark_ready_from(replacement, epoch)
            .expect("replacement ready");

        replacement
    }

    fn state(pool: &WorkerPool<&'static str>, slot_id: u32) -> WorkerState {
        pool.status()
            .find(|status| status.slot_id == slot_id)
            .expect("slot")
            .state
    }

    #[test]
    fn a_roll_replaces_idle_workers_one_at_a_time() {
        let (mut pool, workers) = roll_pool(3, RestartPolicy::OnCrash);
        let epoch = pool.begin_roll(NonZeroU32::MIN).expect("roll");

        assert_eq!(pool.roll_stops(), vec![workers[0]]);
        assert!(
            pool.roll_stops().is_empty(),
            "the stopping worker fills the budget"
        );
        assert_eq!(
            pool.worker_exited(workers[0], WorkerExit::Recycled),
            Ok(ExitAction::Restart {
                generation: NonZeroU64::new(2).expect("generation")
            })
        );
        assert!(
            pool.roll_stops().is_empty(),
            "the starting replacement fills the budget"
        );

        let replacement = WorkerIdentity::new(
            0,
            NonZeroU64::new(2).expect("generation"),
            NonZeroU32::new(1_100).expect("pid"),
        );
        pool.mark_ready_from(replacement, epoch)
            .expect("replacement ready");
        assert_eq!(pool.roll_stops(), vec![workers[1]]);
        replace(&mut pool, workers[1], epoch);
        assert_eq!(pool.roll_progress(), None);
        assert_eq!(pool.roll_stops(), vec![workers[2]]);
        replace(&mut pool, workers[2], epoch);

        assert_eq!(
            pool.roll_progress(),
            Some(RollTally {
                replaced: 3,
                retired: 0,
                stopped_by_policy: 0,
            })
        );
    }

    #[test]
    fn a_leased_stale_worker_is_replaced_after_its_request() {
        let (mut pool, workers) = roll_pool(1, RestartPolicy::OnCrash);
        lease_slot(&mut pool, 0, 7);
        pool.begin_roll(NonZeroU32::MIN).expect("roll");

        assert!(
            pool.roll_stops().is_empty(),
            "a leased worker is marked, not stopped"
        );
        assert_eq!(state(&pool, 0), WorkerState::Leased);
        assert_eq!(pool.complete(workers[0], 7), Ok(CompletionAction::Recycle));
        assert_eq!(state(&pool, 0), WorkerState::Stopping);
    }

    #[test]
    fn stale_requests_ending_together_take_out_no_more_than_the_budget() {
        let (mut pool, workers) = roll_pool(4, RestartPolicy::OnCrash);
        for slot_id in 0..4 {
            lease_slot(&mut pool, slot_id, 10 + u64::from(slot_id));
        }
        pool.begin_roll(NonZeroU32::new(4).expect("budget"))
            .expect("roll");
        assert!(pool.roll_stops().is_empty());
        pool.begin_roll(NonZeroU32::MIN).expect("narrower roll");

        let recycled = workers
            .iter()
            .zip(10..)
            .map(|(worker, request_id)| pool.complete(*worker, request_id))
            .filter(|action| *action == Ok(CompletionAction::Recycle))
            .count();

        assert_eq!(recycled, 1, "three marked requests end, one worker stops");
        assert_eq!(
            pool.roll_stops(),
            Vec::<WorkerIdentity>::new(),
            "the stopping worker still fills the budget"
        );
    }

    #[test]
    fn a_second_roll_marks_slots_the_first_replaced() {
        let (mut pool, workers) = roll_pool(2, RestartPolicy::OnCrash);
        let first = pool.begin_roll(NonZeroU32::MIN).expect("roll");
        assert_eq!(pool.roll_stops(), vec![workers[0]]);
        let replacement = replace(&mut pool, workers[0], first);

        let second = pool.begin_roll(NonZeroU32::MIN).expect("second roll");

        assert!(second > first);
        assert_eq!(pool.roll_stops(), vec![replacement]);
    }

    #[test]
    fn a_worker_forked_from_the_previous_template_is_not_a_replacement() {
        let (mut pool, workers) = roll_pool(1, RestartPolicy::OnCrash);
        let previous = pool.roll_epoch();
        let epoch = pool.begin_roll(NonZeroU32::MIN).expect("roll");
        assert_eq!(pool.roll_stops(), vec![workers[0]]);

        let late = replace(&mut pool, workers[0], previous);

        assert_eq!(pool.roll_progress(), None);
        assert_eq!(pool.roll_stops(), vec![late]);
        replace(&mut pool, late, epoch);
        assert_eq!(pool.roll_progress().map(|tally| tally.replaced), Some(1));
    }

    #[test]
    fn a_roll_starts_stopped_workers_before_it_stops_others() {
        let (mut pool, workers) = roll_pool(3, RestartPolicy::Never);
        for (worker, exit) in [
            (workers[1], WorkerExit::Crash),
            (workers[2], WorkerExit::Retired),
        ] {
            assert_eq!(pool.worker_exited(worker, exit), Ok(ExitAction::Stop));
        }
        let epoch = pool.begin_roll(NonZeroU32::MIN).expect("roll");

        let starts = pool.roll_starts();

        assert_eq!(starts, vec![(1, restart(2)), (2, restart(2))]);
        assert!(pool.roll_starts().is_empty(), "each slot starts once");
        assert!(pool.roll_stops().is_empty(), "two slots are out of service");
        for worker in &workers[1..] {
            let pid = NonZeroU32::new(worker.pid().get() + 1_000).expect("pid");
            let generation = NonZeroU64::new(2).expect("generation");
            pool.mark_ready_from(
                WorkerIdentity::new(worker.slot_id(), generation, pid),
                epoch,
            )
            .expect("ready");
        }
        assert_eq!(pool.roll_stops(), vec![workers[0]]);
    }

    #[test]
    fn a_worker_that_stops_again_during_a_roll_completes_it() {
        let (mut pool, workers) = roll_pool(2, RestartPolicy::Never);
        let epoch = pool
            .begin_roll(NonZeroU32::new(2).expect("budget"))
            .expect("roll");
        let replacements = workers
            .iter()
            .map(|worker| replace(&mut pool, *worker, epoch))
            .collect::<Vec<_>>();
        for (worker, exit) in [
            (replacements[0], WorkerExit::Crash),
            (replacements[1], WorkerExit::Retired),
        ] {
            assert_eq!(pool.worker_exited(worker, exit), Ok(ExitAction::Stop));
        }

        assert!(pool.roll_starts().is_empty());
        assert_eq!(
            pool.roll_progress(),
            Some(RollTally {
                replaced: 0,
                retired: 1,
                stopped_by_policy: 1,
            })
        );
    }

    #[test]
    fn a_whole_pool_roll_keeps_one_worker_serving_until_a_replacement_is_ready() {
        let (mut pool, workers) = roll_pool(3, RestartPolicy::OnCrash);
        let epoch = pool
            .begin_roll(NonZeroU32::new(3).expect("budget"))
            .expect("roll");

        assert_eq!(pool.roll_stops(), workers[..2].to_vec());
        replace(&mut pool, workers[0], epoch);
        assert_eq!(pool.roll_stops(), vec![workers[2]]);
    }

    #[test]
    fn an_ended_roll_leaves_no_mark_behind() {
        let (mut pool, workers) = roll_pool(1, RestartPolicy::OnCrash);
        lease_slot(&mut pool, 0, 7);
        pool.begin_roll(NonZeroU32::MIN).expect("roll");
        assert!(pool.roll_stops().is_empty());

        pool.end_roll();

        assert_eq!(pool.complete(workers[0], 7), Ok(CompletionAction::Reuse));
        assert!(pool.roll_stops().is_empty());
    }
}
