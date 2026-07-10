use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};

use crate::protocol::{WorkerIdentity, WorkerResponseFrame};
use crate::runtime::{ChildWorker, RuntimeError, WorkerCommand};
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
pub struct HostRuntime<I, P> {
    resolver: ServeResolver,
    admission: mpsc::Sender<AdmissionCommand<P>>,
    control: mpsc::Sender<ControlCommand>,
    status: watch::Receiver<HostStatus>,
    _init: Arc<I>,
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
        let (admission, admission_rx) = mpsc::channel(config.queue().get() as usize);
        let (control, control_rx) = mpsc::channel(8);
        let (ready_tx, ready_rx) = oneshot::channel();

        tokio::spawn(run_supervisor(
            config,
            pool,
            commands,
            Arc::clone(&init),
            admission_rx,
            control_rx,
            status_tx,
            ready_tx,
        ));
        ready_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;

        Ok(Self {
            resolver,
            admission,
            control,
            status,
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
            },
            admitted: admitted_tx,
        };

        self.admission
            .send(command)
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?;
        admitted_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;
        let mut cancellation = CancellationGuard::new(cancel_tx);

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
}

struct AdmissionCommand<P> {
    work: Work<P>,
    admitted: oneshot::Sender<Result<u64, RuntimeError>>,
}

enum ControlCommand {
    RequestShutdown {
        request: ShutdownRequest,
        result: oneshot::Sender<Result<ControlSnapshot, RuntimeError>>,
    },
    WaitStopped(oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>),
}

enum SlotCommand<P> {
    Run {
        lease: Lease<Work<P>>,
        deadline: tokio::time::Instant,
    },
    Spawn(NonZeroU64),
    Stop {
        grace: Duration,
        exit: WorkerExit,
    },
}

enum SlotEvent {
    RequestFinished {
        identity: WorkerIdentity,
        request_id: u64,
        result: Result<(), RuntimeError>,
        child_live: bool,
        completion: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Spawned(WorkerIdentity),
    SpawnFailed {
        slot_id: u32,
        generation: NonZeroU64,
        error: RuntimeError,
    },
    Stopped {
        identity: WorkerIdentity,
        exit: WorkerExit,
        result: Result<(), RuntimeError>,
        child_live: bool,
    },
    Exited {
        identity: WorkerIdentity,
        exit: WorkerExit,
    },
}

#[allow(clippy::too_many_arguments)]
async fn run_supervisor<I, P>(
    config: PoolConfig,
    mut pool: WorkerPool<Work<P>>,
    commands: BTreeMap<u32, WorkerCommand>,
    init: Arc<I>,
    mut admission_rx: mpsc::Receiver<AdmissionCommand<P>>,
    mut control_rx: mpsc::Receiver<ControlCommand>,
    status_tx: watch::Sender<HostStatus>,
    ready: oneshot::Sender<Result<(), RuntimeError>>,
) where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    let mut children = BTreeMap::new();
    for (slot_id, command) in &commands {
        match ChildWorker::spawn(
            command,
            *slot_id,
            NonZeroU64::MIN,
            init.as_ref().clone(),
            config.startup_timeout(),
        )
        .await
        {
            Ok(child) => {
                pool.mark_ready(child.identity())
                    .expect("starting slot identity");
                children.insert(*slot_id, child);
            }
            Err(error) => {
                let cleanup = stop_startup_children(&mut children).await;
                let result = match cleanup {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(RuntimeError::StartupCleanup {
                        startup: Box::new(error),
                        cleanup: Box::new(cleanup),
                    }),
                };
                let _ = ready.send(result);

                return;
            }
        }
    }

    let event_capacity = commands.len().saturating_mul(4).max(1);
    let (event_tx, mut event_rx) = mpsc::channel(event_capacity);
    let mut slots = BTreeMap::new();
    for (slot_id, child) in children {
        let (slot_tx, slot_rx) = mpsc::channel(1);
        let command = commands.get(&slot_id).expect("slot command").clone();

        tokio::spawn(run_slot(
            slot_id,
            child,
            command,
            Arc::clone(&init),
            config.startup_timeout(),
            slot_rx,
            event_tx.clone(),
        ));
        slots.insert(slot_id, slot_tx);
    }
    drop(event_tx);
    publish_status(&status_tx, &pool);
    if ready.send(Ok(())).is_err() {
        begin_forced_shutdown(&mut pool);
    }

    let mut next_request_id = 0_u64;
    let mut active_cancellations = BTreeMap::new();
    let mut idle_since = slots
        .keys()
        .map(|slot_id| (*slot_id, tokio::time::Instant::now()))
        .collect::<BTreeMap<_, _>>();
    let mut stopping = BTreeSet::new();
    let mut shutdown_started = None;
    let mut shutdown_waiters = Vec::new();
    let mut completed_shutdown: Option<ShutdownOutcome> = None;
    let mut abandoned_request_ids = Vec::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(5));
    let mut admission_open = true;
    let mut control_open = true;

    loop {
        tokio::select! {
            biased;
            command = control_rx.recv(), if control_open => match command {
                Some(ControlCommand::RequestShutdown { request, result }) => {
                    shutdown_started.get_or_insert_with(tokio::time::Instant::now);
                    let snapshot = pool.request_shutdown(request).map_err(RuntimeError::from);
                    let _ = result.send(snapshot);
                }
                Some(ControlCommand::WaitStopped(waiter)) => {
                    if let Some(outcome) = completed_shutdown.as_ref() {
                        let _ = waiter.send(Ok(outcome.clone()));
                    } else {
                        shutdown_waiters.push(waiter);
                    }
                }
                None => control_open = false,
            },
            event = event_rx.recv() => {
                if let Some(event) = event {
                    handle_slot_event(
                        event,
                        &mut pool,
                        &slots,
                        &mut active_cancellations,
                        &mut idle_since,
                        &mut stopping,
                    ).await;
                }
            }
            command = admission_rx.recv(), if admission_open => match command {
                Some(command) => {
                    let request_id = next_request_id.checked_add(1);
                    let result = match request_id {
                        Some(request_id) => pool
                            .admit(Job { request_id, payload: command.work })
                            .map(|()| {
                                next_request_id = request_id;
                                request_id
                            })
                            .map_err(RuntimeError::from),
                        None => Err(RuntimeError::RequestIdExhausted),
                    };
                    let _ = command.admitted.send(result);
                }
                None => admission_open = false,
            },
            _ = ticker.tick() => {}
        }

        if !admission_open && !control_open && shutdown_started.is_none() {
            shutdown_started = Some(tokio::time::Instant::now());
            begin_forced_shutdown(&mut pool);
        }

        if let Some(started) = shutdown_started {
            let snapshot = pool.advance_shutdown(started.elapsed());
            if matches!(
                snapshot.phase,
                ShutdownPhase::Cancelling | ShutdownPhase::Forced
            ) {
                for cancellation in active_cancellations.values() {
                    let _ = cancellation.send(true);
                }
                abandon_queued(&mut pool, &mut abandoned_request_ids);
            }
        }

        schedule(
            &mut pool,
            &slots,
            config.request_timeout(),
            &mut active_cancellations,
            &mut idle_since,
        )
        .await;

        recycle_expired_idle(
            &mut pool,
            &slots,
            &mut idle_since,
            &mut stopping,
            config.idle_timeout(),
        )
        .await;

        let shutting_down = shutdown_started.is_some();
        if shutting_down && pool.queued() == 0 && !pool.has_active_leases() {
            stop_live_slots(&pool, &slots, &mut stopping, config.shutdown_grace()).await;
        }

        if shutting_down
            && completed_shutdown.is_none()
            && !pool.has_owned_workers()
            && !pool.has_active_leases()
        {
            let (snapshot, abandoned) = pool.finish_shutdown();
            abandoned_request_ids.extend(abandoned.into_iter().map(|job| job.request_id));
            let outcome = ShutdownOutcome {
                snapshot,
                abandoned_request_ids: abandoned_request_ids.clone(),
            };

            for waiter in shutdown_waiters.drain(..) {
                let _ = waiter.send(Ok(outcome.clone()));
            }
            completed_shutdown = Some(outcome);
            publish_status(&status_tx, &pool);
        }

        publish_status(&status_tx, &pool);

        if completed_shutdown.is_some() && !admission_open && !control_open {
            break;
        }
    }
}

async fn run_slot<I, P>(
    slot_id: u32,
    child: ChildWorker,
    command: WorkerCommand,
    init: Arc<I>,
    startup_timeout: Duration,
    mut commands: mpsc::Receiver<SlotCommand<P>>,
    events: mpsc::Sender<SlotEvent>,
) where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
{
    let mut child = Some(child);
    let mut ticker = tokio::time::interval(Duration::from_millis(10));

    loop {
        tokio::select! {
            command_message = commands.recv() => {
                let Some(command_message) = command_message else {
                    if let Some(child) = child.as_mut() && child.is_live() {
                        let _ = child.stop(Duration::ZERO).await;
                    }

                    break;
                };

                match command_message {
                    SlotCommand::Run { lease, deadline } => {
                        let identity = lease.worker;
                        let request_id = lease.job.request_id;
                        let Work {
                            payload,
                            frames,
                            cancel_tx: _,
                            cancelled,
                            completion,
                        } = lease.job.payload;
                        let current = child.as_mut().expect("leased slot owns child");
                        let result = current
                            .execute(request_id, &payload, deadline, cancelled, frames)
                            .await;
                        let child_live = current.is_live();
                        if !child_live {
                            child = None;
                        }
                        let _ = events
                            .send(SlotEvent::RequestFinished {
                                identity,
                                request_id,
                                result,
                                child_live,
                                completion,
                            })
                            .await;
                    }
                    SlotCommand::Spawn(generation) => {
                        match ChildWorker::spawn(
                            &command,
                            slot_id,
                            generation,
                            init.as_ref().clone(),
                            startup_timeout,
                        )
                        .await
                        {
                            Ok(spawned) => {
                                let identity = spawned.identity();
                                child = Some(spawned);
                                let _ = events.send(SlotEvent::Spawned(identity)).await;
                            }
                            Err(error) => {
                                let _ = events
                                    .send(SlotEvent::SpawnFailed {
                                        slot_id,
                                        generation,
                                        error,
                                    })
                                    .await;
                            }
                        }
                    }
                    SlotCommand::Stop { grace, exit } => {
                        let current = child.as_mut().expect("live slot owns child");
                        let identity = current.identity();
                        let result = current.stop(grace).await.map(|_| ());
                        let child_live = current.is_live();
                        if !child_live {
                            child = None;
                        }
                        let _ = events
                            .send(SlotEvent::Stopped {
                                identity,
                                exit,
                                result,
                                child_live,
                            })
                            .await;
                    }
                }
            }
            _ = ticker.tick() => {
                let Some(current) = child.as_mut() else {
                    continue;
                };
                let identity = current.identity();
                match current.try_wait() {
                    Ok(Some(status)) => {
                        let exit = if status.success() {
                            WorkerExit::Clean
                        } else {
                            WorkerExit::Crash
                        };
                        child = None;
                        let _ = events.send(SlotEvent::Exited { identity, exit }).await;
                    }
                    Ok(None) => {}
                    Err(_) => {}
                }
            }
        }
    }
}

async fn handle_slot_event<P: Serialize + Send + Sync + 'static>(
    event: SlotEvent,
    pool: &mut WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    active_cancellations: &mut BTreeMap<u32, watch::Sender<bool>>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &mut BTreeSet<u32>,
) {
    match event {
        SlotEvent::RequestFinished {
            identity,
            request_id,
            result,
            child_live,
            completion,
        } => {
            active_cancellations.remove(&identity.slot_id());
            idle_since.remove(&identity.slot_id());
            match result {
                Ok(()) => {
                    let action = pool
                        .complete(identity, request_id)
                        .expect("exact completed lease");
                    let _ = completion.send(Ok(()));
                    if matches!(action, CompletionAction::Recycle | CompletionAction::Stop) {
                        send_stop(
                            identity.slot_id(),
                            slots,
                            stopping,
                            Duration::ZERO,
                            WorkerExit::Recycle,
                        )
                        .await;
                    } else {
                        idle_since.insert(identity.slot_id(), tokio::time::Instant::now());
                    }
                }
                Err(error) if child_live => {
                    pool.cleanup_pending(identity, request_id)
                        .expect("exact cleanup-pending lease");
                    let _ = completion.send(Err(error));
                    send_stop(
                        identity.slot_id(),
                        slots,
                        stopping,
                        Duration::ZERO,
                        WorkerExit::Crash,
                    )
                    .await;
                }
                Err(error) => {
                    let action = record_exit(pool, identity, WorkerExit::Crash);
                    let _ = completion.send(Err(error));
                    apply_exit(identity.slot_id(), action, slots).await;
                }
            }
        }
        SlotEvent::Spawned(identity) => {
            pool.mark_ready(identity).expect("exact spawned generation");
            idle_since.insert(identity.slot_id(), tokio::time::Instant::now());
        }
        SlotEvent::SpawnFailed {
            slot_id,
            generation,
            error,
        } => {
            pool.start_failed(slot_id, generation)
                .expect("exact failed generation");
            let _ = error;
        }
        SlotEvent::Stopped {
            identity,
            exit,
            result,
            child_live,
        } => {
            stopping.remove(&identity.slot_id());
            if result.is_ok() || !child_live {
                idle_since.remove(&identity.slot_id());
                let action = record_exit(pool, identity, exit);
                apply_exit(identity.slot_id(), action, slots).await;
            } else {
                send_stop(identity.slot_id(), slots, stopping, Duration::ZERO, exit).await;
            }
        }
        SlotEvent::Exited { identity, exit } => {
            stopping.remove(&identity.slot_id());
            idle_since.remove(&identity.slot_id());
            let action = record_exit(pool, identity, exit);
            apply_exit(identity.slot_id(), action, slots).await;
        }
    }
}

fn record_exit<P>(
    pool: &mut WorkerPool<Work<P>>,
    identity: WorkerIdentity,
    exit: WorkerExit,
) -> ExitAction {
    if pool.control_snapshot().phase == ShutdownPhase::Running {
        pool.worker_exited(identity, exit)
            .expect("exact worker exit")
    } else {
        pool.worker_exited_during_shutdown(identity, exit)
            .expect("exact shutdown exit")
    }
}

async fn apply_exit<P>(
    slot_id: u32,
    action: ExitAction,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
) {
    if let ExitAction::Restart { generation } = action
        && let Some(slot) = slots.get(&slot_id)
    {
        let _ = slot.send(SlotCommand::Spawn(generation)).await;
    }
}

async fn schedule<P: Serialize + Send + Sync + 'static>(
    pool: &mut WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    timeout: Duration,
    active_cancellations: &mut BTreeMap<u32, watch::Sender<bool>>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
) {
    let idle_slots = pool.idle_slots().collect::<Vec<_>>();
    for slot_id in idle_slots {
        let Some(lease) = pool.lease_next(slot_id).expect("known idle slot") else {
            break;
        };
        let cancellation = lease.job.payload.cancel_tx.clone();
        let deadline = tokio::time::Instant::now() + timeout;

        active_cancellations.insert(slot_id, cancellation);
        idle_since.remove(&slot_id);
        slots
            .get(&slot_id)
            .expect("slot actor")
            .send(SlotCommand::Run { lease, deadline })
            .await
            .expect("slot actor remains available");
    }
}

async fn recycle_expired_idle<P>(
    pool: &mut WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    idle_since: &mut BTreeMap<u32, tokio::time::Instant>,
    stopping: &mut BTreeSet<u32>,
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
            send_stop(
                slot_id,
                slots,
                stopping,
                Duration::ZERO,
                WorkerExit::Recycle,
            )
            .await;
        }
    }
}

async fn stop_live_slots<P>(
    pool: &WorkerPool<Work<P>>,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    stopping: &mut BTreeSet<u32>,
    grace: Duration,
) {
    let slot_ids = pool
        .status()
        .filter(|status| status.pid.is_some() && status.state != WorkerState::Leased)
        .map(|status| status.slot_id)
        .collect::<Vec<_>>();

    for slot_id in slot_ids {
        send_stop(slot_id, slots, stopping, grace, WorkerExit::Recycle).await;
    }
}

async fn send_stop<P>(
    slot_id: u32,
    slots: &BTreeMap<u32, mpsc::Sender<SlotCommand<P>>>,
    stopping: &mut BTreeSet<u32>,
    grace: Duration,
    exit: WorkerExit,
) {
    if stopping.insert(slot_id)
        && let Some(slot) = slots.get(&slot_id)
    {
        let _ = slot.send(SlotCommand::Stop { grace, exit }).await;
    }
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

fn begin_forced_shutdown<P>(pool: &mut WorkerPool<Work<P>>) {
    let _ = pool.request_shutdown(ShutdownRequest::forced(Some("runtime dropped".to_string())));
}

async fn stop_startup_children(
    children: &mut BTreeMap<u32, ChildWorker>,
) -> Result<(), RuntimeError> {
    let mut failures = Vec::new();

    for (slot_id, child) in children {
        if let Err(error) = child.stop(Duration::ZERO).await {
            failures.push((*slot_id, error.to_string()));
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(RuntimeError::StopFailures(failures))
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
