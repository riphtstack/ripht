use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::num::{NonZeroU32, NonZeroU64};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::pool::FailedSpawnOwnership;
use crate::protocol::{WorkerIdentity, WorkerResponseFrame};
use crate::runtime::{ChildWorker, FailedSpawnChild, RuntimeError, WorkerCommand};
use crate::{
    CompletionAction, ControlSnapshot, ExitAction, Job, Lease, PoolConfig, ServePlan, ServeRequest,
    ServeResolver, ShutdownPhase, ShutdownRequest, WorkerCount, WorkerExit, WorkerPool,
    WorkerState, WorkerStatus,
};

/// Application seam for projecting one dynamic request and its response frames.
pub trait RuntimeAdapter<Request>: Sized {
    /// Serializable payload delivered to an application worker.
    type Payload: Serialize;
    /// Host-defined response produced after the complete frame sequence.
    type Response;

    /// Projects a host request into the worker protocol payload.
    fn project(&mut self, request: Request) -> Result<Self::Payload, RuntimeError>;

    /// Consumes one identity- and sequence-validated response frame.
    fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError>;

    /// Finishes response projection after `RequestDone`.
    fn finish(self) -> Result<Self::Response, RuntimeError>;
}

/// Immutable host, queue, and exact-worker status.
#[derive(Clone, Debug)]
pub struct HostStatus {
    /// Current shutdown control state.
    pub control: ControlSnapshot,
    /// Fixed worker slots in slot order.
    pub workers: Vec<WorkerStatus>,
    /// Number of admitted requests awaiting a lease.
    pub queued: usize,
}

/// Completed shutdown state and requests not dispatched before termination.
#[derive(Clone, Debug)]
pub struct ShutdownOutcome {
    /// Final stopped control state.
    pub snapshot: ControlSnapshot,
    /// Request identifiers abandoned by forced or deadline-driven termination.
    pub abandoned_request_ids: Vec<u64>,
}

/// Concurrent owner of request resolution, bounded admission, and worker actors.
///
/// Dropping the final handle requests best-effort forced cleanup on the active
/// Tokio runtime. Call [`Self::shutdown`] when confirmed process reaping matters.
pub struct HostRuntime<I, P> {
    resolver: ServeResolver,
    admission: mpsc::UnboundedSender<AdmissionCommand<P>>,
    control: mpsc::Sender<ControlCommand>,
    status: watch::Receiver<HostStatus>,
    capacity: Arc<AdmissionCapacity>,
    request_timeout: Duration,
    _init: Arc<I>,
}

pub(crate) struct AdmissionReservation {
    permit: AdmissionPermit,
    deadline: tokio::time::Instant,
}

impl AdmissionReservation {
    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }
}

struct AdmissionCapacity {
    total: usize,
    limit: AtomicUsize,
    used: AtomicUsize,
}

impl AdmissionCapacity {
    fn new(total: usize) -> Arc<Self> {
        Arc::new(Self {
            total,
            limit: AtomicUsize::new(total),
            used: AtomicUsize::new(0),
        })
    }

    fn try_acquire(self: &Arc<Self>) -> Result<AdmissionPermit, RuntimeError> {
        loop {
            let used = self.used.load(Ordering::SeqCst);
            if used >= self.limit.load(Ordering::SeqCst) {
                return Err(RuntimeError::Admission(crate::AdmissionError::QueueFull));
            }
            let next = used + 1;
            if self
                .used
                .compare_exchange(used, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                continue;
            }
            if next <= self.limit.load(Ordering::SeqCst) {
                return Ok(AdmissionPermit {
                    capacity: Arc::clone(self),
                });
            }

            self.used.fetch_sub(1, Ordering::SeqCst);
            return Err(RuntimeError::Admission(crate::AdmissionError::QueueFull));
        }
    }

    fn reconcile(&self, unavailable_workers: usize) {
        self.limit.store(
            self.total.saturating_sub(unavailable_workers),
            Ordering::SeqCst,
        );
    }
}

struct AdmissionPermit {
    capacity: Arc<AdmissionCapacity>,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        let previous = self.capacity.used.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(previous > 0, "admission permit count underflow");
    }
}

/// Shared concurrent host handle used by Axum state.
pub type SharedHostRuntime<I, P> = Arc<HostRuntime<I, P>>;

impl<I, P> HostRuntime<I, P>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    /// Starts every configured slot and validates each worker handshake.
    pub async fn start(
        config: PoolConfig,
        commands: Vec<WorkerCommand>,
        init: I,
        resolver: ServeResolver,
    ) -> Result<Self, RuntimeError> {
        let command_count =
            u32::try_from(commands.len()).map_err(|_| RuntimeError::TooManyCommands)?;
        let count = NonZeroU32::new(command_count).ok_or(RuntimeError::MissingCommands)?;
        let pool = match config.workers() {
            WorkerCount::Fixed(expected) if expected == count => {
                WorkerPool::from_fixed(config.clone())?
            }
            WorkerCount::Fixed(expected) => {
                return Err(RuntimeError::WorkerCommandCount {
                    expected: expected.get(),
                    actual: count.get(),
                });
            }
            WorkerCount::Auto => WorkerPool::from_auto(config.clone(), || count)?,
        };
        let commands = commands
            .into_iter()
            .enumerate()
            .map(|(slot, command)| (slot as u32, command))
            .collect::<BTreeMap<_, _>>();
        let init = Arc::new(init);
        let initial_status = host_status(&pool);
        let (status_tx, status) = watch::channel(initial_status);
        let total_capacity = (count.get() as usize)
            .checked_add(config.queue().get() as usize)
            .ok_or(RuntimeError::TooManyCommands)?;
        let capacity = AdmissionCapacity::new(total_capacity);
        let request_timeout = config.request_timeout();
        let (admission, admission_rx) = mpsc::unbounded_channel();
        let (control, control_rx) = mpsc::channel(8);
        let (ready_tx, ready_rx) = oneshot::channel();

        tokio::spawn(run_supervisor(Supervisor {
            config,
            pool,
            commands,
            init: Arc::clone(&init),
            admission_rx,
            control_rx,
            status_tx,
            ready_tx,
            capacity: Arc::clone(&capacity),
        }));
        ready_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;

        Ok(Self {
            resolver,
            admission,
            control,
            status,
            capacity,
            request_timeout,
            _init: init,
        })
    }

    /// Resolves a request without executing PHP or reading a static body.
    pub fn resolve(&self, request: &ServeRequest) -> ServePlan {
        self.resolver.resolve(request)
    }

    /// Projects, admits, dispatches, and completes one dynamic request.
    pub async fn dispatch<Request, Adapter>(
        &self,
        request: Request,
        adapter: Adapter,
    ) -> Result<Adapter::Response, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P> + Send,
    {
        let reservation = self.try_reserve()?;

        self.dispatch_reserved(reservation, request, adapter).await
    }

    pub(crate) fn try_reserve(&self) -> Result<AdmissionReservation, RuntimeError> {
        if !self.status.borrow().control.admits_work() {
            return Err(RuntimeError::Admission(crate::AdmissionError::Draining));
        }
        if self
            .status
            .borrow()
            .workers
            .iter()
            .all(|worker| matches!(worker.state, WorkerState::Dead | WorkerState::Unavailable))
        {
            return Err(RuntimeError::WorkerUnavailable);
        }
        reserve_admission(&self.capacity, self.request_timeout)
    }

    pub(crate) async fn dispatch_reserved<Request, Adapter>(
        &self,
        reservation: AdmissionReservation,
        request: Request,
        mut adapter: Adapter,
    ) -> Result<Adapter::Response, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P> + Send,
    {
        let payload = adapter.project(request)?;
        let (frames_tx, mut frames_rx) = mpsc::channel(1);
        let (completion_tx, completion_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (admitted_tx, admitted_rx) = oneshot::channel();
        let command = AdmissionCommand {
            work: Work {
                payload,
                frames: frames_tx,
                cancel_tx: cancel_tx.clone(),
                cancelled: cancel_rx,
                completion: completion_tx,
                _permit: reservation.permit,
                deadline: reservation.deadline,
            },
            admitted: admitted_tx,
        };

        let mut cancellation = CancellationGuard::new(cancel_tx);
        self.admission
            .send(command)
            .map_err(|_| RuntimeError::SupervisorClosed)?;
        admitted_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;
        while let Some(frame) = frames_rx.recv().await {
            if let Err(operation) = adapter.emit(&frame) {
                cancellation.cancel();
                let cleanup = completion_rx
                    .await
                    .map_err(|_| RuntimeError::SupervisorClosed);

                return match cleanup {
                    Ok(Ok(())) => Err(operation),
                    Ok(Err(cleanup)) | Err(cleanup) => Err(RuntimeError::Cleanup {
                        operation: Box::new(operation),
                        cleanup: Box::new(cleanup),
                    }),
                };
            }
        }

        completion_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;
        cancellation.disarm();

        adapter.finish()
    }

    /// Returns a point-in-time host and worker snapshot without waiting on work.
    pub fn status(&self) -> HostStatus {
        self.status.borrow().clone()
    }

    /// Begins or tightens shutdown without waiting for worker termination.
    pub async fn request_shutdown(
        &self,
        request: ShutdownRequest,
    ) -> Result<ControlSnapshot, RuntimeError> {
        let (result_tx, result_rx) = oneshot::channel();

        self.control
            .send(ControlCommand::RequestShutdown {
                request,
                result: result_tx,
            })
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?;

        result_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?
    }

    /// Waits until all exact child processes are reaped.
    pub async fn wait_stopped(&self) -> Result<ShutdownOutcome, RuntimeError> {
        let (result_tx, result_rx) = oneshot::channel();

        self.control
            .send(ControlCommand::WaitStopped(result_tx))
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?;

        result_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?
    }

    /// Requests shutdown and waits until all exact child processes are reaped.
    pub async fn shutdown(
        &self,
        request: ShutdownRequest,
    ) -> Result<ShutdownOutcome, RuntimeError> {
        self.request_shutdown(request).await?;
        self.wait_stopped().await
    }
}

fn reserve_admission(
    capacity: &Arc<AdmissionCapacity>,
    timeout: Duration,
) -> Result<AdmissionReservation, RuntimeError> {
    let permit = capacity.try_acquire()?;
    let deadline = crate::lifecycle::tokio_deadline_after(tokio::time::Instant::now(), timeout)
        .map_err(|_| RuntimeError::DeadlineOverflow(crate::TimeoutPhase::Request))?;

    Ok(AdmissionReservation { permit, deadline })
}

struct CancellationGuard {
    sender: watch::Sender<bool>,
    armed: bool,
}

impl CancellationGuard {
    fn new(sender: watch::Sender<bool>) -> Self {
        Self {
            sender,
            armed: true,
        }
    }

    fn cancel(&mut self) {
        let _ = self.sender.send(true);
        self.armed = false;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancellationGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.sender.send(true);
        }
    }
}

struct Work<P> {
    payload: P,
    frames: mpsc::Sender<WorkerResponseFrame>,
    cancel_tx: watch::Sender<bool>,
    cancelled: watch::Receiver<bool>,
    completion: oneshot::Sender<Result<(), RuntimeError>>,
    _permit: AdmissionPermit,
    deadline: tokio::time::Instant,
}

struct AdmissionCommand<P> {
    work: Work<P>,
    admitted: oneshot::Sender<Result<u64, RuntimeError>>,
}

enum ShutdownCompletion {
    Success(ShutdownOutcome),
    Failure(Vec<(u32, String)>),
}

impl ShutdownCompletion {
    fn send(&self, waiter: oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>) {
        let result = match self {
            Self::Success(outcome) => Ok(outcome.clone()),
            Self::Failure(failures) => Err(RuntimeError::StopFailures(failures.clone())),
        };
        let _ = waiter.send(result);
    }
}

#[derive(Debug)]
enum StopSendError {
    Full,
    Closed,
    Missing,
}

impl StopSendError {
    fn record(self, intent: StopIntent, failures: &mut FailureLedger) {
        let message = match self {
            Self::Full => return,
            Self::Closed => "worker slot command channel is closed",
            Self::Missing => "worker slot command channel is missing",
        };
        failures.record(
            intent.operation,
            FailureSubject::Worker(intent.expected),
            message.to_string(),
        );
    }
}

enum ControlCommand {
    RequestShutdown {
        request: ShutdownRequest,
        result: oneshot::Sender<Result<ControlSnapshot, RuntimeError>>,
    },
    WaitStopped(oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct OperationId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct IdentityKey {
    slot_id: u32,
    generation: NonZeroU64,
    pid: NonZeroU32,
}

impl From<WorkerIdentity> for IdentityKey {
    fn from(identity: WorkerIdentity) -> Self {
        Self {
            slot_id: identity.slot_id(),
            generation: identity.generation(),
            pid: identity.pid(),
        }
    }
}

#[derive(Default)]
struct OperationAllocator {
    last: u64,
    exhausted: bool,
}

impl OperationAllocator {
    fn next(&mut self) -> Option<OperationId> {
        match self.last.checked_add(1).filter(|next| *next < u64::MAX) {
            Some(next) => {
                self.last = next;
                Some(OperationId(next))
            }
            None => {
                self.exhausted = true;
                None
            }
        }
    }

    fn is_exhausted(&self) -> bool {
        self.exhausted
    }
}

#[derive(Clone, Copy, Debug)]
struct StopIntent {
    operation: OperationId,
    expected: WorkerIdentity,
    grace: Duration,
    exit: WorkerExit,
}

#[derive(Clone, Debug)]
struct StopFailure {
    operation: OperationId,
    subject: FailureSubject,
    message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum FailureKey {
    Worker(IdentityKey),
    FailedSpawn {
        slot_id: u32,
        generation: NonZeroU64,
    },
    SlotTask(u32),
}

impl From<FailureSubject> for FailureKey {
    fn from(subject: FailureSubject) -> Self {
        match subject {
            FailureSubject::Worker(identity) => Self::Worker(identity.into()),
            FailureSubject::FailedSpawn {
                slot_id,
                generation,
            } => Self::FailedSpawn {
                slot_id,
                generation,
            },
            FailureSubject::SlotTask(slot_id) => Self::SlotTask(slot_id),
        }
    }
}

#[derive(Default)]
struct FailureLedger(BTreeMap<FailureKey, StopFailure>);

impl FailureLedger {
    fn record(&mut self, operation: OperationId, subject: FailureSubject, message: String) {
        self.0.insert(
            subject.into(),
            StopFailure {
                operation,
                subject,
                message,
            },
        );
    }

    fn resolve(&mut self, operation: OperationId) {
        self.0.retain(|_, failure| failure.operation != operation);
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn public_failures(&self) -> Vec<(u32, String)> {
        self.0
            .values()
            .map(|failure| (failure.subject.slot_id(), failure.message.clone()))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureSubject {
    Worker(WorkerIdentity),
    FailedSpawn {
        slot_id: u32,
        generation: NonZeroU64,
    },
    SlotTask(u32),
}

impl FailureSubject {
    fn slot_id(self) -> u32 {
        match self {
            Self::Worker(identity) => identity.slot_id(),
            Self::FailedSpawn {
                slot_id,
                generation,
            } => {
                let _ = generation;
                slot_id
            }
            Self::SlotTask(slot_id) => slot_id,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SpawnIntent {
    operation: OperationId,
    slot_id: u32,
    generation: NonZeroU64,
    dispatched: bool,
}

enum SlotCommand<P> {
    Run {
        expected: WorkerIdentity,
        lease: Lease<Work<P>>,
    },
    Spawn(SpawnIntent),
    Stop {
        operation: OperationId,
        expected: WorkerIdentity,
        grace: Duration,
        exit: WorkerExit,
    },
    #[cfg(test)]
    Panic,
}

enum SlotEvent<P> {
    RequestFinished {
        identity: WorkerIdentity,
        request_id: u64,
        result: Result<(), RuntimeError>,
        child_live: bool,
        completion: oneshot::Sender<Result<(), RuntimeError>>,
    },
    RunRejected {
        expected: WorkerIdentity,
        actual: Option<WorkerIdentity>,
        lease: Lease<Work<P>>,
    },
    Spawned {
        operation: OperationId,
        identity: WorkerIdentity,
    },
    SpawnFailed {
        operation: OperationId,
        slot_id: u32,
        generation: NonZeroU64,
        error: RuntimeError,
        child_retained: bool,
        retained: Option<WorkerIdentity>,
    },
    SpawnRejected {
        operation: OperationId,
        slot_id: u32,
        generation: NonZeroU64,
        actual: Option<WorkerIdentity>,
    },
    Stopped {
        operation: Option<OperationId>,
        identity: WorkerIdentity,
        exit: WorkerExit,
        result: Result<(), RuntimeError>,
        child_live: bool,
    },
    Exited {
        identity: WorkerIdentity,
        exit: WorkerExit,
    },
    StopRejected {
        operation: OperationId,
        expected: WorkerIdentity,
        actual: Option<WorkerIdentity>,
    },
    FailedSpawnReaped {
        operation: OperationId,
        slot_id: u32,
        generation: NonZeroU64,
        result: Result<(), RuntimeError>,
        child_live: bool,
    },
}

enum OwnedChild {
    Ready(ChildWorker),
    Failed {
        operation: OperationId,
        generation: NonZeroU64,
        child: FailedSpawnChild,
    },
}

type SharedChild = Arc<Mutex<Option<OwnedChild>>>;

impl OwnedChild {
    fn identity(&self) -> Option<WorkerIdentity> {
        match self {
            Self::Ready(child) => Some(child.identity()),
            Self::Failed { child, .. } => child.identity(),
        }
    }

    fn is_live(&self) -> bool {
        match self {
            Self::Ready(child) => child.is_live(),
            Self::Failed { child, .. } => child.is_live(),
        }
    }

    async fn stop(&mut self) -> Result<(), RuntimeError> {
        match self {
            Self::Ready(child) => child.stop(Duration::ZERO).await.map(|_| ()),
            Self::Failed { child, .. } => child.stop().await,
        }
    }

    fn generation(&self) -> NonZeroU64 {
        match self {
            Self::Ready(child) => child.identity().generation(),
            Self::Failed { generation, .. } => *generation,
        }
    }
}

struct SlotExit {
    slot_id: u32,
    identity: Option<WorkerIdentity>,
    generation: Option<NonZeroU64>,
    retained: Option<OwnedChild>,
    cleanup: Result<(), RuntimeError>,
    actor_failure: Option<String>,
}

fn matches_expected_identity(actual: Option<WorkerIdentity>, expected: WorkerIdentity) -> bool {
    actual == Some(expected)
}

struct Supervisor<I, P> {
    config: PoolConfig,
    pool: WorkerPool<Work<P>>,
    commands: BTreeMap<u32, WorkerCommand>,
    init: Arc<I>,
    admission_rx: mpsc::UnboundedReceiver<AdmissionCommand<P>>,
    control_rx: mpsc::Receiver<ControlCommand>,
    status_tx: watch::Sender<HostStatus>,
    ready_tx: oneshot::Sender<Result<(), RuntimeError>>,
    capacity: Arc<AdmissionCapacity>,
}

struct BootstrapFailure {
    error: RuntimeError,
    ready: BTreeMap<u32, ChildWorker>,
    failed: Option<(u32, NonZeroU64, FailedSpawnChild)>,
}

struct SupervisorRuntime<I, P> {
    config: PoolConfig,
    pool: WorkerPool<Work<P>>,
    _init: std::marker::PhantomData<I>,
    admission_rx: mpsc::UnboundedReceiver<AdmissionCommand<P>>,
    control_rx: mpsc::Receiver<ControlCommand>,
    event_rx: mpsc::Receiver<SlotEvent<P>>,
    status_tx: watch::Sender<HostStatus>,
    capacity: Arc<AdmissionCapacity>,
    slots: BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    slot_tasks: JoinSet<SlotExit>,
    slot_owners: BTreeMap<u32, SharedChild>,
    task_slots: HashMap<tokio::task::Id, u32>,
    next_request_id: u64,
    operations: OperationAllocator,
    active_cancellations: BTreeMap<u32, watch::Sender<bool>>,
    idle_since: BTreeMap<u32, tokio::time::Instant>,
    stopping: BTreeMap<IdentityKey, StopIntent>,
    pending_spawns: BTreeMap<u32, SpawnIntent>,
    stop_failures: FailureLedger,
    retained_exits: BTreeMap<u32, OwnedChild>,
    retained_failure_ops: BTreeMap<u32, OperationId>,
    shutdown_started: Option<tokio::time::Instant>,
    shutdown_waiters: Vec<oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>>,
    completed_shutdown: Option<ShutdownCompletion>,
    abandoned_request_ids: Vec<u64>,
    ticker: tokio::time::Interval,
    admission_open: bool,
    control_open: bool,
    event_open: bool,
}

async fn run_supervisor<I, P>(supervisor: Supervisor<I, P>)
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    supervisor.launch().await;
}

impl<I, P> Supervisor<I, P>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    async fn launch(mut self) {
        let children = match self.start_initial_children().await {
            Ok(children) => children,
            Err(failure) => {
                let BootstrapFailure {
                    error,
                    ready,
                    failed,
                } = failure;
                let mut retained = bootstrap_owned_children(ready, failed);
                cleanup_bootstrap_pass(&mut retained).await;
                let _ = self.ready_tx.send(Err(error));
                cleanup_bootstrap_children(retained).await;
                return;
            }
        };

        self.launch_slot_runtime(children).await;
    }

    async fn start_initial_children(
        &mut self,
    ) -> Result<BTreeMap<u32, ChildWorker>, BootstrapFailure> {
        let mut children = BTreeMap::new();
        for (slot_id, command) in &self.commands {
            match ChildWorker::spawn(
                command,
                *slot_id,
                NonZeroU64::MIN,
                self.init.as_ref().clone(),
                self.config.startup_timeout(),
            )
            .await
            {
                Ok(child) => {
                    if let Err(error) = self.pool.mark_ready(child.identity()) {
                        children.insert(*slot_id, child);
                        return Err(BootstrapFailure {
                            error: RuntimeError::from(error),
                            ready: children,
                            failed: None,
                        });
                    }
                    children.insert(*slot_id, child);
                }
                Err(failure) => {
                    let (error, retained) = failure.into_parts();
                    return Err(BootstrapFailure {
                        error,
                        ready: children,
                        failed: retained.map(|child| (*slot_id, NonZeroU64::MIN, child)),
                    });
                }
            }
        }
        Ok(children)
    }

    async fn launch_slot_runtime(mut self, children: BTreeMap<u32, ChildWorker>) {
        let event_capacity = self.commands.len().saturating_mul(4).max(1);
        let (event_tx, event_rx) = mpsc::channel(event_capacity);
        let mut slots = BTreeMap::new();
        let mut slot_tasks = JoinSet::new();
        let mut slot_owners = BTreeMap::new();
        let mut task_slots = HashMap::new();
        for (slot_id, child) in children {
            let (slot_tx, slot_rx) = mpsc::channel(1);
            let Some(command) = self.commands.get(&slot_id).cloned() else {
                let _ = self
                    .ready_tx
                    .send(Err(RuntimeError::MissingCommand(slot_id)));
                return;
            };

            let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
            let task = slot_tasks.spawn(run_slot(
                slot_id,
                Arc::clone(&owner),
                command,
                Arc::clone(&self.init),
                self.config.startup_timeout(),
                slot_rx,
                event_tx.clone(),
            ));
            task_slots.insert(task.id(), slot_id);
            slot_owners.insert(slot_id, owner);
            slots.insert(slot_id, slot_tx);
        }
        drop(event_tx);
        publish_status(&self.status_tx, &self.pool);
        if self.ready_tx.send(Ok(())).is_err() {
            let _ = self.pool.request_shutdown(ShutdownRequest::forced(Some(
                "runtime startup receiver dropped".to_string(),
            )));
        }

        let idle_since = slots
            .keys()
            .map(|slot_id| (*slot_id, tokio::time::Instant::now()))
            .collect::<BTreeMap<_, _>>();
        SupervisorRuntime {
            config: self.config,
            pool: self.pool,
            _init: std::marker::PhantomData::<I>,
            admission_rx: self.admission_rx,
            control_rx: self.control_rx,
            event_rx,
            status_tx: self.status_tx,
            capacity: self.capacity,
            slots,
            slot_tasks,
            slot_owners,
            task_slots,
            next_request_id: 0,
            operations: OperationAllocator::default(),
            active_cancellations: BTreeMap::new(),
            idle_since,
            stopping: BTreeMap::new(),
            pending_spawns: BTreeMap::new(),
            stop_failures: FailureLedger::default(),
            retained_exits: BTreeMap::new(),
            retained_failure_ops: BTreeMap::new(),
            shutdown_started: None,
            shutdown_waiters: Vec::new(),
            completed_shutdown: None,
            abandoned_request_ids: Vec::new(),
            ticker: tokio::time::interval(Duration::from_millis(5)),
            admission_open: true,
            control_open: true,
            event_open: true,
        }
        .run()
        .await;
    }
}

impl<I, P> SupervisorRuntime<I, P>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    async fn run(mut self) {
        loop {
            self.receive_once().await;
            self.maintain_runtime().await;
            publish_status(&self.status_tx, &self.pool);
            if self.can_exit() {
                break;
            }
        }
    }

    async fn receive_once(&mut self) {
        tokio::select! {
            biased;
            command = self.control_rx.recv(), if self.control_open => self.handle_control(command),
            event = self.event_rx.recv(), if self.event_open => self.handle_event_message(event).await,
            joined = self.slot_tasks.join_next_with_id(), if !self.slot_tasks.is_empty() => {
                self.handle_joined_slot(joined).await;
            }
            command = self.admission_rx.recv(), if self.admission_open => self.handle_admission(command),
            _ = self.ticker.tick() => {}
        }
    }

    fn handle_control(&mut self, command: Option<ControlCommand>) {
        match command {
            Some(ControlCommand::RequestShutdown { request, result }) => {
                let snapshot = self.transition_shutdown(request);
                let _ = result.send(snapshot);
            }
            Some(ControlCommand::WaitStopped(waiter)) => {
                if let Some(completion) = self.completed_shutdown.as_ref() {
                    completion.send(waiter);
                } else {
                    self.shutdown_waiters.push(waiter);
                }
            }
            None => self.control_open = false,
        }
    }

    async fn handle_event_message(&mut self, event: Option<SlotEvent<P>>) {
        if let Some(event) = event {
            self.handle_slot_event(event).await;
        } else {
            self.event_open = false;
            self.force_shutdown();
        }
    }

    async fn handle_joined_slot(
        &mut self,
        joined: Option<Result<(tokio::task::Id, SlotExit), tokio::task::JoinError>>,
    ) {
        match joined {
            Some(Ok((task_id, exit))) => {
                self.task_slots.remove(&task_id);
                self.slot_owners.remove(&exit.slot_id);
                self.handle_slot_exit(exit);
            }
            Some(Err(error)) => self.recover_join_error(error).await,
            None => {}
        }
    }

    fn handle_admission(&mut self, command: Option<AdmissionCommand<P>>) {
        let Some(command) = command else {
            self.admission_open = false;
            return;
        };
        let request_id = self.next_request_id.checked_add(1);
        let result = if !self.pool.has_serviceable_workers() {
            Err(RuntimeError::WorkerUnavailable)
        } else {
            match request_id {
                Some(request_id) => self
                    .pool
                    .admit_reserved(Job {
                        request_id,
                        payload: command.work,
                    })
                    .map(|()| {
                        self.next_request_id = request_id;
                        request_id
                    })
                    .map_err(RuntimeError::from),
                None => Err(RuntimeError::RequestIdExhausted),
            }
        };
        let _ = command.admitted.send(result);
    }

    async fn maintain_runtime(&mut self) {
        if !self.admission_open && !self.control_open {
            self.force_shutdown();
        }
        self.advance_shutdown();
        prune_queued(&mut self.pool);
        if !self.pool.has_serviceable_workers() {
            fail_queued(&mut self.pool);
        }
        self.capacity.reconcile(self.pool.unavailable_workers());
        flush_pending_spawns(
            &mut self.pool,
            &self.slots,
            &self.stopping,
            &mut self.pending_spawns,
        );
        schedule(
            &mut self.pool,
            &self.slots,
            &mut self.active_cancellations,
            &mut self.idle_since,
        )
        .await;
        recycle_expired_idle(
            &mut self.pool,
            &self.slots,
            &mut self.idle_since,
            &mut self.stopping,
            &mut self.stop_failures,
            &mut self.operations,
            self.config.idle_timeout(),
        )
        .await;
        self.retry_retained_exits().await;
        self.stop_for_shutdown().await;
        self.enforce_operation_capacity();
        self.finalize_if_reaped();
    }

    fn force_shutdown(&mut self) {
        let _ =
            self.transition_shutdown(ShutdownRequest::forced(Some("runtime dropped".to_string())));
    }

    fn transition_shutdown(
        &mut self,
        request: ShutdownRequest,
    ) -> Result<ControlSnapshot, RuntimeError> {
        self.shutdown_started
            .get_or_insert_with(tokio::time::Instant::now);
        self.pool
            .request_shutdown(request)
            .map_err(RuntimeError::from)
    }

    fn enforce_operation_capacity(&mut self) {
        if !self.operations.is_exhausted() {
            return;
        }
        self.stop_failures.record(
            OperationId(u64::MAX),
            FailureSubject::SlotTask(u32::MAX),
            "supervisor operation identifier space exhausted".to_string(),
        );
        self.slots.clear();
        let _ = self.transition_shutdown(ShutdownRequest::forced(Some(
            "supervisor operation identifier space exhausted".to_string(),
        )));
    }

    fn advance_shutdown(&mut self) {
        let Some(started) = self.shutdown_started else {
            return;
        };
        let snapshot = self.pool.advance_shutdown(started.elapsed());
        if matches!(
            snapshot.phase,
            ShutdownPhase::Cancelling | ShutdownPhase::Forced
        ) {
            for cancellation in self.active_cancellations.values() {
                let _ = cancellation.send(true);
            }
            abandon_queued(&mut self.pool, &mut self.abandoned_request_ids);
        }
    }

    async fn stop_for_shutdown(&mut self) {
        if self.shutdown_started.is_none()
            || self.pool.queued() != 0
            || self.pool.has_active_leases()
        {
            return;
        }
        let grace = if self.pool.control_snapshot().phase == ShutdownPhase::Forced {
            Duration::ZERO
        } else {
            self.config.shutdown_grace()
        };
        stop_live_slots(
            &self.pool,
            &self.slots,
            &mut self.stopping,
            &mut self.stop_failures,
            &mut self.operations,
            grace,
        )
        .await;
        if self.pool.control_snapshot().phase != ShutdownPhase::Running {
            self.shutdown_started
                .get_or_insert_with(tokio::time::Instant::now);
        }
    }

    fn finalize_if_reaped(&mut self) {
        if self.shutdown_started.is_none()
            || self.pool.has_owned_workers()
            || !self.retained_exits.is_empty()
            || self.pool.has_active_leases()
        {
            return;
        }
        self.slots.clear();
        if !self.slot_tasks.is_empty()
            || !self.slot_owners.is_empty()
            || !self.task_slots.is_empty()
        {
            return;
        }
        let snapshot = finalize_shutdown_lifecycle(&mut self.pool, &mut self.abandoned_request_ids);
        publish_status(&self.status_tx, &self.pool);
        publish_terminal_shutdown(
            snapshot,
            &mut self.completed_shutdown,
            &mut self.shutdown_waiters,
            &self.abandoned_request_ids,
            &self.stop_failures,
        );
    }

    fn can_exit(&self) -> bool {
        self.completed_shutdown.is_some()
            && !self.admission_open
            && !self.control_open
            && !self.pool.has_owned_workers()
            && self.retained_exits.is_empty()
            && self.slot_tasks.is_empty()
    }

    async fn handle_slot_event(&mut self, event: SlotEvent<P>) {
        let mut directive = SupervisorDirective::None;
        apply_slot_event(
            event,
            SlotEventContext {
                pool: &mut self.pool,
                slots: &self.slots,
                active_cancellations: &mut self.active_cancellations,
                idle_since: &mut self.idle_since,
                stopping: &mut self.stopping,
                pending_spawns: &mut self.pending_spawns,
                stop_failures: &mut self.stop_failures,
                operations: &mut self.operations,
            },
            &mut directive,
        )
        .await;
        if let SupervisorDirective::ForceShutdown(reason) = directive {
            let _ = self.transition_shutdown(ShutdownRequest::forced(Some(reason.to_string())));
        }
        self.enforce_operation_capacity();
    }

    fn handle_slot_exit(&mut self, mut exit: SlotExit) {
        if let Some(message) = exit.actor_failure.take() {
            if let Some(operation) = self.operations.next() {
                self.stop_failures.record(
                    operation,
                    FailureSubject::SlotTask(exit.slot_id),
                    message,
                );
            } else {
                self.enforce_operation_capacity();
            }
            self.force_shutdown();
        }
        if let Some(retained) = exit.retained.take() {
            let Some(operation) = self.operations.next() else {
                self.retained_exits.insert(exit.slot_id, retained);
                self.enforce_operation_capacity();
                return;
            };
            let subject = exit.identity.map_or(
                FailureSubject::FailedSpawn {
                    slot_id: exit.slot_id,
                    generation: exit.generation.unwrap_or(NonZeroU64::MIN),
                },
                FailureSubject::Worker,
            );
            let message = match exit.cleanup {
                Ok(()) => "worker slot exited with a retained child".to_string(),
                Err(error) => error.to_string(),
            };
            self.stop_failures.record(operation, subject, message);
            self.retained_failure_ops.insert(exit.slot_id, operation);
            self.retained_exits.insert(exit.slot_id, retained);
            self.force_shutdown();
            self.enforce_operation_capacity();
            return;
        }

        self.reconcile_slot_exit(exit.slot_id, exit.identity, exit.generation);
        self.enforce_operation_capacity();
    }

    async fn recover_join_error(&mut self, error: tokio::task::JoinError) {
        let task_id = error.id();
        let Some(slot_id) = self.task_slots.remove(&task_id) else {
            let Some(operation) = self.operations.next() else {
                self.enforce_operation_capacity();
                return;
            };
            self.stop_failures.record(
                operation,
                FailureSubject::SlotTask(u32::MAX),
                format!("unidentified worker slot task terminated unexpectedly: {error}"),
            );
            self.force_shutdown();
            self.enforce_operation_capacity();
            return;
        };
        let Some(owner) = self.slot_owners.remove(&slot_id) else {
            let Some(operation) = self.operations.next() else {
                self.enforce_operation_capacity();
                return;
            };
            self.stop_failures.record(
                operation,
                FailureSubject::SlotTask(slot_id),
                format!("worker slot {slot_id} owner missing after task failure: {error}"),
            );
            self.force_shutdown();
            self.enforce_operation_capacity();
            return;
        };
        let mut child = owner.lock().await;
        let exit = finish_slot(
            slot_id,
            &mut child,
            Some(format!("worker slot task terminated unexpectedly: {error}")),
        )
        .await;
        drop(child);
        self.handle_slot_exit(exit);
    }

    async fn retry_retained_exits(&mut self) {
        let slots = self.retained_exits.keys().copied().collect::<Vec<_>>();
        let mut reaped = Vec::new();
        for slot_id in slots {
            let Some(child) = self.retained_exits.get_mut(&slot_id) else {
                continue;
            };
            if child.stop().await.is_ok() && !child.is_live() {
                reaped.push((slot_id, child.identity(), Some(child.generation())));
            }
        }

        for (slot_id, identity, generation) in reaped {
            self.retained_exits.remove(&slot_id);
            if let Some(operation) = self.retained_failure_ops.remove(&slot_id) {
                self.stop_failures.resolve(operation);
            }
            self.reconcile_slot_exit(slot_id, identity, generation);
        }
    }

    fn reconcile_slot_exit(
        &mut self,
        slot_id: u32,
        identity: Option<WorkerIdentity>,
        generation: Option<NonZeroU64>,
    ) {
        if let Some(identity) = identity {
            if let Some(intent) = self.stopping.remove(&identity.into()) {
                self.stop_failures.resolve(intent.operation);
            }
            self.idle_since.remove(&slot_id);
            if let Ok(action) = try_record_exit(&mut self.pool, identity, WorkerExit::Crash) {
                apply_exit(
                    slot_id,
                    action,
                    &mut self.pending_spawns,
                    &mut self.operations,
                );
            }
        } else if let Some(generation) = generation {
            let _ = self.pool.failed_spawn_reaped(slot_id, generation);
        }
    }
}

fn finalize_shutdown_lifecycle<P>(
    pool: &mut WorkerPool<Work<P>>,
    abandoned_request_ids: &mut Vec<u64>,
) -> ControlSnapshot {
    let snapshot = pool.control_snapshot();
    if snapshot.phase == ShutdownPhase::Stopped {
        return snapshot;
    }

    let (snapshot, abandoned) = pool.finish_shutdown();
    abandoned_request_ids.extend(abandoned.into_iter().map(|job| job.request_id));

    snapshot
}

fn publish_terminal_shutdown(
    snapshot: ControlSnapshot,
    completed: &mut Option<ShutdownCompletion>,
    waiters: &mut Vec<oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>>,
    abandoned_request_ids: &[u64],
    failures: &FailureLedger,
) {
    if completed.is_some() {
        return;
    }

    let outcome = ShutdownOutcome {
        snapshot,
        abandoned_request_ids: abandoned_request_ids.to_vec(),
    };
    let completion = if failures.is_empty() {
        ShutdownCompletion::Success(outcome)
    } else {
        ShutdownCompletion::Failure(failures.public_failures())
    };
    for waiter in waiters.drain(..) {
        completion.send(waiter);
    }
    *completed = Some(completion);
}

enum SlotFlow {
    Continue,
    Break,
}

enum SupervisorDirective {
    None,
    ForceShutdown(&'static str),
}

struct SlotActor<I, P> {
    slot_id: u32,
    command: WorkerCommand,
    init: Arc<I>,
    startup_timeout: Duration,
    commands: mpsc::Receiver<SlotCommand<P>>,
    events: mpsc::Sender<SlotEvent<P>>,
    ticker: tokio::time::Interval,
}

async fn run_slot<I, P>(
    slot_id: u32,
    owner: SharedChild,
    command: WorkerCommand,
    init: Arc<I>,
    startup_timeout: Duration,
    commands: mpsc::Receiver<SlotCommand<P>>,
    events: mpsc::Sender<SlotEvent<P>>,
) -> SlotExit
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    let mut child = owner.lock().await;
    let actor = SlotActor {
        slot_id,
        command,
        init,
        startup_timeout,
        commands,
        events,
        ticker: tokio::time::interval(Duration::from_millis(10)),
    };
    let actor_failure = catch_unwind_future(actor.run(&mut child))
        .await
        .err()
        .map(panic_message);

    finish_slot(slot_id, &mut child, actor_failure).await
}

impl<I, P> SlotActor<I, P>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    async fn run(mut self, child: &mut Option<OwnedChild>) {
        loop {
            let flow = tokio::select! {
                command = self.commands.recv() => match command {
                    Some(command) => self.handle_command(command, child).await,
                    None => SlotFlow::Break,
                },
                _ = self.ticker.tick() => self.poll_child(child).await,
            };
            if matches!(flow, SlotFlow::Break) {
                return;
            }
        }
    }

    async fn handle_command(
        &self,
        command: SlotCommand<P>,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
        match command {
            SlotCommand::Run { expected, lease } => self.run_request(expected, lease, child).await,
            SlotCommand::Spawn(intent) => self.spawn(intent, child).await,
            SlotCommand::Stop {
                operation,
                expected,
                grace,
                exit,
            } => self.stop(operation, expected, grace, exit, child).await,
            #[cfg(test)]
            SlotCommand::Panic => panic!("injected slot actor panic"),
        }
    }

    async fn run_request(
        &self,
        expected: WorkerIdentity,
        lease: Lease<Work<P>>,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
        let actual = child.as_ref().and_then(OwnedChild::identity);
        if !matches_expected_identity(actual, expected) || lease.worker != expected {
            return self
                .send(SlotEvent::RunRejected {
                    expected,
                    actual,
                    lease,
                })
                .await;
        }
        let identity = lease.worker;
        let request_id = lease.job.request_id;
        let Work {
            payload,
            frames,
            cancel_tx,
            cancelled,
            completion,
            _permit: permit,
            deadline,
        } = lease.job.payload;
        let Some(OwnedChild::Ready(current)) = child.as_mut() else {
            return self
                .send(SlotEvent::RunRejected {
                    expected,
                    actual,
                    lease: Lease {
                        worker: identity,
                        job: Job {
                            request_id,
                            payload: Work {
                                payload,
                                frames,
                                cancel_tx,
                                cancelled,
                                completion,
                                _permit: permit,
                                deadline,
                            },
                        },
                    },
                })
                .await;
        };
        let result = current
            .execute(request_id, &payload, deadline, cancelled, frames)
            .await;
        let child_live = current.is_live();
        if !child_live {
            *child = None;
        }
        let flow = self
            .send(SlotEvent::RequestFinished {
                identity,
                request_id,
                result,
                child_live,
                completion,
            })
            .await;
        drop(permit);
        flow
    }

    async fn spawn(&self, intent: SpawnIntent, child: &mut Option<OwnedChild>) -> SlotFlow {
        if child.is_some() {
            return self
                .send(SlotEvent::SpawnRejected {
                    operation: intent.operation,
                    slot_id: self.slot_id,
                    generation: intent.generation,
                    actual: child.as_ref().and_then(OwnedChild::identity),
                })
                .await;
        }
        match ChildWorker::spawn(
            &self.command,
            self.slot_id,
            intent.generation,
            self.init.as_ref().clone(),
            self.startup_timeout,
        )
        .await
        {
            Ok(spawned) => {
                let identity = spawned.identity();
                *child = Some(OwnedChild::Ready(spawned));
                self.send(SlotEvent::Spawned {
                    operation: intent.operation,
                    identity,
                })
                .await
            }
            Err(failure) => {
                let (error, retained_child) = failure.into_parts();
                let retained = retained_child.as_ref().and_then(FailedSpawnChild::identity);
                let child_retained = retained_child.is_some();
                if let Some(retained_child) = retained_child {
                    *child = Some(OwnedChild::Failed {
                        operation: intent.operation,
                        generation: intent.generation,
                        child: retained_child,
                    });
                }
                self.send(SlotEvent::SpawnFailed {
                    operation: intent.operation,
                    slot_id: self.slot_id,
                    generation: intent.generation,
                    error,
                    child_retained,
                    retained,
                })
                .await
            }
        }
    }

    async fn stop(
        &self,
        operation: OperationId,
        expected: WorkerIdentity,
        grace: Duration,
        exit: WorkerExit,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
        let actual = child.as_ref().and_then(OwnedChild::identity);
        let Some(OwnedChild::Ready(current)) = child.as_mut() else {
            return self
                .send(SlotEvent::StopRejected {
                    operation,
                    expected,
                    actual,
                })
                .await;
        };
        if !matches_expected_identity(actual, expected) {
            return self
                .send(SlotEvent::StopRejected {
                    operation,
                    expected,
                    actual,
                })
                .await;
        }
        let identity = current.identity();
        let result = current.stop(grace).await.map(|_| ());
        let child_live = current.is_live();
        if !child_live {
            *child = None;
        }
        self.send(SlotEvent::Stopped {
            operation: Some(operation),
            identity,
            exit,
            result,
            child_live,
        })
        .await
    }

    async fn poll_child(&self, child: &mut Option<OwnedChild>) -> SlotFlow {
        let Some(owned) = child.as_mut() else {
            return SlotFlow::Continue;
        };
        if let OwnedChild::Failed {
            operation,
            generation,
            child: failed,
        } = owned
        {
            let result = failed.stop().await;
            let child_live = failed.is_live();
            let operation = *operation;
            let generation = *generation;
            if !child_live {
                *child = None;
            }
            return self
                .send(SlotEvent::FailedSpawnReaped {
                    operation,
                    slot_id: self.slot_id,
                    generation,
                    result,
                    child_live,
                })
                .await;
        }
        let OwnedChild::Ready(current) = owned else {
            return SlotFlow::Continue;
        };
        let identity = current.identity();
        match current.try_wait() {
            Ok(Some(status)) => {
                let exit = if status.success() {
                    WorkerExit::Clean
                } else {
                    WorkerExit::Crash
                };
                *child = None;
                self.send(SlotEvent::Exited { identity, exit }).await
            }
            Ok(None) => SlotFlow::Continue,
            Err(operation) => {
                let cleanup = current.stop(Duration::ZERO).await.map(|_| ());
                let child_live = current.is_live();
                if !child_live {
                    *child = None;
                }
                let result = match cleanup {
                    Ok(()) => Err(operation),
                    Err(cleanup) => Err(RuntimeError::Cleanup {
                        operation: Box::new(operation),
                        cleanup: Box::new(cleanup),
                    }),
                };
                self.send(SlotEvent::Stopped {
                    operation: None,
                    identity,
                    exit: WorkerExit::Crash,
                    result,
                    child_live,
                })
                .await
            }
        }
    }

    async fn send(&self, event: SlotEvent<P>) -> SlotFlow {
        if self.events.send(event).await.is_ok() {
            SlotFlow::Continue
        } else {
            SlotFlow::Break
        }
    }
}

async fn finish_slot(
    slot_id: u32,
    child: &mut Option<OwnedChild>,
    actor_failure: Option<String>,
) -> SlotExit {
    let identity = child.as_ref().and_then(OwnedChild::identity);
    let generation = child.as_ref().map(OwnedChild::generation);
    let cleanup = if let Some(owned) = child.as_mut().filter(|owned| owned.is_live()) {
        owned.stop().await
    } else {
        Ok(())
    };
    let retained = if cleanup.is_err() { child.take() } else { None };
    if cleanup.is_ok() {
        child.take();
    }
    SlotExit {
        slot_id,
        identity,
        generation,
        retained,
        cleanup,
        actor_failure,
    }
}

async fn catch_unwind_future<F>(future: F) -> Result<F::Output, Box<dyn Any + Send>>
where
    F: Future,
{
    let mut future = Box::pin(future);
    std::future::poll_fn(|context| {
        match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(context))) {
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Ok(std::task::Poll::Ready(output)) => std::task::Poll::Ready(Ok(output)),
            Err(payload) => std::task::Poll::Ready(Err(payload)),
        }
    })
    .await
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "worker slot actor panicked".to_string())
}

struct SlotEventContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    slots: &'a BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    active_cancellations: &'a mut BTreeMap<u32, watch::Sender<bool>>,
    idle_since: &'a mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &'a mut BTreeMap<IdentityKey, StopIntent>,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
}

async fn apply_slot_event<P: Serialize + Send + Sync + 'static>(
    event: SlotEvent<P>,
    context: SlotEventContext<'_, P>,
    directive: &mut SupervisorDirective,
) {
    let SlotEventContext {
        pool,
        slots,
        active_cancellations,
        idle_since,
        stopping,
        pending_spawns,
        stop_failures,
        operations,
    } = context;
    match event {
        SlotEvent::RequestFinished {
            identity,
            request_id,
            result,
            child_live,
            completion,
        } => {
            handle_request_finished(
                RequestFinishedEvent {
                    identity,
                    request_id,
                    result,
                    child_live,
                    completion,
                },
                RequestFinishedContext {
                    pool,
                    slots,
                    active_cancellations,
                    idle_since,
                    stopping,
                    pending_spawns,
                    stop_failures,
                    operations,
                },
            )
            .await
        }
        SlotEvent::RunRejected {
            expected,
            actual,
            lease,
        } => {
            let _ = actual;
            handle_run_rejected(
                expected,
                lease,
                pool,
                active_cancellations,
                idle_since,
                pending_spawns,
                operations,
            );
        }
        SlotEvent::Spawned {
            operation,
            identity,
        } => handle_spawned(operation, identity, pool, idle_since, pending_spawns),
        SlotEvent::SpawnFailed {
            operation,
            slot_id,
            generation,
            error,
            child_retained,
            retained,
        } => handle_spawn_failed(
            SpawnFailedEvent {
                operation,
                slot_id,
                generation,
                error,
                child_retained,
                retained,
            },
            pool,
            pending_spawns,
        ),
        SlotEvent::SpawnRejected {
            operation,
            slot_id,
            generation,
            actual,
        } => {
            handle_spawn_rejected(
                SpawnRejection {
                    operation,
                    slot_id,
                    generation,
                    actual,
                },
                SpawnRejectionContext {
                    pool,
                    slots,
                    stopping,
                    pending_spawns,
                    stop_failures,
                    operations,
                    directive,
                },
            )
            .await
        }
        SlotEvent::Stopped {
            operation,
            identity,
            exit,
            result,
            child_live,
        } => {
            handle_stopped(
                StoppedEvent {
                    operation,
                    identity,
                    exit,
                    result,
                    child_live,
                },
                StoppedContext {
                    pool,
                    slots,
                    idle_since,
                    stopping,
                    pending_spawns,
                    stop_failures,
                    operations,
                },
            )
            .await
        }
        SlotEvent::Exited { identity, exit } => handle_exited(
            identity,
            exit,
            ExitedContext {
                pool,
                idle_since,
                stopping,
                pending_spawns,
                stop_failures,
                operations,
            },
        ),
        SlotEvent::StopRejected {
            operation,
            expected,
            actual,
        } => handle_stop_rejected(operation, expected, actual, stopping, stop_failures),
        SlotEvent::FailedSpawnReaped {
            operation,
            slot_id,
            generation,
            result,
            child_live,
        } => handle_failed_spawn_reaped(
            operation,
            slot_id,
            generation,
            result,
            child_live,
            pool,
            stop_failures,
        ),
    }
}

#[cfg(test)]
async fn handle_slot_event<P: Serialize + Send + Sync + 'static>(
    event: SlotEvent<P>,
    context: SlotEventContext<'_, P>,
) -> SupervisorDirective {
    let mut directive = SupervisorDirective::None;
    apply_slot_event(event, context, &mut directive).await;
    directive
}

fn handle_run_rejected<P>(
    expected: WorkerIdentity,
    lease: Lease<Work<P>>,
    pool: &mut WorkerPool<Work<P>>,
    active_cancellations: &mut BTreeMap<u32, watch::Sender<bool>>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
    operations: &mut OperationAllocator,
) {
    active_cancellations.remove(&expected.slot_id());
    idle_since.remove(&expected.slot_id());
    if pool.cleanup_pending(expected, lease.job.request_id).is_ok()
        && let Ok(action) = try_record_exit(pool, expected, WorkerExit::Crash)
    {
        apply_exit(expected.slot_id(), action, pending_spawns, operations);
    }
    let _ = lease
        .job
        .payload
        .completion
        .send(Err(RuntimeError::WorkerUnavailable));
}

fn handle_spawned<P>(
    operation: OperationId,
    identity: WorkerIdentity,
    pool: &mut WorkerPool<Work<P>>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
) {
    let matches = pending_spawns
        .get(&identity.slot_id())
        .is_some_and(|intent| {
            intent.operation == operation && intent.generation == identity.generation()
        });
    if matches && pool.mark_ready(identity).is_ok() {
        pending_spawns.remove(&identity.slot_id());
        idle_since.insert(identity.slot_id(), tokio::time::Instant::now());
    }
}

struct SpawnFailedEvent {
    operation: OperationId,
    slot_id: u32,
    generation: NonZeroU64,
    error: RuntimeError,
    child_retained: bool,
    retained: Option<WorkerIdentity>,
}

fn handle_spawn_failed<P>(
    event: SpawnFailedEvent,
    pool: &mut WorkerPool<Work<P>>,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
) {
    let matches = pending_spawns.get(&event.slot_id).is_some_and(|intent| {
        intent.operation == event.operation && intent.generation == event.generation
    });
    if matches {
        pending_spawns.remove(&event.slot_id);
        let ownership = if event.child_retained {
            FailedSpawnOwnership::Retained(event.retained)
        } else {
            FailedSpawnOwnership::Reaped
        };
        let _ = pool.start_failed(event.slot_id, event.generation, ownership);
    }
    drop(event.error);
}

struct ExitedContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    idle_since: &'a mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &'a mut BTreeMap<IdentityKey, StopIntent>,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
}

fn handle_exited<P>(identity: WorkerIdentity, exit: WorkerExit, context: ExitedContext<'_, P>) {
    let ExitedContext {
        pool,
        idle_since,
        stopping,
        pending_spawns,
        stop_failures,
        operations,
    } = context;
    if let Some(intent) = stopping.remove(&identity.into()) {
        stop_failures.resolve(intent.operation);
    }
    idle_since.remove(&identity.slot_id());
    if let Ok(action) = try_record_exit(pool, identity, exit) {
        apply_exit(identity.slot_id(), action, pending_spawns, operations);
    }
}

fn handle_stop_rejected(
    operation: OperationId,
    expected: WorkerIdentity,
    actual: Option<WorkerIdentity>,
    stopping: &mut BTreeMap<IdentityKey, StopIntent>,
    stop_failures: &mut FailureLedger,
) {
    let _ = actual;
    let matches = stopping
        .get(&expected.into())
        .is_some_and(|intent| intent.operation == operation);
    if matches {
        stopping.remove(&expected.into());
        stop_failures.record(
            operation,
            FailureSubject::Worker(expected),
            "worker rejected stale stop operation".to_string(),
        );
    }
}

struct RequestFinishedEvent {
    identity: WorkerIdentity,
    request_id: u64,
    result: Result<(), RuntimeError>,
    child_live: bool,
    completion: oneshot::Sender<Result<(), RuntimeError>>,
}

struct RequestFinishedContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    slots: &'a BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    active_cancellations: &'a mut BTreeMap<u32, watch::Sender<bool>>,
    idle_since: &'a mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &'a mut BTreeMap<IdentityKey, StopIntent>,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
}

async fn handle_request_finished<P>(
    event: RequestFinishedEvent,
    context: RequestFinishedContext<'_, P>,
) {
    let RequestFinishedEvent {
        identity,
        request_id,
        result,
        child_live,
        completion,
    } = event;
    let RequestFinishedContext {
        pool,
        slots,
        active_cancellations,
        idle_since,
        stopping,
        pending_spawns,
        stop_failures,
        operations,
    } = context;
    active_cancellations.remove(&identity.slot_id());
    idle_since.remove(&identity.slot_id());
    match result {
        Ok(()) => {
            let Ok(action) = pool.complete(identity, request_id) else {
                let _ = completion.send(Err(RuntimeError::WorkerUnavailable));
                return;
            };
            let _ = completion.send(Ok(()));
            if matches!(action, CompletionAction::Recycle | CompletionAction::Stop) {
                let Some(operation) = operations.next() else {
                    return;
                };
                let intent = StopIntent {
                    operation,
                    expected: identity,
                    grace: Duration::ZERO,
                    exit: WorkerExit::Recycle,
                };
                if let Err(error) = send_stop(intent, slots, stopping).await {
                    if pool.control_snapshot().phase == ShutdownPhase::Running {
                        let _ = pool.stop_failed(identity);
                    }
                    error.record(intent, stop_failures);
                }
            } else {
                idle_since.insert(identity.slot_id(), tokio::time::Instant::now());
            }
        }
        Err(error) if child_live => {
            if pool.cleanup_pending(identity, request_id).is_err() {
                let _ = completion.send(Err(RuntimeError::WorkerUnavailable));
                return;
            }
            let _ = completion.send(Err(error));
            let Some(operation) = operations.next() else {
                return;
            };
            let intent = StopIntent {
                operation,
                expected: identity,
                grace: Duration::ZERO,
                exit: WorkerExit::Crash,
            };
            if let Err(stop_error) = send_stop(intent, slots, stopping).await {
                if pool.control_snapshot().phase == ShutdownPhase::Running {
                    let _ = pool.stop_failed(identity);
                }
                stop_error.record(intent, stop_failures);
            }
        }
        Err(error) => {
            let _ = completion.send(Err(error));
            if let Ok(action) = try_record_exit(pool, identity, WorkerExit::Crash) {
                apply_exit(identity.slot_id(), action, pending_spawns, operations);
            }
        }
    }
}

struct SpawnRejection {
    operation: OperationId,
    slot_id: u32,
    generation: NonZeroU64,
    actual: Option<WorkerIdentity>,
}

struct SpawnRejectionContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    slots: &'a BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    stopping: &'a mut BTreeMap<IdentityKey, StopIntent>,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
    directive: &'a mut SupervisorDirective,
}

async fn handle_spawn_rejected<P>(event: SpawnRejection, context: SpawnRejectionContext<'_, P>) {
    let SpawnRejection {
        operation,
        slot_id,
        generation,
        actual,
    } = event;
    let SpawnRejectionContext {
        pool,
        slots,
        stopping,
        pending_spawns,
        stop_failures,
        operations,
        directive,
    } = context;
    let matches = pending_spawns
        .get(&slot_id)
        .is_some_and(|intent| intent.operation == operation && intent.generation == generation);
    if !matches {
        return;
    }
    pending_spawns.remove(&slot_id);
    match actual {
        Some(identity) if identity.slot_id() == slot_id && identity.generation() == generation => {
            if pool
                .start_failed(
                    slot_id,
                    generation,
                    FailedSpawnOwnership::Retained(Some(identity)),
                )
                .is_ok()
            {
                let Some(stop_operation) = operations.next() else {
                    return;
                };
                let intent = StopIntent {
                    operation: stop_operation,
                    expected: identity,
                    grace: Duration::ZERO,
                    exit: WorkerExit::Crash,
                };
                if let Err(error) = send_stop(intent, slots, stopping).await {
                    error.record(intent, stop_failures);
                }
            }
        }
        Some(identity) => {
            let retained = pool
                .retain_unexpected_worker(slot_id, generation, identity)
                .is_ok();
            *directive = SupervisorDirective::ForceShutdown(
                "spawn reconciliation found a different live generation",
            );
            stop_failures.record(
                operation,
                FailureSubject::Worker(identity),
                "spawn rejection reported a different live generation".to_string(),
            );
            if retained {
                let Some(stop_operation) = operations.next() else {
                    return;
                };
                let intent = StopIntent {
                    operation: stop_operation,
                    expected: identity,
                    grace: Duration::ZERO,
                    exit: WorkerExit::Crash,
                };
                if let Err(error) = send_stop(intent, slots, stopping).await {
                    error.record(intent, stop_failures);
                }
            }
        }
        None => {
            let _ = pool.start_failed(slot_id, generation, FailedSpawnOwnership::Reaped);
        }
    }
}

struct StoppedEvent {
    operation: Option<OperationId>,
    identity: WorkerIdentity,
    exit: WorkerExit,
    result: Result<(), RuntimeError>,
    child_live: bool,
}

struct StoppedContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    slots: &'a BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    idle_since: &'a mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &'a mut BTreeMap<IdentityKey, StopIntent>,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
}

async fn handle_stopped<P>(event: StoppedEvent, context: StoppedContext<'_, P>) {
    let StoppedEvent {
        operation,
        identity,
        exit,
        result,
        child_live,
    } = event;
    let StoppedContext {
        pool,
        slots,
        idle_since,
        stopping,
        pending_spawns,
        stop_failures,
        operations,
    } = context;
    let matched_operation = operation.is_some_and(|operation| {
        stopping
            .get(&identity.into())
            .is_some_and(|intent| intent.operation == operation)
    });
    if matched_operation {
        stopping.remove(&identity.into());
    }
    if result.is_ok() || !child_live {
        if let Some(operation) = operation {
            stop_failures.resolve(operation);
        }
        idle_since.remove(&identity.slot_id());
        if let Ok(action) = try_record_exit(pool, identity, exit) {
            apply_exit(identity.slot_id(), action, pending_spawns, operations);
        }
        return;
    }
    let Err(error) = result else {
        return;
    };
    let Some(failed_operation) = operation.or_else(|| operations.next()) else {
        return;
    };
    stop_failures.record(
        failed_operation,
        FailureSubject::Worker(identity),
        error.to_string(),
    );
    if pool.control_snapshot().phase == ShutdownPhase::Running {
        let _ = pool.stop_failed(identity);
    }
    let retry = StopIntent {
        operation: failed_operation,
        expected: identity,
        grace: Duration::ZERO,
        exit,
    };
    if let Err(retry_error) = send_stop(retry, slots, stopping).await {
        retry_error.record(retry, stop_failures);
    }
}

fn handle_failed_spawn_reaped<P>(
    operation: OperationId,
    slot_id: u32,
    generation: NonZeroU64,
    result: Result<(), RuntimeError>,
    child_live: bool,
    pool: &mut WorkerPool<Work<P>>,
    stop_failures: &mut FailureLedger,
) {
    if result.is_ok() || !child_live {
        let _ = pool.failed_spawn_reaped(slot_id, generation);
        stop_failures.resolve(operation);
        return;
    }
    let Err(error) = result else {
        return;
    };
    let subject = retained_pid(pool, slot_id, generation).map_or(
        FailureSubject::FailedSpawn {
            slot_id,
            generation,
        },
        |pid| FailureSubject::Worker(WorkerIdentity::new(slot_id, generation, pid)),
    );
    stop_failures.record(operation, subject, error.to_string());
}

fn try_record_exit<P>(
    pool: &mut WorkerPool<Work<P>>,
    identity: WorkerIdentity,
    exit: WorkerExit,
) -> Result<ExitAction, crate::PoolError> {
    if pool.control_snapshot().phase == ShutdownPhase::Running {
        pool.worker_exited(identity, exit)
    } else {
        pool.worker_exited_during_shutdown(identity, exit)
    }
}

fn apply_exit(
    slot_id: u32,
    action: ExitAction,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
    operations: &mut OperationAllocator,
) {
    if let ExitAction::Restart { generation } = action {
        let Some(operation) = operations.next() else {
            return;
        };
        pending_spawns.insert(
            slot_id,
            SpawnIntent {
                operation,
                slot_id,
                generation,
                dispatched: false,
            },
        );
    }
}

fn retained_pid<P>(
    pool: &WorkerPool<Work<P>>,
    slot_id: u32,
    generation: NonZeroU64,
) -> Option<NonZeroU32> {
    pool.status()
        .find(|status| status.slot_id == slot_id && status.generation == generation)
        .and_then(|status| status.pid)
        .and_then(NonZeroU32::new)
}

fn flush_pending_spawns<P>(
    pool: &mut WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    stopping: &BTreeMap<IdentityKey, StopIntent>,
    pending: &mut BTreeMap<u32, SpawnIntent>,
) {
    let attempts = pending.values().copied().collect::<Vec<_>>();
    for intent in attempts {
        let slot_id = intent.slot_id;
        if intent.dispatched || stopping.keys().any(|identity| identity.slot_id == slot_id) {
            continue;
        }
        let Some(slot) = slots.get(&slot_id) else {
            pending.remove(&slot_id);
            let _ = pool.start_failed(slot_id, intent.generation, FailedSpawnOwnership::Reaped);
            continue;
        };
        match slot.try_send(SlotCommand::Spawn(intent)) {
            Ok(()) => {
                if let Some(pending) = pending.get_mut(&slot_id)
                    && pending.operation == intent.operation
                {
                    pending.dispatched = true;
                }
            }
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                pending.remove(&slot_id);
                let _ = pool.start_failed(slot_id, intent.generation, FailedSpawnOwnership::Reaped);
            }
        }
    }
}

fn prune_queued<P>(pool: &mut WorkerPool<Work<P>>) {
    let now = tokio::time::Instant::now();
    for job in
        pool.remove_queued_if(|job| *job.payload.cancel_tx.borrow() || now >= job.payload.deadline)
    {
        let error = if *job.payload.cancel_tx.borrow() {
            RuntimeError::RequestCancelled
        } else {
            RuntimeError::RequestTimeout
        };
        let _ = job.payload.completion.send(Err(error));
    }
}

fn fail_queued<P>(pool: &mut WorkerPool<Work<P>>) {
    for job in pool.abandon_queued() {
        let _ = job
            .payload
            .completion
            .send(Err(RuntimeError::WorkerUnavailable));
    }
}

async fn schedule<P: Serialize + Send + Sync + 'static>(
    pool: &mut WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    active_cancellations: &mut BTreeMap<u32, watch::Sender<bool>>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
) {
    let idle_slots = pool.idle_slots().collect::<Vec<_>>();
    for slot_id in idle_slots {
        let Ok(Some(lease)) = pool.lease_next(slot_id) else {
            break;
        };
        let cancellation = lease.job.payload.cancel_tx.clone();

        active_cancellations.insert(slot_id, cancellation);
        idle_since.remove(&slot_id);
        let expected = lease.worker;
        let command = SlotCommand::Run { expected, lease };
        let failure = match slots.get(&slot_id) {
            Some(slot) => slot.try_send(command).err().map(|error| error.into_inner()),
            None => Some(command),
        };
        if let Some(SlotCommand::Run { lease, .. }) = failure {
            active_cancellations.remove(&slot_id);
            idle_since.remove(&slot_id);
            let _ = pool.cleanup_pending(lease.worker, lease.job.request_id);
            let _ = pool.stop_failed(lease.worker);
            let _ = lease
                .job
                .payload
                .completion
                .send(Err(RuntimeError::WorkerUnavailable));
        }
    }
}

async fn recycle_expired_idle<P>(
    pool: &mut WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &mut BTreeMap<IdentityKey, StopIntent>,
    stop_failures: &mut FailureLedger,
    operations: &mut OperationAllocator,
    idle_timeout: Option<Duration>,
) {
    let Some(idle_timeout) = idle_timeout else {
        return;
    };
    if pool.control_snapshot().phase != ShutdownPhase::Running {
        return;
    }
    let expired = idle_since
        .iter()
        .filter(|(_, since)| since.elapsed() >= idle_timeout)
        .map(|(slot_id, since)| (*slot_id, since.elapsed()))
        .collect::<Vec<_>>();

    for (slot_id, idle_for) in expired {
        let status = pool
            .status()
            .find(|status| status.slot_id == slot_id)
            .cloned();
        let Some(status) = status else {
            continue;
        };
        let Some(pid) = status.pid.and_then(NonZeroU32::new) else {
            continue;
        };
        let identity = WorkerIdentity::new(slot_id, status.generation, pid);
        if pool.idle_expired(identity, idle_for).unwrap_or(false) {
            idle_since.remove(&slot_id);
            let Some(operation) = operations.next() else {
                return;
            };
            let intent = StopIntent {
                operation,
                expected: identity,
                grace: Duration::ZERO,
                exit: WorkerExit::Recycle,
            };
            if let Err(error) = send_stop(intent, slots, stopping).await {
                let _ = pool.stop_failed(identity);
                error.record(intent, stop_failures);
            }
        }
    }
}

async fn stop_live_slots<P>(
    pool: &WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    stopping: &mut BTreeMap<IdentityKey, StopIntent>,
    stop_failures: &mut FailureLedger,
    operations: &mut OperationAllocator,
    grace: Duration,
) {
    let identities = pool
        .status()
        .filter(|status| status.pid.is_some() && status.state != WorkerState::Leased)
        .filter_map(|status| {
            status
                .pid
                .and_then(NonZeroU32::new)
                .map(|pid| WorkerIdentity::new(status.slot_id, status.generation, pid))
        })
        .collect::<Vec<_>>();

    for identity in identities {
        let Some(operation) = operations.next() else {
            return;
        };
        let intent = StopIntent {
            operation,
            expected: identity,
            grace,
            exit: WorkerExit::Recycle,
        };
        if let Err(error) = send_stop(intent, slots, stopping).await {
            error.record(intent, stop_failures);
        }
    }
}

async fn send_stop<P>(
    intent: StopIntent,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    stopping: &mut BTreeMap<IdentityKey, StopIntent>,
) -> Result<(), StopSendError> {
    let key = IdentityKey::from(intent.expected);
    if stopping.contains_key(&key) {
        return Ok(());
    }

    let Some(slot) = slots.get(&intent.expected.slot_id()) else {
        return Err(StopSendError::Missing);
    };
    if let Err(error) = slot.try_send(SlotCommand::Stop {
        operation: intent.operation,
        expected: intent.expected,
        grace: intent.grace,
        exit: intent.exit,
    }) {
        return Err(match error {
            mpsc::error::TrySendError::Full(_) => StopSendError::Full,
            mpsc::error::TrySendError::Closed(_) => StopSendError::Closed,
        });
    }

    stopping.insert(key, intent);

    Ok(())
}

fn abandon_queued<P>(pool: &mut WorkerPool<Work<P>>, abandoned_request_ids: &mut Vec<u64>) {
    for job in pool.abandon_queued() {
        abandoned_request_ids.push(job.request_id);
        let _ = job
            .payload
            .completion
            .send(Err(RuntimeError::RequestCancelled));
    }
}

fn bootstrap_owned_children(
    ready: BTreeMap<u32, ChildWorker>,
    failed: Option<(u32, NonZeroU64, FailedSpawnChild)>,
) -> BTreeMap<u32, OwnedChild> {
    let mut children = ready
        .into_iter()
        .map(|(slot_id, child)| (slot_id, OwnedChild::Ready(child)))
        .collect::<BTreeMap<_, _>>();
    if let Some((slot_id, generation, child)) = failed {
        children.insert(
            slot_id,
            OwnedChild::Failed {
                operation: OperationId(0),
                generation,
                child,
            },
        );
    }
    children
}

async fn cleanup_bootstrap_pass(children: &mut BTreeMap<u32, OwnedChild>) {
    let mut reaped = Vec::new();
    for (&slot_id, child) in children.iter_mut() {
        if child.stop().await.is_ok() && !child.is_live() {
            reaped.push(slot_id);
        }
    }
    for slot_id in reaped {
        children.remove(&slot_id);
    }
}

async fn cleanup_bootstrap_children(mut children: BTreeMap<u32, OwnedChild>) {
    while !children.is_empty() {
        cleanup_bootstrap_pass(&mut children).await;
        if !children.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn host_status<P>(pool: &WorkerPool<P>) -> HostStatus {
    HostStatus {
        control: pool.control_snapshot(),
        workers: pool.status().cloned().collect(),
        queued: pool.queued(),
    }
}

fn publish_status<P>(status: &watch::Sender<HostStatus>, pool: &WorkerPool<P>) {
    status.send_replace(host_status(pool));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RestartPolicy;

    #[test]
    fn operation_allocator_never_reuses_terminal_identifier() {
        let mut operations = OperationAllocator {
            last: u64::MAX - 2,
            exhausted: false,
        };

        assert_eq!(operations.next(), Some(OperationId(u64::MAX - 1)));
        assert_eq!(operations.next(), None);
        assert_eq!(operations.next(), None);
        assert!(operations.is_exhausted());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_error_is_prompt_while_supervisor_retains_cleanup_ownership() {
        use crate::runtime::ProcessFaultControl;

        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_millis(20),
            Duration::from_secs(1),
            RestartPolicy::Never,
        )
        .expect("pool config");
        let faults = ProcessFaultControl::default();
        faults.fail_persistently(false, true, true);
        let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
            .expect("absolute command")
            .arg("30")
            .with_process_fault_control(&faults);
        let pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
        let (admission_tx, admission_rx) = mpsc::unbounded_channel();
        let (control_tx, control_rx) = mpsc::channel(1);
        let (status_tx, _status_rx) = watch::channel(host_status(&pool));
        let (ready_tx, ready_rx) = oneshot::channel();
        let supervisor = Supervisor {
            config,
            pool,
            commands: BTreeMap::from([(0, command)]),
            init: Arc::new(()),
            admission_rx,
            control_rx,
            status_tx,
            ready_tx,
            capacity: AdmissionCapacity::new(2),
        };
        let task = tokio::spawn(supervisor.launch());

        let startup = tokio::time::timeout(Duration::from_millis(250), ready_rx)
            .await
            .expect("startup result was prompt")
            .expect("startup channel remained owned");
        assert!(matches!(startup, Err(RuntimeError::StartupTimeout)));
        assert!(!task.is_finished());

        faults.release();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("cleanup completed after release")
            .expect("supervisor task joined");
        drop((admission_tx, control_tx));
    }

    #[cfg(unix)]
    struct TestRuntimeFixture {
        runtime: SupervisorRuntime<(), ()>,
        control: mpsc::Sender<ControlCommand>,
        admission: mpsc::UnboundedSender<AdmissionCommand<()>>,
        status: watch::Receiver<HostStatus>,
        aborts: Vec<tokio::task::AbortHandle>,
    }

    #[cfg(unix)]
    fn runtime_with_real_children(
        count: u32,
        faults: &crate::runtime::ProcessFaultControl,
    ) -> TestRuntimeFixture {
        use std::process::Stdio;

        let count = NonZeroU32::new(count).expect("nonzero test worker count");
        let config = PoolConfig::new(
            WorkerCount::Fixed(count),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::Never,
        )
        .expect("pool config");
        let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
            .expect("absolute command")
            .arg("30")
            .with_process_fault_control(faults);
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
        let (event_tx, event_rx) = mpsc::channel(count.get() as usize * 4);
        let mut slots = BTreeMap::new();
        let mut slot_tasks = JoinSet::new();
        let mut slot_owners = BTreeMap::new();
        let mut task_slots = HashMap::new();
        let mut aborts = Vec::new();
        for slot_id in 0..count.get() {
            let mut process = tokio::process::Command::new("/bin/sleep");
            process
                .arg("30")
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let child = ChildWorker::from_test_child(
                process.spawn().expect("sleep process"),
                slot_id,
                NonZeroU64::MIN,
                &command,
            )
            .expect("owned child");
            pool.mark_ready(child.identity()).expect("ready worker");
            let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
            let (slot_tx, slot_rx) = mpsc::channel(1);
            let task = slot_tasks.spawn(run_slot(
                slot_id,
                Arc::clone(&owner),
                command.clone(),
                Arc::new(()),
                Duration::from_secs(1),
                slot_rx,
                event_tx.clone(),
            ));
            task_slots.insert(task.id(), slot_id);
            aborts.push(task);
            slots.insert(slot_id, slot_tx);
            slot_owners.insert(slot_id, owner);
        }
        drop(event_tx);
        let (admission_tx, admission_rx) = mpsc::unbounded_channel();
        let (control_tx, control_rx) = mpsc::channel(8);
        let (status_tx, status_rx) = watch::channel(host_status(&pool));
        let runtime = SupervisorRuntime {
            config,
            pool,
            _init: std::marker::PhantomData,
            admission_rx,
            control_rx,
            event_rx,
            status_tx,
            capacity: AdmissionCapacity::new(count.get() as usize + 1),
            slots,
            slot_tasks,
            slot_owners,
            task_slots,
            next_request_id: 0,
            operations: OperationAllocator::default(),
            active_cancellations: BTreeMap::new(),
            idle_since: (0..count.get())
                .map(|slot_id| (slot_id, tokio::time::Instant::now()))
                .collect(),
            stopping: BTreeMap::new(),
            pending_spawns: BTreeMap::new(),
            stop_failures: FailureLedger::default(),
            retained_exits: BTreeMap::new(),
            retained_failure_ops: BTreeMap::new(),
            shutdown_started: None,
            shutdown_waiters: Vec::new(),
            completed_shutdown: None,
            abandoned_request_ids: Vec::new(),
            ticker: tokio::time::interval(Duration::from_millis(5)),
            admission_open: true,
            control_open: true,
            event_open: true,
        };
        TestRuntimeFixture {
            runtime,
            control: control_tx,
            admission: admission_tx,
            status: status_rx,
            aborts,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn join_error_recovers_exact_owner_before_terminal_completion() {
        let faults = crate::runtime::ProcessFaultControl::default();
        let fixture = runtime_with_real_children(1, &faults);
        let mut runtime = fixture.runtime;
        fixture.aborts[0].abort();
        let joined = runtime.slot_tasks.join_next_with_id().await;
        runtime.handle_joined_slot(joined).await;
        runtime.maintain_runtime().await;

        assert!(!runtime.pool.has_owned_workers());
        assert!(runtime.slot_owners.is_empty());
        assert_eq!(
            runtime.pool.control_snapshot().phase,
            ShutdownPhase::Stopped
        );
        assert!(matches!(
            runtime.completed_shutdown,
            Some(ShutdownCompletion::Failure(_))
        ));
        drop((fixture.control, fixture.admission));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wait_stopped_remains_pending_until_failed_reap_is_retried() {
        let faults = crate::runtime::ProcessFaultControl::default();
        faults.fail_persistently(false, true, true);
        let fixture = runtime_with_real_children(1, &faults);
        let task = tokio::spawn(fixture.runtime.run());
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        fixture
            .control
            .send(ControlCommand::RequestShutdown {
                request: ShutdownRequest::forced(None),
                result: shutdown_tx,
            })
            .await
            .expect("shutdown command");
        shutdown_rx
            .await
            .expect("shutdown response")
            .expect("shutdown");
        let (waiter, mut completion) = oneshot::channel();
        fixture
            .control
            .send(ControlCommand::WaitStopped(waiter))
            .await
            .expect("wait command");
        assert!(
            tokio::time::timeout(Duration::from_millis(75), &mut completion)
                .await
                .is_err()
        );

        faults.release();
        let outcome = tokio::time::timeout(Duration::from_secs(1), completion)
            .await
            .expect("completion after reap")
            .expect("wait channel")
            .expect("transient cleanup failure resolved");
        assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);
        assert_eq!(
            fixture.status.borrow().control.phase,
            ShutdownPhase::Stopped
        );
        drop((fixture.control, fixture.admission));
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("runtime exit")
            .expect("runtime task");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn allocator_exhaustion_reaps_all_owned_slots_before_failure_completion() {
        let faults = crate::runtime::ProcessFaultControl::default();
        let fixture = runtime_with_real_children(2, &faults);
        let mut runtime = fixture.runtime;
        runtime.operations = OperationAllocator {
            last: u64::MAX - 2,
            exhausted: false,
        };
        let task = tokio::spawn(runtime.run());
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        fixture
            .control
            .send(ControlCommand::RequestShutdown {
                request: ShutdownRequest::forced(None),
                result: shutdown_tx,
            })
            .await
            .expect("shutdown command");
        shutdown_rx
            .await
            .expect("shutdown response")
            .expect("shutdown");
        let (waiter, completion) = oneshot::channel();
        fixture
            .control
            .send(ControlCommand::WaitStopped(waiter))
            .await
            .expect("wait command");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), completion)
                .await
                .expect("terminal completion")
                .expect("wait channel"),
            Err(RuntimeError::StopFailures(failures))
                if failures.iter().any(|(_, message)| message.contains("identifier space exhausted"))
        ));
        assert_eq!(
            fixture.status.borrow().control.phase,
            ShutdownPhase::Stopped
        );
        drop((fixture.control, fixture.admission));
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("runtime exit")
            .expect("runtime task");
    }

    #[test]
    fn unavailable_worker_reduces_capacity_before_released_permits_can_be_reused() {
        let capacity = AdmissionCapacity::new(3);
        let first = capacity.try_acquire().expect("first permit");
        let second = capacity.try_acquire().expect("second permit");
        let third = capacity.try_acquire().expect("third permit");

        capacity.reconcile(1);
        drop(first);
        assert!(matches!(
            capacity.try_acquire(),
            Err(RuntimeError::Admission(crate::AdmissionError::QueueFull))
        ));
        drop(second);
        let replacement = capacity.try_acquire().expect("adjusted capacity");
        drop(third);
        drop(replacement);
    }

    #[test]
    fn request_deadline_overflow_releases_admission_permit() {
        let capacity = AdmissionCapacity::new(1);

        assert!(matches!(
            reserve_admission(&capacity, Duration::MAX),
            Err(RuntimeError::DeadlineOverflow(crate::TimeoutPhase::Request))
        ));
        assert!(capacity.try_acquire().is_ok());
    }

    #[test]
    fn stale_run_identity_is_rejected() {
        let current =
            WorkerIdentity::new(0, NonZeroU64::new(2).expect("generation"), NonZeroU32::MIN);
        let stale = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);

        assert!(!matches_expected_identity(Some(current), stale));
    }

    #[test]
    fn stale_stop_identity_is_rejected() {
        let current =
            WorkerIdentity::new(0, NonZeroU64::new(2).expect("generation"), NonZeroU32::MIN);
        let stale = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);

        assert!(!matches_expected_identity(Some(current), stale));
    }

    #[tokio::test]
    async fn stale_stop_rejection_never_mutates_or_commands_replacement() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::OnCrash,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        let stale = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        pool.mark_ready(stale).expect("initial ready");
        let ExitAction::Restart { generation } = pool
            .worker_exited(stale, WorkerExit::Crash)
            .expect("initial exit")
        else {
            panic!("crashed worker did not restart");
        };
        let replacement =
            WorkerIdentity::new(0, generation, NonZeroU32::new(2).expect("replacement pid"));
        pool.mark_ready(replacement).expect("replacement ready");
        let (slot, mut commands) = mpsc::channel(1);
        let slots = BTreeMap::from([(0, slot)]);
        let intent = StopIntent {
            operation: OperationId(1),
            expected: stale,
            grace: Duration::ZERO,
            exit: WorkerExit::Crash,
        };
        let mut stopping = BTreeMap::from([(stale.into(), intent)]);
        let mut cancellations = BTreeMap::new();
        let mut idle_since = BTreeMap::new();
        let mut pending_spawns = BTreeMap::new();
        let mut failures = FailureLedger::default();
        let mut operations = OperationAllocator::default();

        handle_slot_event::<()>(
            SlotEvent::StopRejected {
                operation: intent.operation,
                expected: stale,
                actual: Some(replacement),
            },
            SlotEventContext {
                pool: &mut pool,
                slots: &slots,
                active_cancellations: &mut cancellations,
                idle_since: &mut idle_since,
                stopping: &mut stopping,
                pending_spawns: &mut pending_spawns,
                stop_failures: &mut failures,
                operations: &mut operations,
            },
        )
        .await;

        let status = pool.status().next().expect("replacement status");
        assert_eq!(status.generation, replacement.generation());
        assert_eq!(status.pid, Some(replacement.pid().get()));
        assert_eq!(status.state, WorkerState::Idle);
        assert!(commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn stale_run_rejection_never_mutates_replacement() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::OnCrash,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        let stale = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        pool.mark_ready(stale).expect("initial ready");
        let ExitAction::Restart { generation } = pool
            .worker_exited(stale, WorkerExit::Crash)
            .expect("initial exit")
        else {
            panic!("crashed worker did not restart");
        };
        let replacement =
            WorkerIdentity::new(0, generation, NonZeroU32::new(2).expect("replacement pid"));
        pool.mark_ready(replacement).expect("replacement ready");
        let capacity = AdmissionCapacity::new(1);
        let permit = capacity.try_acquire().expect("admission permit");
        let (frames, _frame_rx) = mpsc::channel(1);
        let (cancel_tx, cancelled) = watch::channel(false);
        let (completion, completed) = oneshot::channel();
        let lease = Lease {
            worker: stale,
            job: Job {
                request_id: 7,
                payload: Work {
                    payload: (),
                    frames,
                    cancel_tx,
                    cancelled,
                    completion,
                    _permit: permit,
                    deadline: tokio::time::Instant::now() + Duration::from_secs(1),
                },
            },
        };
        let slots = BTreeMap::new();
        let mut stopping = BTreeMap::new();
        let mut cancellations = BTreeMap::new();
        let mut idle_since = BTreeMap::new();
        let mut pending_spawns = BTreeMap::new();
        let mut failures = FailureLedger::default();
        let mut operations = OperationAllocator::default();

        handle_slot_event(
            SlotEvent::RunRejected {
                expected: stale,
                actual: Some(replacement),
                lease,
            },
            SlotEventContext {
                pool: &mut pool,
                slots: &slots,
                active_cancellations: &mut cancellations,
                idle_since: &mut idle_since,
                stopping: &mut stopping,
                pending_spawns: &mut pending_spawns,
                stop_failures: &mut failures,
                operations: &mut operations,
            },
        )
        .await;

        assert!(matches!(
            completed.await,
            Ok(Err(RuntimeError::WorkerUnavailable))
        ));
        let status = pool.status().next().expect("replacement status");
        assert_eq!(status.generation, replacement.generation());
        assert_eq!(status.pid, Some(replacement.pid().get()));
        assert_eq!(status.state, WorkerState::Idle);
    }

    #[tokio::test]
    async fn stale_spawn_rejection_never_mutates_replacement() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::OnCrash,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        let initial = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        pool.mark_ready(initial).expect("initial ready");
        let ExitAction::Restart { generation } = pool
            .worker_exited(initial, WorkerExit::Crash)
            .expect("initial exit")
        else {
            panic!("crashed worker did not restart");
        };
        let replacement =
            WorkerIdentity::new(0, generation, NonZeroU32::new(2).expect("replacement pid"));
        pool.mark_ready(replacement).expect("replacement ready");
        let slots = BTreeMap::new();
        let pending = SpawnIntent {
            operation: OperationId(2),
            slot_id: 0,
            generation,
            dispatched: true,
        };
        let mut pending_spawns = BTreeMap::from([(0, pending)]);
        let mut stopping = BTreeMap::new();
        let mut cancellations = BTreeMap::new();
        let mut idle_since = BTreeMap::new();
        let mut failures = FailureLedger::default();
        let mut operations = OperationAllocator::default();

        handle_slot_event::<()>(
            SlotEvent::SpawnRejected {
                operation: OperationId(1),
                slot_id: 0,
                generation,
                actual: Some(replacement),
            },
            SlotEventContext {
                pool: &mut pool,
                slots: &slots,
                active_cancellations: &mut cancellations,
                idle_since: &mut idle_since,
                stopping: &mut stopping,
                pending_spawns: &mut pending_spawns,
                stop_failures: &mut failures,
                operations: &mut operations,
            },
        )
        .await;

        let status = pool.status().next().expect("replacement status");
        assert_eq!(status.generation, replacement.generation());
        assert_eq!(status.pid, Some(replacement.pid().get()));
        assert_eq!(status.state, WorkerState::Idle);
        assert_eq!(
            pending_spawns.get(&0).map(|intent| intent.operation),
            Some(OperationId(2))
        );
    }

    #[tokio::test]
    async fn matching_spawn_rejection_preserves_and_reconciles_actual_child() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::OnCrash,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        let initial = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        pool.mark_ready(initial).expect("initial ready");
        let ExitAction::Restart { generation } = pool
            .worker_exited(initial, WorkerExit::Crash)
            .expect("initial exit")
        else {
            panic!("crashed worker did not restart");
        };
        let actual = WorkerIdentity::new(0, generation, NonZeroU32::new(2).expect("actual pid"));
        let intent = SpawnIntent {
            operation: OperationId(1),
            slot_id: 0,
            generation,
            dispatched: true,
        };
        let mut pending_spawns = BTreeMap::from([(0, intent)]);
        let (slot, mut commands) = mpsc::channel(1);
        let slots = BTreeMap::from([(0, slot)]);
        let mut stopping = BTreeMap::new();
        let mut cancellations = BTreeMap::new();
        let mut idle_since = BTreeMap::new();
        let mut failures = FailureLedger::default();
        let mut operations = OperationAllocator::default();

        handle_slot_event::<()>(
            SlotEvent::SpawnRejected {
                operation: intent.operation,
                slot_id: 0,
                generation,
                actual: Some(actual),
            },
            SlotEventContext {
                pool: &mut pool,
                slots: &slots,
                active_cancellations: &mut cancellations,
                idle_since: &mut idle_since,
                stopping: &mut stopping,
                pending_spawns: &mut pending_spawns,
                stop_failures: &mut failures,
                operations: &mut operations,
            },
        )
        .await;

        let status = pool.status().next().expect("retained status");
        assert_eq!(status.generation, generation);
        assert_eq!(status.pid, Some(actual.pid().get()));
        assert_eq!(status.state, WorkerState::Unavailable);
        assert!(pending_spawns.is_empty());
        assert!(matches!(
            commands.recv().await,
            Some(SlotCommand::Stop { expected, .. }) if expected == actual
        ));
    }

    #[tokio::test]
    async fn matching_spawn_rejection_reconciles_different_live_generation() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::OnCrash,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config.clone()).expect("fixed pool");
        let initial = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        pool.mark_ready(initial).expect("initial ready");
        let ExitAction::Restart { generation } = pool
            .worker_exited(initial, WorkerExit::Crash)
            .expect("initial exit")
        else {
            panic!("crashed worker did not restart");
        };
        let actual =
            WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(2).expect("actual pid"));
        let intent = SpawnIntent {
            operation: OperationId(1),
            slot_id: 0,
            generation,
            dispatched: true,
        };
        let pending_spawns = BTreeMap::from([(0, intent)]);
        let (slot, mut commands) = mpsc::channel(1);
        let slots = BTreeMap::from([(0, slot)]);
        let stopping = BTreeMap::new();
        let cancellations = BTreeMap::new();
        let idle_since = BTreeMap::new();
        let failures = FailureLedger::default();
        let operations = OperationAllocator {
            last: intent.operation.0,
            exhausted: false,
        };

        let (_admission_tx, admission_rx) = mpsc::unbounded_channel();
        let (_control_tx, control_rx) = mpsc::channel(1);
        let (_event_tx, event_rx) = mpsc::channel(1);
        let (status_tx, _status_rx) = watch::channel(host_status(&pool));
        let mut runtime = SupervisorRuntime::<(), ()> {
            config,
            pool,
            _init: std::marker::PhantomData,
            admission_rx,
            control_rx,
            event_rx,
            status_tx,
            capacity: AdmissionCapacity::new(1),
            slots,
            slot_tasks: JoinSet::new(),
            slot_owners: BTreeMap::new(),
            task_slots: HashMap::new(),
            next_request_id: 0,
            operations,
            active_cancellations: cancellations,
            idle_since,
            stopping,
            pending_spawns,
            stop_failures: failures,
            retained_exits: BTreeMap::new(),
            retained_failure_ops: BTreeMap::new(),
            shutdown_started: None,
            shutdown_waiters: Vec::new(),
            completed_shutdown: None,
            abandoned_request_ids: Vec::new(),
            ticker: tokio::time::interval(Duration::from_millis(5)),
            admission_open: true,
            control_open: true,
            event_open: true,
        };

        runtime
            .handle_slot_event(SlotEvent::SpawnRejected {
                operation: intent.operation,
                slot_id: 0,
                generation,
                actual: Some(actual),
            })
            .await;

        let status = runtime.pool.status().next().expect("retained status");
        assert_eq!(status.generation, actual.generation());
        assert_eq!(status.pid, Some(actual.pid().get()));
        assert_eq!(status.state, WorkerState::Unavailable);
        assert!(runtime.shutdown_started.is_some());
        assert_eq!(runtime.pool.control_snapshot().phase, ShutdownPhase::Forced);
        assert_eq!(runtime.pool.queued(), 0);
        assert!(runtime.pending_spawns.is_empty());
        assert!(matches!(
            commands.recv().await,
            Some(SlotCommand::Stop { expected, .. }) if expected == actual
        ));

        runtime
            .handle_slot_event(SlotEvent::Exited {
                identity: actual,
                exit: WorkerExit::Crash,
            })
            .await;
        runtime.maintain_runtime().await;

        assert_eq!(
            runtime.pool.control_snapshot().phase,
            ShutdownPhase::Stopped
        );
        assert!(matches!(
            runtime.completed_shutdown,
            Some(ShutdownCompletion::Failure(_))
        ));
    }

    #[tokio::test]
    async fn confirmed_exact_exit_resolves_prior_stop_failure() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::Never,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        pool.mark_ready(identity).expect("ready worker");
        let operation = OperationId(7);
        let intent = StopIntent {
            operation,
            expected: identity,
            grace: Duration::ZERO,
            exit: WorkerExit::Crash,
        };
        let mut stopping = BTreeMap::from([(identity.into(), intent)]);
        let mut failures = FailureLedger::default();
        failures.record(
            operation,
            FailureSubject::Worker(identity),
            "prior stop failed".to_string(),
        );
        let slots = BTreeMap::new();
        let mut cancellations = BTreeMap::new();
        let mut idle_since = BTreeMap::new();
        let mut pending_spawns = BTreeMap::new();
        let mut operations = OperationAllocator::default();

        handle_slot_event::<()>(
            SlotEvent::Exited {
                identity,
                exit: WorkerExit::Crash,
            },
            SlotEventContext {
                pool: &mut pool,
                slots: &slots,
                active_cancellations: &mut cancellations,
                idle_since: &mut idle_since,
                stopping: &mut stopping,
                pending_spawns: &mut pending_spawns,
                stop_failures: &mut failures,
                operations: &mut operations,
            },
        )
        .await;

        assert!(stopping.is_empty());
        assert!(failures.is_empty());
        assert!(failures.public_failures().is_empty());
        assert_eq!(
            pool.status().next().expect("stopped worker").state,
            WorkerState::Dead
        );
    }

    #[tokio::test]
    async fn failed_spawn_cleanup_success_resolves_only_its_operation() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::Never,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        pool.start_failed(0, NonZeroU64::MIN, FailedSpawnOwnership::Retained(None))
            .expect("retained failed spawn");
        let slots = BTreeMap::new();
        let mut stopping = BTreeMap::new();
        let mut cancellations = BTreeMap::new();
        let mut idle_since = BTreeMap::new();
        let mut pending_spawns = BTreeMap::new();
        let unrelated = OperationId(8);
        let cleanup = OperationId(9);
        let synthetic = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        let mut failures = FailureLedger::default();
        failures.record(
            unrelated,
            FailureSubject::SlotTask(u32::MAX),
            "unrelated".to_string(),
        );
        failures.record(
            cleanup,
            FailureSubject::Worker(synthetic),
            "cleanup".to_string(),
        );
        let mut operations = OperationAllocator::default();

        handle_slot_event::<()>(
            SlotEvent::FailedSpawnReaped {
                operation: cleanup,
                slot_id: 0,
                generation: NonZeroU64::MIN,
                result: Ok(()),
                child_live: false,
            },
            SlotEventContext {
                pool: &mut pool,
                slots: &slots,
                active_cancellations: &mut cancellations,
                idle_since: &mut idle_since,
                stopping: &mut stopping,
                pending_spawns: &mut pending_spawns,
                stop_failures: &mut failures,
                operations: &mut operations,
            },
        )
        .await;

        assert_eq!(pool.status().next().expect("slot").state, WorkerState::Dead);
        assert!(
            failures
                .0
                .values()
                .any(|failure| failure.operation == unrelated)
        );
        assert!(
            !failures
                .0
                .values()
                .any(|failure| failure.operation == cleanup)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_event_channel_returns_live_child_after_cleanup_failure() {
        use std::process::Stdio;

        let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
            .expect("absolute command")
            .arg("30")
            .with_process_failures(0, 1, 1);
        let mut process = tokio::process::Command::new("/bin/sleep");
        process
            .arg("30")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = process.spawn().expect("sleep process");
        let child =
            ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("owned child");
        let identity = child.identity();
        let (commands, command_rx) = mpsc::channel::<SlotCommand<()>>(1);
        let (events, event_rx) = mpsc::channel::<SlotEvent<()>>(1);
        drop(event_rx);
        commands
            .send(SlotCommand::Stop {
                operation: OperationId(1),
                expected: identity,
                grace: Duration::ZERO,
                exit: WorkerExit::Crash,
            })
            .await
            .expect("stop command");
        let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
        let exit = run_slot(
            0,
            owner,
            command,
            Arc::new(()),
            Duration::from_secs(1),
            command_rx,
            events,
        )
        .await;

        assert_eq!(exit.identity, Some(identity));
        assert!(exit.cleanup.is_err());
        let mut retained = exit.retained.expect("live child returned to supervisor");
        assert!(retained.is_live());
        retained.stop().await.expect("retry reaps exact child");
        assert!(!retained.is_live());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn actor_panic_returns_live_child_until_confirmed_reap() {
        use std::process::Stdio;

        let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
            .expect("absolute command")
            .arg("30")
            .with_process_failures(0, 0, 1);
        let mut process = tokio::process::Command::new("/bin/sleep");
        process
            .arg("30")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = process.spawn().expect("sleep process");
        let child =
            ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("owned child");
        let identity = child.identity();
        let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
        let (commands, command_rx) = mpsc::channel::<SlotCommand<()>>(1);
        let (events, _event_rx) = mpsc::channel::<SlotEvent<()>>(1);
        commands
            .send(SlotCommand::Panic)
            .await
            .expect("panic command");

        let exit = run_slot(
            0,
            owner,
            command,
            Arc::new(()),
            Duration::from_secs(1),
            command_rx,
            events,
        )
        .await;

        assert_eq!(exit.identity, Some(identity));
        assert!(exit.actor_failure.is_some());
        assert!(exit.cleanup.is_err());
        let mut retained = exit.retained.expect("panic retained exact child");
        assert!(retained.is_live());
        retained.stop().await.expect("retry confirms reap");
        assert!(!retained.is_live());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn actor_cancellation_leaves_child_in_supervisor_owner() {
        use std::process::Stdio;

        let command = WorkerCommand::new(std::path::PathBuf::from("/bin/sleep"))
            .expect("absolute command")
            .arg("30");
        let mut process = tokio::process::Command::new("/bin/sleep");
        process
            .arg("30")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = process.spawn().expect("sleep process");
        let child =
            ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("owned child");
        let identity = child.identity();
        let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
        let (_commands, command_rx) = mpsc::channel::<SlotCommand<()>>(1);
        let (events, _event_rx) = mpsc::channel::<SlotEvent<()>>(1);
        let task = tokio::spawn(run_slot(
            0,
            Arc::clone(&owner),
            command,
            Arc::new(()),
            Duration::from_secs(1),
            command_rx,
            events,
        ));
        tokio::task::yield_now().await;
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));

        let mut child = owner.lock().await;
        let retained = child.as_mut().expect("supervisor retained child");
        assert_eq!(retained.identity(), Some(identity));
        assert!(retained.is_live());
        retained.stop().await.expect("supervisor confirms reap");
        assert!(!retained.is_live());
    }

    #[tokio::test]
    async fn full_stop_channel_remains_retryable() {
        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        let (sender, mut receiver) = mpsc::channel::<SlotCommand<()>>(1);
        sender
            .try_send(SlotCommand::Stop {
                operation: OperationId(99),
                expected: identity,
                grace: Duration::ZERO,
                exit: WorkerExit::Recycle,
            })
            .expect("fill channel");
        let slots = BTreeMap::from([(0, sender)]);
        let mut stopping = BTreeMap::new();
        let intent = StopIntent {
            operation: OperationId(1),
            expected: identity,
            grace: Duration::ZERO,
            exit: WorkerExit::Recycle,
        };

        assert!(matches!(
            send_stop(intent, &slots, &mut stopping).await,
            Err(StopSendError::Full)
        ));
        assert!(!stopping.contains_key(&identity.into()));
        receiver.recv().await.expect("filled command");
        send_stop(intent, &slots, &mut stopping)
            .await
            .expect("retry");
        assert_eq!(
            stopping
                .get(&identity.into())
                .map(|intent| intent.operation),
            Some(OperationId(1))
        );
    }

    #[tokio::test]
    async fn closed_stop_channel_records_one_terminal_failure_without_stranding_retry_state() {
        let identity = WorkerIdentity::new(2, NonZeroU64::MIN, NonZeroU32::MIN);
        let (sender, receiver) = mpsc::channel::<SlotCommand<()>>(1);
        drop(receiver);
        let slots = BTreeMap::from([(2, sender)]);
        let mut stopping = BTreeMap::new();
        let mut failures = FailureLedger::default();

        for operation in 1..=2 {
            let intent = StopIntent {
                operation: OperationId(operation),
                expected: identity,
                grace: Duration::ZERO,
                exit: WorkerExit::Recycle,
            };
            let error = send_stop(intent, &slots, &mut stopping)
                .await
                .expect_err("closed channel");
            error.record(intent, &mut failures);
            assert!(!stopping.contains_key(&identity.into()));
        }
        assert_eq!(failures.0.len(), 1);
        let failure = failures.0.values().next().expect("deduplicated failure");
        assert_eq!(failure.operation, OperationId(2));
        assert_eq!(failure.subject, FailureSubject::Worker(identity));
    }

    #[tokio::test]
    async fn full_spawn_channel_remains_pending_until_capacity_returns() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::Never,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        let (sender, mut receiver) = mpsc::channel(1);
        sender
            .try_send(SlotCommand::Stop {
                operation: OperationId(99),
                expected: identity,
                grace: Duration::ZERO,
                exit: WorkerExit::Recycle,
            })
            .expect("fill slot mailbox");
        let slots = BTreeMap::from([(0, sender)]);
        let generation = NonZeroU64::new(2).expect("generation");
        let intent = SpawnIntent {
            operation: OperationId(1),
            slot_id: 0,
            generation,
            dispatched: false,
        };
        let mut pending = BTreeMap::from([(0, intent)]);

        flush_pending_spawns(&mut pool, &slots, &BTreeMap::new(), &mut pending);
        assert!(!pending.get(&0).expect("pending spawn").dispatched);
        receiver.recv().await.expect("filled command");
        flush_pending_spawns(&mut pool, &slots, &BTreeMap::new(), &mut pending);

        assert!(pending.get(&0).expect("in-flight spawn").dispatched);
        assert!(matches!(
            receiver.recv().await,
            Some(SlotCommand::Spawn(actual)) if actual.operation == intent.operation && actual.generation == generation
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_deadline_overflow_precedes_process_spawn() {
        let command =
            WorkerCommand::new(std::path::PathBuf::from("/bin/true")).expect("absolute command");
        let failure =
            match ChildWorker::spawn(&command, 0, NonZeroU64::MIN, (), Duration::MAX).await {
                Ok(_) => panic!("deadline overflow accepted"),
                Err(failure) => failure,
            };
        let (error, retained) = failure.into_parts();

        assert!(matches!(
            error,
            RuntimeError::DeadlineOverflow(crate::TimeoutPhase::Startup)
        ));
        assert!(retained.is_none());
    }

    #[tokio::test]
    async fn failed_shutdown_completion_is_stable_for_every_waiter() {
        let completion = ShutdownCompletion::Failure(vec![(4, "stop failed".to_string())]);
        for _ in 0..2 {
            let (sender, receiver) = oneshot::channel();
            completion.send(sender);
            assert!(matches!(
                receiver.await.expect("completion"),
                Err(RuntimeError::StopFailures(failures)) if failures == vec![(4, "stop failed".to_string())]
            ));
        }
    }

    #[tokio::test]
    async fn failed_shutdown_finalizes_after_later_successful_reap() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::Never,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        pool.mark_ready(identity).expect("ready worker");
        pool.request_shutdown(ShutdownRequest::forced(None))
            .expect("forced shutdown");

        let failures = vec![(0, "stop failed".to_string())];
        let mut failure_ledger = FailureLedger::default();
        failure_ledger.record(
            OperationId(1),
            FailureSubject::Worker(identity),
            "stop failed".to_string(),
        );
        let mut completion = None;
        pool.worker_exited_during_shutdown(identity, WorkerExit::Clean)
            .expect("later successful reap");
        let mut waiters = Vec::new();
        let mut abandoned_request_ids = Vec::new();
        let snapshot = finalize_shutdown_lifecycle(&mut pool, &mut abandoned_request_ids);
        publish_terminal_shutdown(
            snapshot,
            &mut completion,
            &mut waiters,
            &abandoned_request_ids,
            &failure_ledger,
        );

        assert_eq!(pool.control_snapshot().phase, ShutdownPhase::Stopped);
        for _ in 0..2 {
            let (sender, receiver) = oneshot::channel();
            completion.as_ref().expect("completion").send(sender);
            assert!(matches!(
                receiver.await.expect("completion"),
                Err(RuntimeError::StopFailures(actual)) if actual == failures
            ));
        }
    }

    #[tokio::test]
    async fn graceful_shutdown_publishes_after_control_already_reaches_stopped() {
        let config = PoolConfig::new(
            WorkerCount::Fixed(NonZeroU32::MIN),
            NonZeroU32::MIN,
            NonZeroU32::MIN,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
            RestartPolicy::Never,
        )
        .expect("pool config");
        let mut pool = WorkerPool::<Work<()>>::from_fixed(config).expect("fixed pool");
        let identity = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN);
        pool.mark_ready(identity).expect("ready worker");
        pool.request_shutdown(ShutdownRequest::graceful(None, None, None).expect("shutdown"))
            .expect("graceful shutdown");
        pool.worker_exited_during_shutdown(identity, WorkerExit::Clean)
            .expect("worker reap");

        assert_eq!(
            pool.advance_shutdown(Duration::ZERO).phase,
            ShutdownPhase::Stopped
        );

        let mut completion = None;
        let (waiter, receiver) = oneshot::channel();
        let mut waiters = vec![waiter];
        let mut abandoned_request_ids = Vec::new();
        let snapshot = finalize_shutdown_lifecycle(&mut pool, &mut abandoned_request_ids);
        publish_terminal_shutdown(
            snapshot,
            &mut completion,
            &mut waiters,
            &abandoned_request_ids,
            &FailureLedger::default(),
        );

        assert!(matches!(
            receiver.await.expect("completion"),
            Ok(ShutdownOutcome { snapshot, abandoned_request_ids })
                if snapshot.phase == ShutdownPhase::Stopped && abandoned_request_ids.is_empty()
        ));
        assert!(matches!(completion, Some(ShutdownCompletion::Success(_))));
    }
}
