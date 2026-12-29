//! The supervisor: single owner of pool state, slot tasks, and shutdown.
//!
//! One `run_supervisor` task per `HostRuntime`. It owns the `WorkerPool`
//! ledger and a `JoinSet` of per-slot tasks, and reduces everything —
//! admission commands, slot events, control commands, shutdown phases —
//! in one select loop, so pool state never needs a lock.
//!
//! ```text
//! admission (mpsc) ──┐
//! slot events (mpsc) ─┼──► supervisor select loop ──► SlotCommand (mpsc, cap 1) per slot
//! control (mpsc)    ──┘            │                  watch: ShutdownSnapshot
//!                                  └── JoinSet<SlotExit> reaps slot tasks
//! ```
//!
//! Failure handling is intent-based: stops and spawns carry `OperationId`s
//! (spawn intents tracked in `pending_spawns`), and the `FailureLedger`
//! records the ones that FAIL until a later success resolves them —
//! shutdown reports success only once the ledger is empty and every slot
//! has drained.

use std::collections::{BTreeMap, HashMap};
use std::num::{NonZeroU32, NonZeroU64};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use super::slot::{
    OwnedChild, SharedChild, SlotCommand, SlotEvent, SlotExit, StartLimits,
    TRACE_CONFIGURATION_TIMEOUT, finish_slot, run_slot,
};
use super::{
    AdmissionCapacity, AdmissionCommand, BackgroundFailures, Cancellation, Drain,
    ShutdownCompletion, ShutdownOutcome, TraceConfiguration, TracePatterns, Work, cancel_request,
    startup_canceled,
};
use crate::access::AccessObserver;
use crate::pool::{
    CompletionAction, ConfigurationFailureAction, ExitAction, Job, Lease, WorkerPool,
    WorkerStopReason,
};
use crate::roll::{RollError, RollOutcome, RollRequest};
use crate::runtime::{
    ChildWorker, FailedSpawnChild, RuntimeError, WorkerCommand, WorkerTraceConfigurator,
    exit_fields,
};
use crate::status::{HostSnapshotOrigin, HostSnapshotPublication};
use crate::stream::StreamHub;
use crate::traced_slots::TracedSlots;
use crate::worker_memory::{
    MemorySampler, MemorySamplerFailure, MemorySamplerPoll, MemorySamplerRequestStatus,
    MemorySamplerShutdown, SystemWorkerMemoryProbe, WorkerMemoryObservation,
    WorkerMemoryUnavailableReason,
};
#[cfg(unix)]
use crate::worker_template::WorkerTemplate;
use crate::{
    FactPublisher, HostFact, HostSnapshot, HostSnapshotCursor, HostSnapshotUnavailable, PoolConfig,
    PoolError, ResolverBuildError, ServeResolver, ShutdownPhase, ShutdownRequest, ShutdownSnapshot,
    WorkerState,
};
use ripht_php_protocol::{FrameBytes, HostDecision, HostRefusal, WorkerIdentity};

// Retry cadence for stopping a worker that still holds a retained exit —
// the slot must confirm the reap before shutdown can complete.
const RETAINED_RETRY_DELAY: Duration = Duration::from_millis(100);
// Pauses between attempts to reap the workers of a start that failed: the
// first is short, and each attempt that reaps none doubles the next.
const BOOTSTRAP_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(100);
const BOOTSTRAP_RETRY_MAX_DELAY: Duration = Duration::from_secs(1);
const MEMORY_SAMPLER_RETRY_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug)]
enum StopSendError {
    Closed,
    Missing,
}

impl StopSendError {
    fn record(self, intent: StopIntent, failures: &mut FailureLedger) {
        let message = match self {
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

/// Which host phases a [`ControlCommand::RequestShutdown`] may act in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShutdownScope {
    /// Begins shutdown or tightens one already under way: the operator's request.
    Any,
    /// Begins shutdown only from `Running`.
    ///
    /// In every later phase the request changes nothing, so the reason and the
    /// deadlines stay as the first request left them, and the response carries
    /// the current control state. A drain requested from PHP uses this so it
    /// cannot shorten an operator's deadlines.
    WhileRunning,
}

pub(super) enum ControlCommand {
    ConfigureTrace {
        selection: TracePatterns,
        result: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    RequestShutdown {
        request: ShutdownRequest,
        scope: ShutdownScope,
        result: oneshot::Sender<Result<ShutdownSnapshot, RuntimeError>>,
    },
    WaitStopped(oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>),
    /// A running request asks to replace the worker it is running on.
    ///
    /// Handled without an await: the reducer only sets a flag on the pool, and
    /// the worker is stopped after the request completes, by the same path as
    /// any other recycle. `identity` and `request_id` come from the leased
    /// request's validated frames, never from PHP.
    RecycleWorker {
        request_id: u64,
        identity: WorkerIdentity,
        result: oneshot::Sender<HostDecision>,
    },
    /// Replaces every worker generation; responded to when the roll completes or
    /// fails.
    RollWorkers {
        request: RollRequest,
        result: oneshot::Sender<Result<RollOutcome, RollError>>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct OperationId(pub(super) u64);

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
    /// Why the host stops the worker; `None` for one whose request failed on
    /// its own.
    reason: Option<WorkerStopReason>,
}

struct StopRecord {
    intent: StopIntent,
    deadline: watch::Sender<tokio::time::Instant>,
}

type Stopping = BTreeMap<IdentityKey, StopRecord>;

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

    /// Resolves every failure of a process `slot_id` owned.
    fn resolve_processes(&mut self, slot_id: u32) {
        self.0.retain(|key, _| match key {
            FailureKey::Worker(IdentityKey { slot_id: owner, .. })
            | FailureKey::FailedSpawn { slot_id: owner, .. } => *owner != slot_id,
            FailureKey::SlotTask(_) => true,
        });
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
            Self::FailedSpawn { slot_id, .. } | Self::SlotTask(slot_id) => slot_id,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SpawnIntent {
    pub(super) operation: OperationId,
    pub(super) slot_id: u32,
    pub(super) generation: NonZeroU64,
    /// When the pause before this start ends; `None` once it may start.
    pub(super) due: Option<tokio::time::Instant>,
    /// When the spawn was sent to its slot.
    pub(super) sent: Option<tokio::time::Instant>,
    /// Roll epoch when the spawn was sent; an executed worker belongs to it.
    pub(super) epoch: u64,
}

type RollResult = oneshot::Sender<Result<RollOutcome, RollError>>;

/// One template per distinct worker command, with the command that starts it.
#[cfg(unix)]
type Templates = Vec<(WorkerCommand, Arc<WorkerTemplate>)>;

/// Templates a roll started and has not yet published.
#[cfg(unix)]
type PreparedTemplates = Vec<crate::worker_template::PreparedTemplate>;
#[cfg(not(unix))]
type PreparedTemplates = Vec<std::convert::Infallible>;

/// Rolls in progress, the templates and resolver they renew, and the one
/// preparation of new ones in flight.
pub(super) struct Rolls {
    #[cfg(unix)]
    templates: Templates,
    /// Resolves every request.
    resolver: watch::Sender<Arc<ServeResolver>>,
    /// Takes over once a worker of its epoch is ready.
    next_resolver: Option<(u64, Arc<ServeResolver>)>,
    active: Option<ActiveRoll>,
    /// The epoch being prepared and the task preparing it.
    preparing: Option<(u64, tokio::task::AbortHandle)>,
    prepared_tx: mpsc::UnboundedSender<Prepared>,
    prepared_rx: mpsc::UnboundedReceiver<Prepared>,
}

struct ActiveRoll {
    waiters: Vec<(tokio::time::Instant, RollResult)>,
    /// Template losses counted before the roll began.
    losses: u64,
}

/// How a roll ended, for every caller waiting on it.
enum RollEnd {
    Complete {
        replaced: u32,
    },
    NotRunning,
    PublicRoot(Arc<ResolverBuildError>),
    Failed {
        slot: Option<u32>,
        source: RuntimeError,
    },
}

/// What the workers of one epoch start with, or why the roll ends.
struct Prepared {
    epoch: u64,
    result: Result<(Arc<ServeResolver>, PreparedTemplates), RollEnd>,
}

impl Rolls {
    pub(super) fn new(
        commands: &BTreeMap<u32, WorkerCommand>,
        resolver: watch::Sender<Arc<ServeResolver>>,
    ) -> Self {
        let (prepared_tx, prepared_rx) = mpsc::unbounded_channel();
        #[cfg(unix)]
        let mut templates: Templates = Vec::new();
        #[cfg(unix)]
        for command in commands.values() {
            if let Some(template) = command.template()
                && !templates
                    .iter()
                    .any(|(_, known)| Arc::ptr_eq(known, template))
            {
                templates.push((command.clone(), Arc::clone(template)));
            }
        }
        #[cfg(not(unix))]
        let _ = commands;

        Self {
            #[cfg(unix)]
            templates,
            resolver,
            next_resolver: None,
            active: None,
            preparing: None,
            prepared_tx,
            prepared_rx,
        }
    }

    fn template_losses(&self) -> u64 {
        #[cfg(unix)]
        return self
            .templates
            .iter()
            .map(|(_, template)| template.losses())
            .sum();
        #[cfg(not(unix))]
        0
    }

    /// Reads the document root again and starts a new template for every
    /// command in a task of its own, in place of any preparation still in
    /// flight.
    fn prepare<I>(&mut self, init: &Arc<I>, timeout: Duration, epoch: u64)
    where
        I: Serialize + Send + Sync + 'static,
    {
        self.cancel();
        let resolver = Arc::clone(&self.resolver.borrow());
        #[cfg(unix)]
        let (templates, init) = (self.templates.clone(), Arc::clone(init));
        #[cfg(not(unix))]
        let _ = (init, timeout);
        let prepared = self.prepared_tx.clone();
        let task = tokio::spawn(async move {
            let prepare = async {
                let resolver = resolver
                    .reopen()
                    .map_err(|error| RollEnd::PublicRoot(Arc::new(error)))?;
                #[cfg(unix)]
                let templates = prepare_templates(&templates, init.as_ref(), timeout, epoch)
                    .await
                    .map_err(|source| RollEnd::Failed { slot: None, source })?;
                #[cfg(not(unix))]
                let templates = PreparedTemplates::new();

                Ok((Arc::new(resolver), templates))
            };
            let result = prepare.await;
            let _ = prepared.send(Prepared { epoch, result });
        });
        self.preparing = Some((epoch, task.abort_handle()));
    }

    /// Stops the preparation in flight; templates it started end with it.
    fn cancel(&mut self) {
        if let Some((_, task)) = self.preparing.take() {
            task.abort();
        }
    }

    /// Reports whether `prepared` fulfills the preparation in flight, and
    /// clears it if so. A canceled or superseded one does not.
    fn accept_prepared(&mut self, prepared: &Prepared) -> bool {
        let current = self
            .preparing
            .as_ref()
            .is_some_and(|(epoch, _)| *epoch == prepared.epoch);
        if current {
            self.preparing = None;
        }

        current
    }

    fn publish(&self, prepared: PreparedTemplates) {
        #[cfg(unix)]
        for ((_, template), started) in self.templates.iter().zip(prepared) {
            template.renew(started);
        }
        #[cfg(not(unix))]
        let _ = prepared;
    }
}

/// Starts every template and waits for each to report ready; a failure drops,
/// and so ends, the ones already started.
#[cfg(unix)]
async fn prepare_templates<I: Serialize>(
    templates: &Templates,
    init: &I,
    timeout: Duration,
    epoch: u64,
) -> Result<PreparedTemplates, RuntimeError> {
    let mut prepared = Vec::with_capacity(templates.len());
    for (command, template) in templates {
        let started = tokio::time::timeout(timeout, template.prepare(command, init, epoch))
            .await
            .map_err(|_| RuntimeError::StartupTimeout)??;
        prepared.push(started);
    }

    Ok(prepared)
}

pub(super) struct Supervisor<I, P> {
    pub(super) config: PoolConfig,
    pub(super) pool: WorkerPool<Work<P>>,
    pub(super) commands: BTreeMap<u32, WorkerCommand>,
    pub(super) resolver_tx: watch::Sender<Arc<ServeResolver>>,
    pub(super) init: Arc<I>,
    pub(super) admission_rx: mpsc::UnboundedReceiver<AdmissionCommand<P>>,
    pub(super) maintenance_rx: mpsc::Receiver<()>,
    pub(super) control_rx: mpsc::Receiver<ControlCommand>,
    pub(super) status_tx: watch::Sender<HostSnapshotPublication>,
    pub(super) ready_tx: oneshot::Sender<Result<(), RuntimeError>>,
    pub(super) capacity: Arc<AdmissionCapacity>,
    pub(super) facts: FactPublisher,
    pub(super) background_failures: BackgroundFailures,
    pub(super) snapshot_origin: HostSnapshotOrigin,
    pub(super) streams: StreamHub,
    pub(super) drain: Arc<Drain>,
}

struct BootstrapFailure {
    error: RuntimeError,
    ready: BTreeMap<u32, ChildWorker>,
    failed: Option<(u32, NonZeroU64, FailedSpawnChild)>,
}

struct SupervisorRuntime<I, P> {
    config: PoolConfig,
    pool: WorkerPool<Work<P>>,
    init: Arc<I>,
    rolls: Rolls,
    admission_rx: mpsc::UnboundedReceiver<AdmissionCommand<P>>,
    maintenance_rx: mpsc::Receiver<()>,
    control_rx: mpsc::Receiver<ControlCommand>,
    event_rx: mpsc::Receiver<SlotEvent<P>>,
    memory_sampler: Option<MemorySampler>,
    memory_unavailable: BTreeMap<u32, (NonZeroU64, NonZeroU32, WorkerMemoryUnavailableReason)>,
    next_memory_sample: Option<tokio::time::Instant>,
    status_tx: watch::Sender<HostSnapshotPublication>,
    facts: FactPublisher,
    background_failures: BackgroundFailures,
    snapshot_origin: HostSnapshotOrigin,
    streams: StreamHub,
    drain: Arc<Drain>,
    capacity: Arc<AdmissionCapacity>,
    slots: BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    trace_configurators: BTreeMap<IdentityKey, WorkerTraceConfigurator>,
    slot_tasks: JoinSet<SlotExit>,
    slot_owners: BTreeMap<u32, SharedChild>,
    task_slots: HashMap<tokio::task::Id, u32>,
    operations: OperationAllocator,
    active_cancellations: BTreeMap<u32, Cancellation>,
    idle_since: BTreeMap<u32, tokio::time::Instant>,
    stopping: Stopping,
    pending_spawns: BTreeMap<u32, SpawnIntent>,
    /// Set once a shutdown has no request left for a starting worker.
    starts_canceled: watch::Sender<bool>,
    stop_failures: FailureLedger,
    retained_exits: BTreeMap<u32, OwnedChild>,
    retained_failure_ops: BTreeMap<u32, OperationId>,
    retained_retry_at: Option<tokio::time::Instant>,
    shutdown_started: Option<tokio::time::Instant>,
    shutdown_cleanup_deadline: Option<tokio::time::Instant>,
    shutdown_waiters: Vec<oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>>,
    completed_shutdown: Option<ShutdownCompletion>,
    abandoned_request_ids: Vec<u64>,
    trace_configuration: Option<TraceConfiguration>,
    traced_slots: TracedSlots,
    admission_open: bool,
    maintenance_open: bool,
    control_open: bool,
    event_open: bool,
}

pub(super) async fn run_supervisor<I, P>(
    supervisor: Supervisor<I, P>,
    startup_cancel: Option<watch::Receiver<bool>>,
) where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
{
    supervisor.launch(startup_cancel).await;
}

impl<I, P> Supervisor<I, P>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
{
    async fn launch(mut self, mut startup_cancel: Option<watch::Receiver<bool>>) {
        let children = match self.start_initial_children(&mut startup_cancel).await {
            Ok(children) => children,
            Err(failure) => {
                let BootstrapFailure {
                    error,
                    ready,
                    failed,
                } = *failure;
                let retained = bootstrap_owned_children(ready, failed);
                if let Some(canceled) = startup_cancel {
                    cleanup_bootstrap_children(retained).await;
                    let error = if *canceled.borrow() {
                        RuntimeError::StartupInterrupted
                    } else {
                        error
                    };
                    let _ = self.ready_tx.send(Err(error));
                } else {
                    let _ = self.ready_tx.send(Err(error));
                    cleanup_bootstrap_children(retained).await;
                }
                return;
            }
        };

        self.launch_slot_runtime(children).await;
    }

    async fn start_initial_children(
        &mut self,
        startup_cancel: &mut Option<watch::Receiver<bool>>,
    ) -> Result<BTreeMap<u32, ChildWorker>, Box<BootstrapFailure>> {
        let mut children = BTreeMap::new();
        for (slot_id, command) in &self.commands {
            let spawning = tokio::time::Instant::now();
            match ChildWorker::spawn(
                command,
                *slot_id,
                NonZeroU64::MIN,
                self.init.as_ref().clone(),
                self.config.startup_timeout(),
                startup_canceled(startup_cancel.as_mut()),
            )
            .await
            {
                Ok(child) => {
                    if let Err(error) = self.pool.mark_ready(child.identity()) {
                        children.insert(*slot_id, child);
                        return Err(Box::new(BootstrapFailure {
                            error: RuntimeError::from(error),
                            ready: children,
                            failed: None,
                        }));
                    }
                    log_ready(child.identity(), spawning.elapsed());
                    children.insert(*slot_id, child);
                }
                Err(failure) => {
                    let (error, retained) = failure.into_parts();
                    return Err(Box::new(BootstrapFailure {
                        error,
                        ready: children,
                        failed: retained.map(|child| (*slot_id, NonZeroU64::MIN, child)),
                    }));
                }
            }
        }
        Ok(children)
    }

    async fn launch_slot_runtime(self, children: BTreeMap<u32, ChildWorker>) {
        let event_capacity = self.commands.len().saturating_mul(4).max(1);
        let next_memory_sample = self
            .config
            .worker_memory()
            .and_then(|policy| tokio::time::Instant::now().checked_add(policy.sample_interval()));
        if self.config.worker_memory().is_some() && next_memory_sample.is_none() {
            tracing::warn!(
                target: "ripht::worker",
                event = "worker.memory_sampler_disabled",
                reason = "sample deadline overflow",
            );
        }
        let mut memory_sampler = next_memory_sample
            .is_some()
            .then(|| MemorySampler::spawn(Box::new(SystemWorkerMemoryProbe::default())));
        if let Some(sampler) = memory_sampler.as_mut() {
            let identities = children
                .values()
                .map(ChildWorker::identity)
                .collect::<Vec<_>>();
            if sampler.register(&identities) == MemorySamplerRequestStatus::Closed {
                tracing::warn!(
                    target: "ripht::worker",
                    event = "worker.memory_sampler_disabled",
                    reason = "sampler registration channel closed",
                );
                memory_sampler = None;
            }
        }
        let (event_tx, event_rx) = mpsc::channel(event_capacity);
        let (starts_canceled, canceled) = watch::channel(false);
        let start_limits = StartLimits {
            timeout: self.config.startup_timeout(),
            canceled,
        };
        let mut slots = BTreeMap::new();
        let mut slot_tasks = JoinSet::new();
        let mut slot_owners = BTreeMap::new();
        let mut task_slots = HashMap::new();
        let mut trace_configurators = BTreeMap::new();
        for (slot_id, child) in children {
            let (slot_tx, slot_rx) = mpsc::channel(1);
            let Some(command) = self.commands.get(&slot_id).cloned() else {
                let _ = self
                    .ready_tx
                    .send(Err(RuntimeError::MissingCommand(slot_id)));
                return;
            };

            trace_configurators.insert(child.identity().into(), child.trace_configurator());
            let owner = Arc::new(Mutex::new(Some(OwnedChild::Ready(child))));
            let task = slot_tasks.spawn(run_slot(
                slot_id,
                Arc::clone(&owner),
                command,
                Arc::clone(&self.init),
                start_limits.clone(),
                slot_rx,
                event_tx.clone(),
            ));
            task_slots.insert(task.id(), slot_id);
            slot_owners.insert(slot_id, owner);
            slots.insert(slot_id, slot_tx);
        }
        drop(event_tx);
        publish_status_if_changed(
            &self.status_tx,
            &self.facts,
            &self.pool,
            &self.background_failures,
            &self.snapshot_origin,
            &self.streams,
        );
        let ready_dropped = self.ready_tx.send(Ok(())).is_err();

        let idle_since = slots
            .keys()
            .map(|slot_id| (*slot_id, tokio::time::Instant::now()))
            .collect::<BTreeMap<_, _>>();
        let traced_slots = TracedSlots::new(&self.commands);
        let rolls = Rolls::new(&self.commands, self.resolver_tx);
        let mut runtime = SupervisorRuntime {
            config: self.config,
            pool: self.pool,
            init: self.init,
            rolls,
            admission_rx: self.admission_rx,
            maintenance_rx: self.maintenance_rx,
            control_rx: self.control_rx,
            event_rx,
            memory_sampler,
            memory_unavailable: BTreeMap::new(),
            next_memory_sample,
            status_tx: self.status_tx,
            facts: self.facts,
            background_failures: self.background_failures,
            snapshot_origin: self.snapshot_origin,
            streams: self.streams,
            drain: self.drain,
            capacity: self.capacity,
            slots,
            trace_configurators,
            slot_tasks,
            slot_owners,
            task_slots,
            operations: OperationAllocator::default(),
            active_cancellations: BTreeMap::new(),
            idle_since,
            stopping: BTreeMap::new(),
            pending_spawns: BTreeMap::new(),
            starts_canceled,
            stop_failures: FailureLedger::default(),
            retained_exits: BTreeMap::new(),
            retained_failure_ops: BTreeMap::new(),
            retained_retry_at: None,
            shutdown_started: None,
            shutdown_cleanup_deadline: None,
            shutdown_waiters: Vec::new(),
            completed_shutdown: None,
            abandoned_request_ids: Vec::new(),
            trace_configuration: None,
            traced_slots,
            admission_open: true,
            maintenance_open: true,
            control_open: true,
            event_open: true,
        };
        if ready_dropped {
            let _ = runtime.transition_shutdown(ShutdownRequest::forced(Some(
                "runtime startup receiver dropped".to_string(),
            )));
        }
        runtime.run().await;
    }
}

impl<I, P> SupervisorRuntime<I, P>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
{
    async fn run(mut self) {
        loop {
            self.maintain_runtime().await;
            publish_status_if_changed(
                &self.status_tx,
                &self.facts,
                &self.pool,
                &self.background_failures,
                &self.snapshot_origin,
                &self.streams,
            );
            if self.can_exit() {
                break;
            }
            self.receive_once().await;
        }
        if let Some(sampler) = self.memory_sampler.take()
            && sampler.shutdown().await == MemorySamplerShutdown::TimedOut
        {
            tracing::warn!(
                target: "ripht::worker",
                event = "worker.memory_sampler_shutdown_timeout",
                timeout_seconds = 1,
            );
        }
    }

    async fn receive_once(&mut self) {
        let deadline = self.next_deadline();
        let memory_wake = self.memory_sampler.as_ref().map(MemorySampler::wake);
        let deadline = async move {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(deadline);

        tokio::select! {
            biased;
            command = self.control_rx.recv(), if self.control_open => self.handle_control(command).await,
            Some(prepared) = self.rolls.prepared_rx.recv() => self.handle_prepared(prepared),
            event = self.event_rx.recv(), if self.event_open => self.handle_event_message(event).await,
            joined = self.slot_tasks.join_next_with_id(), if !self.slot_tasks.is_empty() => {
                self.handle_joined_slot(joined).await;
            }
            command = self.admission_rx.recv(), if self.admission_open => self.handle_admission(command),
            wake = self.maintenance_rx.recv(), if self.maintenance_open => {
                if wake.is_none() {
                    self.maintenance_open = false;
                }
            }
            _ = &mut deadline => {}
            _ = async move {
                if let Some(wake) = memory_wake {
                    wake.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }

    fn next_deadline(&self) -> Option<tokio::time::Instant> {
        let queued = self
            .pool
            .queued_jobs()
            .map(|job| job.payload.deadline)
            .min();
        let idle = if self.pool.shutdown_snapshot().phase == ShutdownPhase::Running {
            self.config.idle_timeout().and_then(|timeout| {
                self.idle_since
                    .values()
                    .filter_map(|started| started.checked_add(timeout))
                    .min()
            })
        } else {
            None
        };
        let shutdown = self.next_shutdown_deadline();
        let memory = (self.pool.shutdown_snapshot().phase == ShutdownPhase::Running)
            .then_some(self.next_memory_sample)
            .flatten();

        let start = self
            .pending_spawns
            .values()
            .filter_map(|intent| intent.due)
            .min();

        [
            queued,
            idle,
            shutdown,
            memory,
            start,
            self.retained_retry_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn next_shutdown_deadline(&self) -> Option<tokio::time::Instant> {
        let started = self.shutdown_started?;
        let snapshot = self.pool.shutdown_snapshot();
        let timeout = match snapshot.phase {
            ShutdownPhase::Draining => [snapshot.soft_deadline, snapshot.hard_deadline]
                .into_iter()
                .flatten()
                .min(),
            ShutdownPhase::Canceling => snapshot.hard_deadline,
            // `Forced` and `Stopped` need no timer. Every escalation a deadline
            // could trigger has already happened by the time the phase is
            // forced, so what remains is waiting on slot actors to join and on
            // retained children to be retried — a join and a deadline the select
            // loop already arms. A timer here would re-drive the loop to do
            // nothing.
            ShutdownPhase::Running | ShutdownPhase::Forced | ShutdownPhase::Stopped => None,
        }?;

        started.checked_add(timeout)
    }

    async fn handle_control(&mut self, command: Option<ControlCommand>) {
        match command {
            Some(ControlCommand::ConfigureTrace { selection, result }) => {
                let configured = self.configure_trace(selection).await;
                let _ = result.send(configured);
            }
            Some(ControlCommand::RequestShutdown {
                request,
                scope,
                result,
            }) => {
                let snapshot = match scope {
                    ShutdownScope::WhileRunning
                        if self.pool.shutdown_snapshot().phase != ShutdownPhase::Running =>
                    {
                        Ok(self.pool.shutdown_snapshot())
                    }
                    ShutdownScope::Any | ShutdownScope::WhileRunning => {
                        self.transition_shutdown(request)
                    }
                };
                if let Ok(snapshot) = &snapshot {
                    self.drain.end_by(
                        self.shutdown_started
                            .zip(snapshot.hard_deadline)
                            .and_then(|(started, deadline)| started.checked_add(deadline)),
                    );
                    publish_status_if_changed(
                        &self.status_tx,
                        &self.facts,
                        &self.pool,
                        &self.background_failures,
                        &self.snapshot_origin,
                        &self.streams,
                    );
                }
                let _ = result.send(snapshot);
            }
            Some(ControlCommand::WaitStopped(waiter)) => {
                if let Some(completion) = self.completed_shutdown.as_ref() {
                    completion.send(waiter);
                } else {
                    self.shutdown_waiters.push(waiter);
                }
            }
            Some(ControlCommand::RecycleWorker {
                request_id,
                identity,
                result,
            }) => {
                let decision = self.recycle_own_worker(identity, request_id);
                let _ = result.send(decision);
            }
            Some(ControlCommand::RollWorkers { request, result }) => {
                self.begin_roll(request, result);
            }
            None => self.control_open = false,
        }
    }

    /// Starts a roll, or joins the one running and widens it to a new epoch:
    /// workers it already replaced may predate whatever prompted this call.
    fn begin_roll(&mut self, request: RollRequest, result: RollResult) {
        if self.pool.shutdown_snapshot().phase != ShutdownPhase::Running {
            let _ = result.send(Err(RollError::NotRunning));
            return;
        }
        let epoch = match self.pool.begin_roll(request.unavailable()) {
            Ok(epoch) => epoch,
            Err(error) => {
                let _ = result.send(Err(RollError::Runtime(error.into())));
                return;
            }
        };
        self.rolls
            .prepare(&self.init, self.config.startup_timeout(), epoch);
        let losses = self.rolls.template_losses();
        let roll = self.rolls.active.get_or_insert_with(|| ActiveRoll {
            waiters: Vec::new(),
            losses,
        });
        roll.waiters.push((tokio::time::Instant::now(), result));
    }

    /// Lets workers start with what was prepared for the latest epoch while its
    /// roll runs and the host is running; otherwise drops it, which ends its
    /// templates.
    fn handle_prepared(&mut self, prepared: Prepared) {
        if !self.rolls.accept_prepared(&prepared)
            || self.rolls.active.is_none()
            || self.pool.shutdown_snapshot().phase != ShutdownPhase::Running
        {
            return;
        }
        match prepared.result {
            Ok((resolver, templates)) => {
                self.rolls.publish(templates);
                self.rolls.next_resolver = Some((prepared.epoch, resolver));
                self.pool.roll_prepared();
            }
            Err(end) => self.end_roll(end),
        }
    }

    /// Resolves requests with the document root a roll read again once one of
    /// its workers can run them.
    fn serve_next_document_root(&mut self) {
        if let Some((_, resolver)) = self
            .rolls
            .next_resolver
            .take_if(|(epoch, _)| self.pool.has_ready_worker_since(*epoch))
        {
            self.rolls.resolver.send_replace(resolver);
        }
    }

    /// Starts the slots a roll finds without a worker, with no pause.
    fn start_missing_workers(&mut self) {
        if !self.pool.is_replacing() {
            return;
        }
        for (slot_id, action) in self.pool.roll_starts() {
            apply_exit(
                slot_id,
                action,
                &mut self.pending_spawns,
                &mut self.operations,
            );
        }
    }

    /// Stops the next stale workers the budget allows, and responds to every
    /// caller once no slot is stale.
    async fn advance_roll(&mut self) {
        let Some(roll) = self.rolls.active.as_ref() else {
            return;
        };
        let losses = self.rolls.template_losses() - roll.losses;
        if losses >= 2 {
            self.end_roll(RollEnd::Failed {
                slot: None,
                source: RuntimeError::WorkerTemplateLost,
            });
            return;
        }
        if !self.pool.is_replacing() {
            return;
        }
        if self.pool.roll_is_complete() {
            let replaced = u32::try_from(self.pool.status().len()).unwrap_or(u32::MAX);
            self.end_roll(RollEnd::Complete { replaced });
            return;
        }
        for identity in self.pool.roll_stops() {
            self.idle_since.remove(&identity.slot_id());
            let Some(operation) = self.operations.next() else {
                let _ = self.pool.stop_failed(identity);
                self.enforce_operation_capacity();
                return;
            };
            let intent = StopIntent {
                operation,
                expected: identity,
                grace: Duration::ZERO,
                reason: Some(WorkerStopReason::Roll),
            };
            if let Err(error) = send_stop(intent, &self.slots, &mut self.stopping).await {
                let _ = self.pool.stop_failed(identity);
                error.record(intent, &mut self.stop_failures);
            }
        }
    }

    /// Responds to every caller of the roll, and drops its document root if none of
    /// its workers was ready to serve it. A failure's typed source goes to the
    /// latest caller; earlier callers get its message.
    fn end_roll(&mut self, end: RollEnd) {
        let Some(roll) = self.rolls.active.take() else {
            return;
        };
        self.rolls.cancel();
        self.rolls.next_resolver = None;
        self.pool.end_roll();
        let mut waiters = roll.waiters;
        let latest = waiters.pop();
        for (started, waiter) in waiters {
            let outcome = match &end {
                RollEnd::Complete { replaced } => Ok(roll_outcome(*replaced, started)),
                RollEnd::NotRunning => Err(RollError::NotRunning),
                RollEnd::PublicRoot(source) => Err(RollError::PublicRoot(Arc::clone(source))),
                RollEnd::Failed { slot, source } => Err(RollError::ReplacementFailed {
                    slot: *slot,
                    source: RuntimeError::WorkerStartupFailed(source.to_string()),
                }),
            };
            let _ = waiter.send(outcome);
        }
        if let Some((started, waiter)) = latest {
            let _ = waiter.send(match end {
                RollEnd::Complete { replaced } => Ok(roll_outcome(replaced, started)),
                RollEnd::NotRunning => Err(RollError::NotRunning),
                RollEnd::PublicRoot(source) => Err(RollError::PublicRoot(source)),
                RollEnd::Failed { slot, source } => {
                    Err(RollError::ReplacementFailed { slot, source })
                }
            });
        }
    }

    /// Marks the worker that runs `request_id` for replacement at completion.
    ///
    /// Synchronous by construction. The slot that owns this worker is busy
    /// running the request that asked, so nothing here may wait on it: the pool
    /// records a flag, and the request's completion turns it into the ordinary
    /// recycle stop.
    fn recycle_own_worker(&mut self, identity: WorkerIdentity, request_id: u64) -> HostDecision {
        match self.pool.shutdown_snapshot().phase {
            ShutdownPhase::Running | ShutdownPhase::Draining => {}
            ShutdownPhase::Canceling | ShutdownPhase::Forced | ShutdownPhase::Stopped => {
                return HostDecision::Refused {
                    reason: HostRefusal::ShuttingDown,
                };
            }
        }

        match self.pool.recycle_after_request(identity, request_id) {
            Ok(()) => HostDecision::Accepted,
            Err(
                PoolError::UnknownSlot
                | PoolError::InvalidWorkerIdentity
                | PoolError::InvalidRequest,
            ) => HostDecision::Refused {
                reason: HostRefusal::StaleIdentity,
            },
            Err(PoolError::InvalidState | PoolError::GenerationExhausted) => {
                HostDecision::Refused {
                    reason: HostRefusal::Rejected,
                }
            }
        }
    }

    async fn configure_trace(&mut self, selection: TracePatterns) -> Result<u64, RuntimeError> {
        let revision = self.trace_configuration.as_ref().map_or(Ok(1), |current| {
            current
                .revision
                .checked_add(1)
                .ok_or(RuntimeError::TraceRevisionExhausted)
        })?;
        let configuration = TraceConfiguration::new(revision, selection)?;

        let deliveries = self
            .pool
            .status()
            .filter(|status| {
                matches!(
                    status.state,
                    WorkerState::Idle | WorkerState::Leased | WorkerState::Draining
                )
            })
            .filter(|status| self.traced_slots.receives_selection(status.slot_id))
            .filter_map(|status| {
                NonZeroU32::new(status.pid?)
                    .map(|pid| WorkerIdentity::new(status.slot_id, status.generation, pid))
            })
            .map(|identity| {
                configuration
                    .encoded_for(identity)
                    .map(|frame| (identity, frame))
            })
            .collect::<Result<Vec<_>, _>>()?;

        // From this point the desired revision is valid and durable even if
        // one live worker disappears during fanout. Replacements replay it;
        // the result below names every slot that did not confirm delivery.
        self.trace_configuration = Some(configuration);

        let mut failed = Vec::new();
        let mut deliveries_in_progress = JoinSet::new();
        for (identity, frame) in deliveries {
            let Some(configurator) = self.trace_configurators.get(&identity.into()).cloned() else {
                failed.push(identity);
                continue;
            };
            deliveries_in_progress.spawn(async move {
                let result = tokio::time::timeout(
                    TRACE_CONFIGURATION_TIMEOUT,
                    configurator.configure(identity, revision, frame),
                )
                .await
                .unwrap_or_else(|_| {
                    Err(RuntimeError::TraceDelivery {
                        revision,
                        failed_slots: vec![identity.slot_id()],
                    })
                });

                (identity, result)
            });
        }
        while let Some(delivery) = deliveries_in_progress.join_next().await {
            match delivery {
                Ok((_identity, Ok(()))) => {}
                Ok((identity, Err(_))) => failed.push(identity),
                Err(_) => failed.extend(
                    self.pool
                        .status()
                        .filter_map(|status| {
                            NonZeroU32::new(status.pid?).map(|pid| {
                                WorkerIdentity::new(status.slot_id, status.generation, pid)
                            })
                        })
                        .filter(|identity| {
                            self.trace_configurators.contains_key(&(*identity).into())
                        }),
                ),
            }
        }

        failed.sort_unstable_by_key(|identity| identity.slot_id());
        failed.dedup_by_key(|identity| identity.slot_id());
        self.quarantine_trace_delivery_failures(&failed).await;
        let failed_slots = failed
            .iter()
            .map(|identity| identity.slot_id())
            .collect::<Vec<_>>();
        if !failed_slots.is_empty() {
            return Err(RuntimeError::TraceDelivery {
                revision,
                failed_slots,
            });
        }

        Ok(revision)
    }

    async fn quarantine_trace_delivery_failures(&mut self, failed: &[WorkerIdentity]) {
        for identity in failed {
            let Ok(action) = self.pool.trace_configuration_failed(*identity) else {
                continue;
            };
            if action == ConfigurationFailureAction::Deferred {
                continue;
            }
            self.idle_since.remove(&identity.slot_id());
            let Some(operation) = self.operations.next() else {
                self.enforce_operation_capacity();
                continue;
            };
            let intent = StopIntent {
                operation,
                expected: *identity,
                grace: Duration::ZERO,
                reason: Some(WorkerStopReason::TraceSelectionFailed),
            };
            if let Err(error) = send_stop(intent, &self.slots, &mut self.stopping).await {
                let _ = self.pool.stop_failed(*identity);
                error.record(intent, &mut self.stop_failures);
            }
        }
    }

    async fn handle_event_message(&mut self, event: Option<SlotEvent<P>>) {
        if let Some(event) = event {
            self.handle_slot_event(event).await;
        } else {
            self.event_open = false;
            // A stop closes them itself, and keeps its reason and deadlines.
            if self.shutdown_started.is_none() {
                self.force_shutdown();
            }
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
        let result = if !self.pool.has_serviceable_workers() {
            Err(RuntimeError::WorkerUnavailable)
        } else {
            self.pool
                .admit_reserved(Job {
                    request_id: command.request_id.get(),
                    payload: command.work,
                })
                .map(|()| command.request_id.get())
                .map_err(RuntimeError::from)
        };
        let _ = command.admitted.send(result);
    }

    async fn maintain_runtime(&mut self) {
        if !self.admission_open && !self.control_open {
            self.force_shutdown();
        }
        self.pool.set_arriving(self.drain.arriving());
        self.advance_shutdown();
        self.serve_next_document_root();
        self.start_missing_workers();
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
            self.trace_configuration.as_ref(),
            &self.traced_slots,
            &mut self.operations,
        );
        self.observe_worker_memory().await;
        schedule(
            &mut self.pool,
            &self.slots,
            &mut self.active_cancellations,
            &mut self.idle_since,
            &self.traced_slots,
        )
        .await;
        self.advance_roll().await;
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
    ) -> Result<ShutdownSnapshot, RuntimeError> {
        let started = *self
            .shutdown_started
            .get_or_insert_with(tokio::time::Instant::now);
        let snapshot = self
            .pool
            .request_shutdown_at(request, started.into_std())
            .map_err(RuntimeError::from)?;

        self.drain.begin();
        if snapshot.phase != ShutdownPhase::Running {
            self.streams.shut();
            self.idle_since.clear();
            self.next_memory_sample = None;
            self.end_roll(RollEnd::NotRunning);
        }

        Ok(snapshot)
    }

    async fn observe_worker_memory(&mut self) {
        let Some(policy) = self.config.worker_memory() else {
            return;
        };

        let Some(mut sampler) = self.memory_sampler.take() else {
            return;
        };
        match sampler.poll() {
            MemorySamplerPoll::Pending => {}
            MemorySamplerPoll::Observations(observations) => {
                self.next_memory_sample =
                    tokio::time::Instant::now().checked_add(policy.sample_interval());
                if self.next_memory_sample.is_some() {
                    self.apply_worker_memory_observations(policy, observations)
                        .await;
                } else {
                    tracing::warn!(
                        target: "ripht::worker",
                        event = "worker.memory_sampler_disabled",
                        reason = "sample deadline overflow",
                    );
                    let _ = sampler.shutdown().await;
                    return;
                }
            }
            MemorySamplerPoll::Failed(failure) => {
                self.next_memory_sample = None;
                tracing::warn!(
                    target: "ripht::worker",
                    event = "worker.memory_sampler_failed",
                    failure = ?failure,
                );
                let _ = sampler.shutdown().await;
                return;
            }
        }

        let now = tokio::time::Instant::now();
        let Some(deadline) = self.next_memory_sample else {
            self.memory_sampler = Some(sampler);
            return;
        };
        if now < deadline {
            self.memory_sampler = Some(sampler);
            return;
        }

        let workers = self.pool.live_memory_workers().collect::<Vec<_>>();
        match sampler.request_sample(&workers) {
            MemorySamplerRequestStatus::Queued => self.next_memory_sample = None,
            MemorySamplerRequestStatus::Deferred => {
                self.next_memory_sample = now.checked_add(MEMORY_SAMPLER_RETRY_DELAY);
            }
            MemorySamplerRequestStatus::Closed => {
                self.next_memory_sample = None;
                tracing::warn!(
                    target: "ripht::worker",
                    event = "worker.memory_sampler_failed",
                    failure = ?MemorySamplerFailure::ResultChannelClosed,
                );
                let _ = sampler.shutdown().await;
                return;
            }
        }
        self.memory_sampler = Some(sampler);
    }

    async fn apply_worker_memory_observations(
        &mut self,
        policy: crate::WorkerMemoryPolicy,
        observations: Vec<WorkerMemoryObservation>,
    ) {
        for observation in observations {
            match observation {
                WorkerMemoryObservation::Measured {
                    identity,
                    rss_bytes,
                } if rss_bytes >= policy.rss_limit_bytes().get() => {
                    self.memory_unavailable.remove(&identity.slot_id());
                    let reason = WorkerStopReason::MemoryLimit {
                        rss_bytes,
                        limit_bytes: policy.rss_limit_bytes().get(),
                    };
                    match self.pool.worker_memory_exceeded(identity, reason) {
                        Ok(crate::pool::MemoryAction::Recycle) => {
                            self.stop_for_memory(identity, reason).await;
                        }
                        Ok(crate::pool::MemoryAction::Deferred) => {}
                        Err(error) => tracing::debug!(
                            target: "ripht::worker",
                            event = "worker.memory_observation_stale",
                            slot_id = identity.slot_id(),
                            generation = identity.generation().get(),
                            pid = identity.pid().get(),
                            error = %error,
                        ),
                    }
                }
                WorkerMemoryObservation::Measured { identity, .. } => {
                    self.memory_unavailable.remove(&identity.slot_id());
                }
                WorkerMemoryObservation::Unavailable { identity, reason } => {
                    let entry = self.memory_unavailable.entry(identity.slot_id());
                    let should_warn = match entry {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert((identity.generation(), identity.pid(), reason.clone()));
                            true
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry) => {
                            let current = entry.get_mut();
                            let changed = current.0 != identity.generation()
                                || current.1 != identity.pid()
                                || current.2 != reason;
                            if changed {
                                *current = (identity.generation(), identity.pid(), reason.clone());
                            }
                            changed
                        }
                    };
                    if should_warn {
                        tracing::warn!(
                            target: "ripht::worker",
                            event = "worker.memory_observation_unavailable",
                            slot_id = identity.slot_id(),
                            generation = identity.generation().get(),
                            pid = identity.pid().get(),
                            reason = %reason,
                        );
                    } else {
                        tracing::debug!(
                            target: "ripht::worker",
                            event = "worker.memory_observation_unavailable",
                            slot_id = identity.slot_id(),
                            generation = identity.generation().get(),
                            pid = identity.pid().get(),
                            reason = %reason,
                        );
                    }
                }
            }
        }
    }

    async fn stop_for_memory(&mut self, identity: WorkerIdentity, reason: WorkerStopReason) {
        let Some(operation) = self.operations.next() else {
            let _ = self.pool.stop_failed(identity);
            self.enforce_operation_capacity();
            return;
        };
        self.idle_since.remove(&identity.slot_id());
        let intent = StopIntent {
            operation,
            expected: identity,
            grace: Duration::ZERO,
            reason: Some(reason),
        };
        if let Err(error) = send_stop(intent, &self.slots, &mut self.stopping).await {
            if self.pool.shutdown_snapshot().phase == ShutdownPhase::Running {
                let _ = self.pool.stop_failed(identity);
            }
            error.record(intent, &mut self.stop_failures);
        }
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
            ShutdownPhase::Canceling | ShutdownPhase::Forced
        ) {
            for cancellation in self.active_cancellations.values() {
                cancel_request(cancellation, WorkerStopReason::Shutdown);
            }
            abandon_queued(&mut self.pool, &mut self.abandoned_request_ids);
        }
    }

    async fn stop_for_shutdown(&mut self) {
        if self.shutdown_started.is_none()
            || self.pool.awaits_requests()
            || self.pool.has_active_leases()
        {
            return;
        }
        self.starts_canceled.send_replace(true);
        let now = tokio::time::Instant::now();
        let requested_deadline = if self.pool.shutdown_snapshot().phase == ShutdownPhase::Forced {
            now
        } else {
            self.shutdown_cleanup_deadline
                .unwrap_or_else(|| now + self.config.shutdown_grace())
        };
        let cleanup_deadline = self
            .shutdown_cleanup_deadline
            .map_or(requested_deadline, |current| {
                current.min(requested_deadline)
            });
        self.shutdown_cleanup_deadline = Some(cleanup_deadline);
        stop_live_slots(
            &self.pool,
            &self.slots,
            &mut self.stopping,
            &mut self.stop_failures,
            &mut self.operations,
            cleanup_deadline,
        )
        .await;
    }

    fn finalize_if_reaped(&mut self) {
        if self.shutdown_started.is_none()
            || !self.retained_exits.is_empty()
            || self.pool.has_active_leases()
        {
            return;
        }
        // Outside a forced shutdown the owned-worker count guards the drain: a
        // slot that is still starting may yet serve admitted work, so its actor
        // must not be retired underneath it.
        //
        // A forced shutdown has no drain left to protect, and the count is the
        // wrong question there. The pool counts a slot as owned while it is
        // `Starting` or `Unavailable`, but names no process until a pid lands,
        // and `stop_live_slots` can only address a slot by pid — so a slot whose
        // spawn has not resolved is counted yet unreachable, and the gate waits
        // on a stop that is never sent. Dropping the command sender is the one
        // stop that reaches such a slot: its canceled start ends, the actor
        // breaks out at its next command receive and `finish_slot` stops and
        // reaps whatever child it ends up holding.
        //
        // No process outlives this: the emptiness checks below, not the pool
        // count, are what prove every actor has joined and surrendered its
        // child before the lifecycle is finalized.
        if self.pool.shutdown_snapshot().phase != ShutdownPhase::Forced
            && self.pool.has_owned_workers()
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
        self.background_failures.seal();
        let snapshot = finalize_shutdown_lifecycle(&mut self.pool, &mut self.abandoned_request_ids);
        publish_status_if_changed(
            &self.status_tx,
            &self.facts,
            &self.pool,
            &self.background_failures,
            &self.snapshot_origin,
            &self.streams,
        );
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
        if let SlotEvent::Spawned {
            operation,
            identity,
            trace_revision,
            trace_configurator,
            ..
        } = &event
            && let Some(configuration) = self.trace_configuration.as_ref()
            && *trace_revision != Some(configuration.revision)
            && self.traced_slots.receives_selection(identity.slot_id())
        {
            let synchronized = async {
                let frame = configuration.encoded_for(*identity)?;
                tokio::time::timeout(
                    TRACE_CONFIGURATION_TIMEOUT,
                    trace_configurator.configure(*identity, configuration.revision, frame),
                )
                .await
                .map_err(|_| RuntimeError::TraceDelivery {
                    revision: configuration.revision,
                    failed_slots: vec![identity.slot_id()],
                })?
            }
            .await;

            if let Err(error) = synchronized {
                let trace_revision = configuration.revision;
                tracing::warn!(
                    target: "ripht::trace",
                    event = "trace.selection_spawn_sync_failed",
                    slot_id = identity.slot_id(),
                    worker_generation = identity.generation().get(),
                    pid = identity.pid().get(),
                    trace_revision,
                    error = %error,
                );
                let failed = handle_spawn_failed(
                    SpawnFailedEvent {
                        operation: *operation,
                        slot_id: identity.slot_id(),
                        generation: identity.generation(),
                        error,
                        child_retained: true,
                        retained: Some(*identity),
                    },
                    &mut self.pool,
                    &mut self.pending_spawns,
                    &mut self.stop_failures,
                    &mut self.operations,
                );
                if let Some(source) = failed {
                    self.end_roll(RollEnd::Failed {
                        slot: Some(identity.slot_id()),
                        source,
                    });
                }
                if let Some(operation) = self.operations.next() {
                    let intent = StopIntent {
                        operation,
                        expected: *identity,
                        grace: Duration::ZERO,
                        reason: Some(WorkerStopReason::StartFailed),
                    };
                    if let Err(error) = send_stop(intent, &self.slots, &mut self.stopping).await {
                        error.record(intent, &mut self.stop_failures);
                    }
                } else {
                    self.enforce_operation_capacity();
                }
                self.capacity.reconcile(self.pool.unavailable_workers());
                publish_status_if_changed(
                    &self.status_tx,
                    &self.facts,
                    &self.pool,
                    &self.background_failures,
                    &self.snapshot_origin,
                    &self.streams,
                );
                return;
            }
        }
        let spawned = match &event {
            SlotEvent::Spawned {
                identity,
                trace_configurator,
                ..
            } => Some((*identity, trace_configurator.clone())),
            _ => None,
        };
        let retired = match &event {
            SlotEvent::RequestFinished {
                identity,
                status: Some(_),
                ..
            }
            | SlotEvent::Stopped { identity, .. }
            | SlotEvent::Exited { identity, .. } => Some(*identity),
            _ => None,
        };
        let mut accepted_spawn = None;
        let mut directive = SupervisorDirective::None;
        let failed_start = apply_slot_event(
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
                facts: &self.facts,
                accepted_spawn: Some(&mut accepted_spawn),
            },
            &mut directive,
        )
        .await;
        if let Some((slot, source)) = failed_start {
            self.end_roll(RollEnd::Failed {
                slot: Some(slot),
                source,
            });
        }
        if let Some(identity) = retired {
            self.trace_configurators.remove(&identity.into());
        }
        if spawned.as_ref().map(|(identity, _)| *identity) == accepted_spawn
            && let Some(identity) = accepted_spawn
            && let Some((_, configurator)) = spawned
        {
            self.trace_configurators
                .insert(identity.into(), configurator);
        }
        if let Some(identity) = accepted_spawn
            && let Some(sampler) = self.memory_sampler.as_mut()
        {
            let _ = sampler.register(&[identity]);
        }
        if let SupervisorDirective::ForceShutdown(reason) = directive {
            let _ = self.transition_shutdown(ShutdownRequest::forced(Some(reason.to_string())));
        }
        self.enforce_operation_capacity();
    }

    fn handle_slot_exit(&mut self, mut exit: SlotExit) {
        self.trace_configurators
            .retain(|identity, _| identity.slot_id != exit.slot_id);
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
                self.retained_retry_at = Some(tokio::time::Instant::now());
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
            self.retained_retry_at = Some(tokio::time::Instant::now());
            self.force_shutdown();
            self.enforce_operation_capacity();
            return;
        }

        self.reconcile_slot_exit(exit.slot_id, exit.identity, exit.generation, exit.status);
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
        let now = tokio::time::Instant::now();
        if self
            .retained_retry_at
            .is_some_and(|retry_at| now < retry_at)
        {
            return;
        }
        let slots = self.retained_exits.keys().copied().collect::<Vec<_>>();
        let mut reaped = Vec::new();
        for slot_id in slots {
            let Some(child) = self.retained_exits.get_mut(&slot_id) else {
                continue;
            };
            if child.stop().await.is_ok() && !child.is_live() {
                let status = match child {
                    OwnedChild::Ready(worker) => worker.exit_status(),
                    OwnedChild::Failed { .. } => None,
                };
                reaped.push((slot_id, child.identity(), child.generation(), status));
            }
        }

        for (slot_id, identity, generation, status) in reaped {
            self.retained_exits.remove(&slot_id);
            if let Some(operation) = self.retained_failure_ops.remove(&slot_id) {
                self.stop_failures.resolve(operation);
            }
            self.reconcile_slot_exit(slot_id, identity, Some(generation), status);
        }

        self.retained_retry_at = (!self.retained_exits.is_empty())
            .then(|| tokio::time::Instant::now() + RETAINED_RETRY_DELAY);
    }

    fn reconcile_slot_exit(
        &mut self,
        slot_id: u32,
        identity: Option<WorkerIdentity>,
        generation: Option<NonZeroU64>,
        status: Option<ExitStatus>,
    ) {
        self.stop_failures.resolve_processes(slot_id);
        if let Some(identity) = identity {
            let reason = match self.stopping.remove(&identity.into()) {
                Some(record) => {
                    self.stop_failures.resolve(record.intent.operation);
                    record.intent.reason
                }
                None => self.shutdown_started.map(|_| WorkerStopReason::Shutdown),
            };
            self.idle_since.remove(&slot_id);
            worker_ended(
                EndedWorker::new(identity, reason, status),
                &mut self.pool,
                &mut self.pending_spawns,
                &mut self.operations,
                &self.facts,
            );
        } else if let Some(generation) = generation {
            let _ = self.pool.failed_spawn_reaped(slot_id, generation);
        }
    }
}

fn log_ready(identity: WorkerIdentity, startup: Duration) {
    let slot_id = identity.slot_id();
    tracing::info!(
        target: "ripht::worker",
        event = "worker.ready",
        slot_id,
        generation = identity.generation().get(),
        pid = identity.pid().get(),
        duration_ms = u64::try_from(startup.as_millis()).unwrap_or(u64::MAX),
        "worker {slot_id} ready"
    );
}

/// A worker process that ended.
struct EndedWorker {
    identity: WorkerIdentity,
    /// Why the host stopped it; `None` when it ended on its own.
    reason: Option<WorkerStopReason>,
    /// The protocol error it was stopped for.
    error: Option<String>,
    /// Unknown only when its slot failed.
    status: Option<ExitStatus>,
}

impl EndedWorker {
    fn new(
        identity: WorkerIdentity,
        reason: Option<WorkerStopReason>,
        status: Option<ExitStatus>,
    ) -> Self {
        Self {
            identity,
            reason,
            error: None,
            status,
        }
    }

    /// A worker whose request or whose wait for one ended with `error`.
    fn failed(
        identity: WorkerIdentity,
        error: &RuntimeError,
        canceled: Option<WorkerStopReason>,
        status: Option<ExitStatus>,
    ) -> Self {
        let reason = failure_reason(error, canceled);

        Self {
            identity,
            reason,
            error: (reason == Some(WorkerStopReason::ProtocolError)).then(|| error.to_string()),
            status,
        }
    }
}

/// Why the host stops a worker whose request or whose wait for one ended with
/// `error`; `None` when the worker ended on its own. `canceled` is why the host
/// canceled the request, if it did.
fn failure_reason(
    error: &RuntimeError,
    canceled: Option<WorkerStopReason>,
) -> Option<WorkerStopReason> {
    match error {
        RuntimeError::RequestTimeout => Some(WorkerStopReason::RequestTimeout),
        RuntimeError::RequestCanceled => canceled,
        RuntimeError::Protocol(_) => Some(WorkerStopReason::ProtocolError),
        RuntimeError::Cleanup { operation, .. } => failure_reason(operation, canceled),
        _ => None,
    }
}

/// Takes an ended worker out of the pool, reports it, and plans the start that
/// follows. A worker the pool no longer holds changes nothing. Returns an error
/// for one that the latest roll started and that took no request.
fn worker_ended<P>(
    ended: EndedWorker,
    pool: &mut WorkerPool<Work<P>>,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
    operations: &mut OperationAllocator,
    facts: &FactPublisher,
) -> Option<RuntimeError> {
    let slot_id = ended.identity.slot_id();
    let action = pool.worker_exited(ended.identity).ok()?;
    report_exit(facts, &ended, action);
    apply_exit(slot_id, action, pending_spawns, operations);

    let took_no_request = matches!(action, ExitAction::Retry { .. });
    (took_no_request && pool.is_rolled(slot_id)).then(|| {
        RuntimeError::WorkerStartupFailed(match (ended.reason, ended.status) {
            (Some(reason), _) => {
                format!("stopped before its first request ({})", reason.as_str())
            }
            (None, Some(status)) => format!("exited before its first request ({status})"),
            (None, None) => "exited before its first request".to_string(),
        })
    })
}

/// Publishes and logs an ended worker, with the pause before the start that
/// follows if there is one.
fn report_exit(facts: &FactPublisher, ended: &EndedWorker, action: ExitAction) {
    let identity = ended.identity;
    let _outcome = facts.publish(HostFact::WorkerExited {
        identity,
        reason: ended.reason,
    });
    let slot_id = identity.slot_id();
    let generation = identity.generation().get();
    let pid = identity.pid().get();
    let (exit_code, signal) = ended.status.map_or((None, None), exit_fields);
    let reason = ended.reason.map(WorkerStopReason::as_str);

    if ended.reason.is_some_and(|reason| !reason.is_fault()) {
        tracing::info!(
            target: "ripht::worker",
            event = "worker.exited",
            slot_id,
            generation,
            pid,
            exit_code,
            signal,
            reason,
            "worker {slot_id} stopped"
        );
        return;
    }

    let (rss_bytes, rss_limit_bytes) = match ended.reason {
        Some(WorkerStopReason::MemoryLimit {
            rss_bytes,
            limit_bytes,
        }) => (Some(rss_bytes), Some(limit_bytes)),
        _ => (None, None),
    };
    tracing::warn!(
        target: "ripht::worker",
        event = "worker.exited",
        slot_id,
        generation,
        pid,
        exit_code,
        signal,
        reason,
        error = ended.error,
        rss_bytes,
        rss_limit_bytes,
        retry_in_ms = action.pause_ms(),
        "worker {slot_id} {}",
        if reason.is_some() { "stopped" } else { "exited" }
    );
}

fn roll_outcome(replaced: u32, started: tokio::time::Instant) -> RollOutcome {
    RollOutcome {
        replaced,
        elapsed: started.elapsed(),
    }
}

fn finalize_shutdown_lifecycle<P>(
    pool: &mut WorkerPool<Work<P>>,
    abandoned_request_ids: &mut Vec<u64>,
) -> ShutdownSnapshot {
    let snapshot = pool.shutdown_snapshot();
    if snapshot.phase == ShutdownPhase::Stopped {
        return snapshot;
    }

    let (snapshot, abandoned) = pool.finish_shutdown();
    abandoned_request_ids.extend(abandoned.into_iter().map(|job| job.request_id));

    snapshot
}

fn publish_terminal_shutdown(
    snapshot: ShutdownSnapshot,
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

enum SupervisorDirective {
    None,
    ForceShutdown(&'static str),
}

struct SlotEventContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    slots: &'a BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    active_cancellations: &'a mut BTreeMap<u32, Cancellation>,
    idle_since: &'a mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &'a mut Stopping,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
    facts: &'a FactPublisher,
    accepted_spawn: Option<&'a mut Option<WorkerIdentity>>,
}

/// Applies one slot event; returns the slot and error of a failed start that
/// belongs to the latest roll. A worker that ended before its first request
/// counts as one.
async fn apply_slot_event<P: Serialize + FrameBytes + Send + Sync + 'static>(
    event: SlotEvent<P>,
    context: SlotEventContext<'_, P>,
    directive: &mut SupervisorDirective,
) -> Option<(u32, RuntimeError)> {
    let SlotEventContext {
        pool,
        slots,
        active_cancellations,
        idle_since,
        stopping,
        pending_spawns,
        stop_failures,
        operations,
        facts,
        accepted_spawn,
    } = context;
    match event {
        SlotEvent::RequestFinished {
            identity,
            request_id,
            result,
            status,
            completion,
            observer,
        } => {
            handle_request_finished(
                RequestFinishedEvent {
                    identity,
                    request_id,
                    result,
                    status,
                    completion,
                    observer,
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
                    facts,
                },
            )
            .await;
        }
        SlotEvent::RunRejected { expected, lease } => {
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
            template_epoch,
            trace_revision: _,
            trace_configurator: _,
        } => {
            if handle_spawned(
                operation,
                identity,
                template_epoch,
                pool,
                idle_since,
                pending_spawns,
                stop_failures,
            ) && let Some(accepted_spawn) = accepted_spawn
            {
                *accepted_spawn = Some(identity);
            }
        }
        SlotEvent::SpawnFailed {
            operation,
            slot_id,
            generation,
            error,
            child_retained,
            retained,
        } => {
            return handle_spawn_failed(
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
                stop_failures,
                operations,
            )
            .map(|error| (slot_id, error));
        }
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
            .await;
        }
        SlotEvent::Stopped {
            operation,
            identity,
            result,
            status,
        } => {
            return handle_stopped(
                StoppedEvent {
                    operation,
                    identity,
                    result,
                    status,
                },
                StoppedContext {
                    pool,
                    slots,
                    idle_since,
                    stopping,
                    pending_spawns,
                    stop_failures,
                    operations,
                    facts,
                },
            )
            .await
            .map(|error| (identity.slot_id(), error));
        }
        SlotEvent::Exited {
            identity,
            status,
            template_lost,
        } => {
            return handle_exited(
                identity,
                status,
                ExitedContext {
                    pool,
                    idle_since,
                    stopping,
                    pending_spawns,
                    stop_failures,
                    operations,
                    facts,
                },
            )
            // A roll counts lost templates, not the workers that end with them.
            .filter(|_| !template_lost)
            .map(|error| (identity.slot_id(), error));
        }
        SlotEvent::ChildrenReady { identity, count } => {
            pool.children_ready(identity, count);
        }
        SlotEvent::StopRejected {
            operation,
            expected,
        } => handle_stop_rejected(operation, expected, stopping, stop_failures),
        SlotEvent::FailedSpawnReaped {
            operation,
            slot_id,
            generation,
            result,
            child_live,
        } => match result {
            Err(error) if child_live => {
                let subject = retained_pid(pool, slot_id, generation).map_or(
                    FailureSubject::FailedSpawn {
                        slot_id,
                        generation,
                    },
                    |pid| FailureSubject::Worker(WorkerIdentity::new(slot_id, generation, pid)),
                );
                stop_failures.record(operation, subject, error.to_string());
            }
            Ok(()) | Err(_) => {
                if let Ok(action) = pool.failed_spawn_reaped(slot_id, generation) {
                    apply_exit(slot_id, action, pending_spawns, operations);
                }
                stop_failures.resolve(operation);
            }
        },
    }

    None
}

#[cfg(test)]
async fn handle_slot_event<P: Serialize + FrameBytes + Send + Sync + 'static>(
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
    active_cancellations: &mut BTreeMap<u32, Cancellation>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
    operations: &mut OperationAllocator,
) {
    active_cancellations.remove(&expected.slot_id());
    idle_since.remove(&expected.slot_id());
    if pool.cleanup_pending(expected, lease.job.request_id).is_ok()
        && let Ok(action) = pool.worker_exited(expected)
    {
        apply_exit(expected.slot_id(), action, pending_spawns, operations);
    }
    let _ = lease
        .job
        .payload
        .completion
        .send(Err(RuntimeError::WorkerUnavailable));
}

/// Readies a spawn the supervisor was waiting on. A forked worker belongs to
/// its template's roll epoch, an executed one to the epoch it was sent in.
fn handle_spawned<P>(
    operation: OperationId,
    identity: WorkerIdentity,
    template_epoch: Option<u64>,
    pool: &mut WorkerPool<Work<P>>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &mut FailureLedger,
) -> bool {
    let intent = pending_spawns
        .get(&identity.slot_id())
        .filter(|intent| {
            intent.operation == operation && intent.generation == identity.generation()
        })
        .copied();
    if let Some(intent) = intent
        && pool
            .mark_ready_from(identity, template_epoch.unwrap_or(intent.epoch))
            .is_ok()
    {
        let now = tokio::time::Instant::now();
        pending_spawns.remove(&identity.slot_id());
        stop_failures.resolve_processes(identity.slot_id());
        idle_since.insert(identity.slot_id(), now);
        log_ready(
            identity,
            intent.sent.map_or(Duration::ZERO, |sent| now - sent),
        );
        return true;
    }
    false
}

struct SpawnFailedEvent {
    operation: OperationId,
    slot_id: u32,
    generation: NonZeroU64,
    error: RuntimeError,
    child_retained: bool,
    retained: Option<WorkerIdentity>,
}

/// Records and logs a failed spawn; returns its error when the supervisor was
/// waiting on it and sent it in the latest roll's epoch.
fn handle_spawn_failed<P>(
    event: SpawnFailedEvent,
    pool: &mut WorkerPool<Work<P>>,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &mut FailureLedger,
    operations: &mut OperationAllocator,
) -> Option<RuntimeError> {
    let SpawnFailedEvent {
        operation,
        slot_id,
        generation,
        error,
        child_retained,
        retained,
    } = event;
    if child_retained {
        stop_failures.record(
            operation,
            FailureSubject::FailedSpawn {
                slot_id,
                generation,
            },
            error.to_string(),
        );
    }
    let epoch = pending_spawns
        .get(&slot_id)
        .filter(|intent| intent.operation == operation && intent.generation == generation)?
        .epoch;
    pending_spawns.remove(&slot_id);

    let mut retry_in_ms = None;
    if child_retained {
        let _ = pool.retain_failed_start(slot_id, generation, retained);
    } else if let Ok(action) = pool.start_failed(slot_id, generation) {
        retry_in_ms = action.pause_ms();
        apply_exit(slot_id, action, pending_spawns, operations);
    }
    if matches!(error, RuntimeError::StartupInterrupted) {
        return None;
    }
    let (exit_code, signal) = match &error {
        RuntimeError::WorkerExitedBeforeReady(status) => exit_fields(*status),
        _ => (None, None),
    };
    tracing::warn!(
        target: "ripht::worker",
        event = "worker.start_failed",
        slot_id,
        generation = generation.get(),
        exit_code,
        signal,
        retry_in_ms,
        "worker {slot_id} failed to start: {error}"
    );

    (epoch == pool.roll_epoch()).then_some(error)
}

struct ExitedContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    idle_since: &'a mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &'a mut Stopping,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
    facts: &'a FactPublisher,
}

fn handle_exited<P>(
    identity: WorkerIdentity,
    status: ExitStatus,
    context: ExitedContext<'_, P>,
) -> Option<RuntimeError> {
    let ExitedContext {
        pool,
        idle_since,
        stopping,
        pending_spawns,
        stop_failures,
        operations,
        facts,
    } = context;
    if let Some(record) = stopping.remove(&identity.into()) {
        stop_failures.resolve(record.intent.operation);
    }
    idle_since.remove(&identity.slot_id());
    worker_ended(
        EndedWorker::new(identity, None, Some(status)),
        pool,
        pending_spawns,
        operations,
        facts,
    )
}

fn handle_stop_rejected(
    operation: OperationId,
    expected: WorkerIdentity,
    stopping: &mut Stopping,
    stop_failures: &mut FailureLedger,
) {
    let matches = stopping
        .get(&expected.into())
        .is_some_and(|record| record.intent.operation == operation);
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
    status: Option<ExitStatus>,
    completion: oneshot::Sender<Result<(), RuntimeError>>,
    observer: Option<AccessObserver>,
}

struct RequestFinishedContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    slots: &'a BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    active_cancellations: &'a mut BTreeMap<u32, Cancellation>,
    idle_since: &'a mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &'a mut Stopping,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
    facts: &'a FactPublisher,
}

async fn handle_request_finished<P>(
    event: RequestFinishedEvent,
    context: RequestFinishedContext<'_, P>,
) {
    let RequestFinishedEvent {
        identity,
        request_id,
        result,
        status,
        completion,
        observer,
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
        facts,
    } = context;
    let canceled = active_cancellations
        .remove(&identity.slot_id())
        .and_then(|cancellation| *cancellation.borrow());
    idle_since.remove(&identity.slot_id());
    match result {
        Ok(()) => {
            let Ok(action) = pool.complete(identity, request_id) else {
                if let Some(observer) = observer.as_ref() {
                    observer.mark_dispatch_terminal(Some(&RuntimeError::WorkerUnavailable));
                }
                let _ = completion.send(Err(RuntimeError::WorkerUnavailable));
                return;
            };
            if let Some(observer) = observer.as_ref() {
                observer.mark_dispatch_terminal(None);
            }
            let _ = completion.send(Ok(()));
            if status.is_some() {
                worker_ended(
                    EndedWorker::new(identity, None, status),
                    pool,
                    pending_spawns,
                    operations,
                    facts,
                );
                return;
            }
            let CompletionAction::Stop(reason) = action else {
                idle_since.insert(identity.slot_id(), tokio::time::Instant::now());
                return;
            };
            let Some(operation) = operations.next() else {
                let _ = pool.stop_failed(identity);
                return;
            };
            let intent = StopIntent {
                operation,
                expected: identity,
                grace: Duration::ZERO,
                reason: Some(reason),
            };
            if let Err(error) = send_stop(intent, slots, stopping).await {
                if pool.shutdown_snapshot().phase == ShutdownPhase::Running {
                    let _ = pool.stop_failed(identity);
                }
                error.record(intent, stop_failures);
            }
        }
        Err(error) if status.is_none() => {
            if pool.cleanup_pending(identity, request_id).is_err() {
                if let Some(observer) = observer.as_ref() {
                    observer.mark_dispatch_terminal(Some(&RuntimeError::WorkerUnavailable));
                }
                let _ = completion.send(Err(RuntimeError::WorkerUnavailable));
                return;
            }
            if let Some(observer) = observer.as_ref() {
                observer.mark_dispatch_terminal(Some(&error));
            }
            let reason = failure_reason(&error, canceled);
            let _ = completion.send(Err(error));
            let Some(operation) = operations.next() else {
                let _ = pool.stop_failed(identity);
                return;
            };
            let intent = StopIntent {
                operation,
                expected: identity,
                grace: Duration::ZERO,
                reason,
            };
            if let Err(stop_error) = send_stop(intent, slots, stopping).await {
                if pool.shutdown_snapshot().phase == ShutdownPhase::Running {
                    let _ = pool.stop_failed(identity);
                }
                stop_error.record(intent, stop_failures);
            }
        }
        Err(error) => {
            if let Some(observer) = observer.as_ref() {
                observer.mark_dispatch_terminal(Some(&error));
            }
            let ended = EndedWorker::failed(identity, &error, canceled, status);
            let _ = completion.send(Err(error));
            worker_ended(ended, pool, pending_spawns, operations, facts);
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
    stopping: &'a mut Stopping,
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
                .retain_failed_start(slot_id, generation, Some(identity))
                .is_ok()
            {
                let Some(stop_operation) = operations.next() else {
                    return;
                };
                let intent = StopIntent {
                    operation: stop_operation,
                    expected: identity,
                    grace: Duration::ZERO,
                    reason: Some(WorkerStopReason::StartFailed),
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
                    reason: Some(WorkerStopReason::StartFailed),
                };
                if let Err(error) = send_stop(intent, slots, stopping).await {
                    error.record(intent, stop_failures);
                }
            }
        }
        None => {
            if let Ok(action) = pool.start_failed(slot_id, generation) {
                apply_exit(slot_id, action, pending_spawns, operations);
            }
        }
    }
}

struct StoppedEvent {
    operation: Option<OperationId>,
    identity: WorkerIdentity,
    result: Result<(), RuntimeError>,
    status: Option<ExitStatus>,
}

struct StoppedContext<'a, P> {
    pool: &'a mut WorkerPool<Work<P>>,
    slots: &'a BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    idle_since: &'a mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &'a mut Stopping,
    pending_spawns: &'a mut BTreeMap<u32, SpawnIntent>,
    stop_failures: &'a mut FailureLedger,
    operations: &'a mut OperationAllocator,
    facts: &'a FactPublisher,
}

async fn handle_stopped<P>(
    event: StoppedEvent,
    context: StoppedContext<'_, P>,
) -> Option<RuntimeError> {
    let StoppedEvent {
        operation,
        identity,
        result,
        status,
    } = event;
    let StoppedContext {
        pool,
        slots,
        idle_since,
        stopping,
        pending_spawns,
        stop_failures,
        operations,
        facts,
    } = context;
    let matched_operation = operation.is_some_and(|operation| {
        stopping
            .get(&identity.into())
            .is_some_and(|record| record.intent.operation == operation)
    });
    let record = matched_operation
        .then(|| stopping.remove(&identity.into()))
        .flatten();
    let ended = match (record, &result) {
        (Some(record), _) => EndedWorker::new(identity, record.intent.reason, status),
        (None, Err(error)) => EndedWorker::failed(identity, error, None, status),
        (None, Ok(())) => EndedWorker::new(identity, None, status),
    };
    if result.is_ok() || status.is_some() {
        if let Some(operation) = operation {
            stop_failures.resolve(operation);
        }
        idle_since.remove(&identity.slot_id());
        return worker_ended(ended, pool, pending_spawns, operations, facts);
    }
    let error = result.err()?;
    let failed_operation = operation.or_else(|| operations.next())?;
    stop_failures.record(
        failed_operation,
        FailureSubject::Worker(identity),
        error.to_string(),
    );
    if pool.shutdown_snapshot().phase == ShutdownPhase::Running {
        let _ = pool.stop_failed(identity);
    }
    let retry = StopIntent {
        operation: failed_operation,
        expected: identity,
        grace: Duration::ZERO,
        reason: ended.reason,
    };
    if let Err(retry_error) = send_stop(retry, slots, stopping).await {
        retry_error.record(retry, stop_failures);
    }

    None
}

fn apply_exit(
    slot_id: u32,
    action: ExitAction,
    pending_spawns: &mut BTreeMap<u32, SpawnIntent>,
    operations: &mut OperationAllocator,
) {
    let (generation, due) = match action {
        ExitAction::Restart { generation } => (generation, None),
        ExitAction::Retry { generation, after } => {
            (generation, Some(tokio::time::Instant::now() + after))
        }
        ExitAction::Stop => return,
    };
    let Some(operation) = operations.next() else {
        return;
    };
    pending_spawns.insert(
        slot_id,
        SpawnIntent {
            operation,
            slot_id,
            generation,
            due,
            sent: None,
            epoch: 0,
        },
    );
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
    stopping: &Stopping,
    pending: &mut BTreeMap<u32, SpawnIntent>,
    trace_configuration: Option<&TraceConfiguration>,
    traced_slots: &TracedSlots,
    operations: &mut OperationAllocator,
) {
    let now = tokio::time::Instant::now();
    pending.retain(|slot_id, intent| {
        if intent.due.is_none_or(|due| now < due) {
            return true;
        }
        intent.due = None;

        pool.start_retry(*slot_id).is_ok()
    });

    let ready = pending
        .values()
        .filter(|intent| {
            intent.due.is_none()
                && intent.sent.is_none()
                && !stopping
                    .keys()
                    .any(|identity| identity.slot_id == intent.slot_id)
        })
        .copied()
        .collect::<Vec<_>>();
    for mut intent in ready {
        let slot_id = intent.slot_id;
        intent.epoch = pool.start_epoch();
        let command = SlotCommand::Spawn {
            intent,
            trace_configuration: trace_configuration
                .filter(|_| traced_slots.receives_selection(slot_id))
                .cloned(),
        };
        if let Some(slot) = slots.get(&slot_id) {
            match slot.try_send(command) {
                Ok(()) => {
                    intent.sent = Some(now);
                    pending.insert(slot_id, intent);
                    continue;
                }
                Err(mpsc::error::TrySendError::Full(_)) => continue,
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }

        pending.remove(&slot_id);
        if let Ok(action) = pool.start_failed(slot_id, intent.generation) {
            apply_exit(slot_id, action, pending, operations);
        }
    }
}

fn prune_queued<P>(pool: &mut WorkerPool<Work<P>>) {
    let now = tokio::time::Instant::now();
    // Nobody reads the error of a request whose client left.
    for job in
        pool.remove_queued_if(|job| job.payload.frames.is_closed() || now >= job.payload.deadline)
    {
        let _ = job
            .payload
            .completion
            .send(Err(RuntimeError::RequestTimeout));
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

async fn schedule<P: Serialize + FrameBytes + Send + Sync + 'static>(
    pool: &mut WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    active_cancellations: &mut BTreeMap<u32, Cancellation>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
    traced_slots: &TracedSlots,
) {
    let mut idle_slots = traced_slots.idle(pool.idle_slots());
    while let Some(sampled) = pool.queued_front().map(|job| job.payload.sampled) {
        let Some(slot_id) = idle_slots.take(sampled) else {
            break;
        };
        let Ok(Some(mut lease)) = pool.lease_next(slot_id) else {
            break;
        };
        let demoted = traced_slots.demotes(slot_id, sampled);
        if demoted {
            pool.count_trace_demoted();
        }
        lease.job.payload.trace = sampled && !demoted;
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
    stopping: &mut Stopping,
    stop_failures: &mut FailureLedger,
    operations: &mut OperationAllocator,
    idle_timeout: Option<Duration>,
) {
    let Some(idle_timeout) = idle_timeout else {
        return;
    };
    if pool.shutdown_snapshot().phase != ShutdownPhase::Running {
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
        if pool.recycle_if_idle(identity, idle_for).unwrap_or(false) {
            idle_since.remove(&slot_id);
            let Some(operation) = operations.next() else {
                return;
            };
            let intent = StopIntent {
                operation,
                expected: identity,
                grace: Duration::ZERO,
                reason: Some(WorkerStopReason::IdleTimeout),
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
    stopping: &mut Stopping,
    stop_failures: &mut FailureLedger,
    operations: &mut OperationAllocator,
    deadline: tokio::time::Instant,
) {
    // A slot whose command sender has already been dropped is being retired by
    // that drop, so re-addressing it here would only record a phantom delivery
    // failure against a stop that was never owed.
    let identities = pool
        .status()
        .filter(|status| slots.contains_key(&status.slot_id))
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
            grace: deadline.saturating_duration_since(tokio::time::Instant::now()),
            reason: Some(WorkerStopReason::Shutdown),
        };
        if let Err(error) = send_stop_at(intent, deadline, slots, stopping).await {
            error.record(intent, stop_failures);
        }
    }
}

async fn send_stop<P>(
    intent: StopIntent,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    stopping: &mut Stopping,
) -> Result<(), StopSendError> {
    let requested_deadline = tokio::time::Instant::now() + intent.grace;
    send_stop_at(intent, requested_deadline, slots, stopping).await
}

async fn send_stop_at<P>(
    intent: StopIntent,
    requested_deadline: tokio::time::Instant,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    stopping: &mut Stopping,
) -> Result<(), StopSendError> {
    let key = IdentityKey::from(intent.expected);
    if let Some(existing) = stopping.get(&key) {
        if requested_deadline < *existing.deadline.borrow() {
            existing.deadline.send_replace(requested_deadline);
        }
        return Ok(());
    }

    let Some(slot) = slots.get(&intent.expected.slot_id()) else {
        return Err(StopSendError::Missing);
    };
    let (deadline, receiver) = watch::channel(requested_deadline);
    if slot
        .send(SlotCommand::Stop {
            operation: intent.operation,
            expected: intent.expected,
            deadline: receiver,
        })
        .await
        .is_err()
    {
        return Err(StopSendError::Closed);
    }

    stopping.insert(key, StopRecord { intent, deadline });

    Ok(())
}

fn abandon_queued<P>(pool: &mut WorkerPool<Work<P>>, abandoned_request_ids: &mut Vec<u64>) {
    for job in pool.abandon_queued() {
        abandoned_request_ids.push(job.request_id);
        let _ = job
            .payload
            .completion
            .send(Err(RuntimeError::RequestCanceled));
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

async fn cleanup_bootstrap_pass(children: &mut BTreeMap<u32, OwnedChild>) -> bool {
    let mut reaped = Vec::new();
    for (&slot_id, child) in children.iter_mut() {
        if child.stop().await.is_ok() && !child.is_live() {
            reaped.push(slot_id);
        }
    }

    let made_progress = !reaped.is_empty();
    for slot_id in reaped {
        children.remove(&slot_id);
    }

    made_progress
}

async fn cleanup_bootstrap_children(mut children: BTreeMap<u32, OwnedChild>) {
    let mut backoff = BootstrapCleanupBackoff::default();
    while !children.is_empty() {
        let made_progress = cleanup_bootstrap_pass(&mut children).await;
        if !children.is_empty() {
            tokio::time::sleep(backoff.next_delay(made_progress)).await;
        }
    }
}

struct BootstrapCleanupBackoff {
    delay: Duration,
}

impl Default for BootstrapCleanupBackoff {
    fn default() -> Self {
        Self {
            delay: BOOTSTRAP_RETRY_INITIAL_DELAY,
        }
    }
}

impl BootstrapCleanupBackoff {
    fn next_delay(&mut self, made_progress: bool) -> Duration {
        if made_progress {
            self.delay = BOOTSTRAP_RETRY_INITIAL_DELAY;
        }
        let delay = self.delay;
        self.delay = self.delay.saturating_mul(2).min(BOOTSTRAP_RETRY_MAX_DELAY);

        delay
    }
}

fn publish_status_if_changed<P>(
    status: &watch::Sender<HostSnapshotPublication>,
    facts: &FactPublisher,
    pool: &WorkerPool<P>,
    background_failures: &BackgroundFailures,
    origin: &HostSnapshotOrigin,
    streams: &StreamHub,
) {
    let previous = status.borrow().clone();
    if matches!(
        &previous,
        HostSnapshotPublication::Snapshot(snapshot) if snapshot.phase().is_terminal()
    ) {
        return;
    }
    let current_cursor = previous
        .cursor()
        .cloned()
        .unwrap_or_else(|| origin.initial_cursor());
    let candidate = host_snapshot(pool, background_failures.count(), streams, current_cursor);
    if matches!(
        &previous,
        HostSnapshotPublication::Snapshot(snapshot) if snapshot.same_facts(&candidate)
    ) {
        return;
    }

    let cursor = match &previous {
        HostSnapshotPublication::Snapshot(snapshot) => match snapshot.cursor().next() {
            Some(cursor) => cursor,
            None => {
                status.send_replace(HostSnapshotPublication::Unavailable(
                    HostSnapshotUnavailable::RevisionExhausted {
                        last_complete: snapshot.cursor().clone(),
                    },
                ));
                return;
            }
        },
        HostSnapshotPublication::Unavailable(HostSnapshotUnavailable::RevisionExhausted {
            ..
        }) => return,
        HostSnapshotPublication::Unavailable(_) => origin.initial_cursor(),
    };
    let next = Arc::new(host_snapshot(
        pool,
        background_failures.count(),
        streams,
        cursor,
    ));
    publish_status_facts(
        match &previous {
            HostSnapshotPublication::Snapshot(snapshot) => Some(snapshot.as_ref()),
            HostSnapshotPublication::Unavailable(_) => None,
        },
        &next,
        facts,
    );
    status.send_replace(HostSnapshotPublication::Snapshot(next));
}

fn host_snapshot<P>(
    pool: &WorkerPool<P>,
    background_failures: u64,
    streams: &StreamHub,
    cursor: HostSnapshotCursor,
) -> HostSnapshot {
    HostSnapshot::new(
        cursor,
        pool.shutdown_snapshot().phase,
        pool.status().cloned().collect(),
        pool.queued(),
        background_failures,
    )
    .with_trace_demoted(pool.trace_demoted())
    .with_held_streams(streams.held(), streams.refused())
}

#[cfg(test)]
pub(super) fn host_status<P>(pool: &WorkerPool<P>) -> HostSnapshotPublication {
    HostSnapshotPublication::Snapshot(Arc::new(host_snapshot(
        pool,
        0,
        &StreamHub::new(super::MaintenanceWake::channel().0),
        test_snapshot_origin().initial_cursor(),
    )))
}

#[cfg(test)]
pub(super) fn test_snapshot_origin() -> HostSnapshotOrigin {
    HostSnapshotOrigin::allocate()
}

fn publish_status_facts(
    previous: Option<&HostSnapshot>,
    next: &HostSnapshot,
    facts: &FactPublisher,
) {
    for worker in next.workers() {
        if previous.and_then(|snapshot| {
            snapshot
                .workers()
                .iter()
                .find(|candidate| candidate.slot_id == worker.slot_id)
        }) != Some(worker)
        {
            let _outcome = facts.publish(HostFact::WorkerChanged(worker.clone()));
        }
    }
    if previous.is_some_and(|snapshot| snapshot.phase() != next.phase()) {
        let _outcome = facts.publish(HostFact::ShutdownChanged(next.phase()));
    }
}

#[cfg(test)]
mod tests;
