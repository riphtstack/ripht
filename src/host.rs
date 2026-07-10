use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use serde::Serialize;

use crate::protocol::WorkerResponseFrame;
use crate::runtime::{ChildWorker, RuntimeError, WorkerCommand};
use crate::{
    CompletionAction, ControlSnapshot, ExitAction, Job, PoolConfig, ServePlan, ServeRequest,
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
pub struct ShutdownOutcome<P> {
    /// Final stopped control state.
    pub snapshot: ControlSnapshot,
    /// Admitted requests abandoned by forced or deadline-driven termination.
    pub abandoned: Vec<Job<P>>,
}

/// Concrete owner of request resolution, bounded admission, and child processes.
pub struct HostRuntime<I, P> {
    config: PoolConfig,
    init: I,
    commands: BTreeMap<u32, WorkerCommand>,
    pool: WorkerPool<P>,
    children: BTreeMap<u32, ChildWorker>,
    resolver: ServeResolver,
    next_request_id: u64,
}

impl<I, P> HostRuntime<I, P>
where
    I: Clone + Serialize,
    P: Serialize,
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
            .collect();
        let mut runtime = Self {
            config,
            init,
            commands,
            pool,
            children: BTreeMap::new(),
            resolver,
            next_request_id: 0,
        };

        for slot_id in 0..count.get() {
            if let Err(error) = runtime.spawn(slot_id, NonZeroU64::MIN).await {
                if let Err(cleanup) = runtime.stop_children(Duration::ZERO, None).await {
                    return Err(RuntimeError::StartupCleanup {
                        startup: Box::new(error),
                        cleanup: Box::new(cleanup),
                    });
                }

                return Err(error);
            }
        }

        Ok(runtime)
    }

    /// Resolves a request without executing PHP or reading a static body.
    pub fn resolve(&self, request: &ServeRequest) -> ServePlan {
        self.resolver.resolve(request)
    }

    /// Admits a projected request to the bounded FIFO queue.
    pub fn admit(&mut self, payload: P) -> Result<u64, RuntimeError> {
        let request_id = self
            .next_request_id
            .checked_add(1)
            .ok_or(RuntimeError::RequestIdExhausted)?;

        self.pool.admit(Job {
            request_id,
            payload,
        })?;
        self.next_request_id = request_id;

        Ok(request_id)
    }

    /// Dispatches the oldest queued request on one idle slot and emits its frames.
    pub async fn dispatch_next(
        &mut self,
        slot_id: u32,
        emit: impl FnMut(&WorkerResponseFrame) -> Result<(), RuntimeError>,
    ) -> Result<Option<CompletionAction>, RuntimeError> {
        self.dispatch_next_with_timeout(slot_id, self.config.request_timeout(), true, emit)
            .await
    }

    /// Projects, admits, dispatches, and completes one dynamic request.
    pub async fn dispatch<Request, Adapter>(
        &mut self,
        request: Request,
        mut adapter: Adapter,
    ) -> Result<Adapter::Response, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P>,
    {
        let slot_id = self
            .pool
            .status()
            .find(|status| status.state == WorkerState::Idle)
            .map(|status| status.slot_id)
            .ok_or(RuntimeError::NoIdleWorker)?;
        let payload = adapter.project(request)?;
        self.admit(payload)?;
        self.dispatch_next(slot_id, |frame| adapter.emit(frame))
            .await?
            .ok_or(RuntimeError::NoQueuedRequest)?;

        adapter.finish()
    }

    /// Reaps exited children and applies the configured restart policy.
    pub async fn poll_exits(&mut self) -> Result<(), RuntimeError> {
        let mut exited = Vec::new();
        for (slot_id, child) in &mut self.children {
            if let Some(status) = child.try_wait()? {
                exited.push((*slot_id, child.identity(), status));
            }
        }

        for (slot_id, identity, status) in exited {
            self.children.remove(&slot_id);
            let exit = if status.success() {
                WorkerExit::Clean
            } else {
                WorkerExit::Crash
            };
            let action = self.pool.worker_exited(identity, exit)?;
            self.apply_exit(slot_id, action).await?;
        }

        Ok(())
    }

    /// Recycles an exact idle worker when its configured idle interval expires.
    pub async fn recycle_idle(
        &mut self,
        slot_id: u32,
        idle_for: Duration,
    ) -> Result<bool, RuntimeError> {
        let identity = self.child(slot_id)?.identity();
        if !self.pool.idle_expired(identity, idle_for)? {
            return Ok(false);
        }

        self.stop_and_record(slot_id, WorkerExit::Recycle).await?;

        Ok(true)
    }

    /// Returns a point-in-time host and worker snapshot.
    pub fn status(&self) -> HostStatus {
        HostStatus {
            control: self.pool.control_snapshot(),
            workers: self.pool.status().cloned().collect(),
            queued: self.pool.queued(),
        }
    }

    /// Drains admitted work, then stops and reaps every exact child.
    ///
    /// Callers must await this method before dropping the runtime. Dropping the
    /// shutdown future does not provide an asynchronous reap guarantee.
    pub async fn shutdown(
        &mut self,
        request: ShutdownRequest,
        mut emit: impl FnMut(u64, &WorkerResponseFrame) -> Result<(), RuntimeError>,
    ) -> Result<ShutdownOutcome<P>, RuntimeError> {
        let started = tokio::time::Instant::now();
        let mut snapshot = self.pool.request_shutdown(request)?;

        while snapshot.phase == ShutdownPhase::Draining && self.pool.queued() > 0 {
            let Some(slot_id) = self
                .pool
                .status()
                .find(|status| matches!(status.state, WorkerState::Idle | WorkerState::Draining))
                .map(|status| status.slot_id)
            else {
                break;
            };
            let timeout = deadline_timeout(
                self.config.request_timeout(),
                snapshot.soft_deadline,
                started.elapsed(),
            );
            let request_id = self
                .pool
                .next_request_id()
                .ok_or(RuntimeError::NoQueuedRequest)?;
            let result = self
                .dispatch_next_with_timeout(slot_id, timeout, false, |frame| {
                    emit(request_id, frame)
                })
                .await;

            snapshot = self.pool.advance_shutdown(started.elapsed());
            if let Err(error) = result {
                if snapshot.phase == ShutdownPhase::Draining {
                    let deadline = hard_deadline_instant(started, snapshot.hard_deadline);
                    self.stop_children(self.config.shutdown_grace(), deadline)
                        .await?;

                    return Err(error);
                }

                break;
            }
        }

        snapshot = self.pool.advance_shutdown(started.elapsed());
        let deadline = hard_deadline_instant(started, snapshot.hard_deadline);
        let grace = if snapshot.phase == ShutdownPhase::Forced {
            Duration::ZERO
        } else {
            self.config.shutdown_grace()
        };
        self.stop_children(grace, deadline).await?;
        let (snapshot, abandoned) = self.pool.finish_shutdown();

        Ok(ShutdownOutcome {
            snapshot,
            abandoned,
        })
    }

    async fn dispatch_next_with_timeout(
        &mut self,
        slot_id: u32,
        timeout: Duration,
        restart_on_failure: bool,
        mut emit: impl FnMut(&WorkerResponseFrame) -> Result<(), RuntimeError>,
    ) -> Result<Option<CompletionAction>, RuntimeError> {
        let Some(lease) = self.pool.lease_next(slot_id)? else {
            return Ok(None);
        };
        let mut child = self
            .children
            .remove(&slot_id)
            .ok_or(RuntimeError::MissingChild(slot_id))?;
        let result = child
            .execute(lease.job.request_id, &lease.job.payload, timeout, &mut emit)
            .await;

        if let Err(error) = result {
            let action = if restart_on_failure {
                self.pool.worker_exited(lease.worker, WorkerExit::Crash)?
            } else {
                self.pool
                    .worker_exited_during_shutdown(lease.worker, WorkerExit::Crash)?
            };
            self.apply_exit(slot_id, action).await?;

            return Err(error);
        }

        self.children.insert(slot_id, child);
        let action = self.pool.complete(lease.worker, lease.job.request_id)?;
        if matches!(action, CompletionAction::Recycle | CompletionAction::Stop) {
            self.stop_and_record(slot_id, WorkerExit::Recycle).await?;
        }

        Ok(Some(action))
    }

    async fn spawn(&mut self, slot_id: u32, generation: NonZeroU64) -> Result<(), RuntimeError> {
        let command = self
            .commands
            .get(&slot_id)
            .ok_or(RuntimeError::MissingCommand(slot_id))?;
        let child = ChildWorker::spawn(
            command,
            slot_id,
            generation,
            self.init.clone(),
            self.config.startup_timeout(),
        )
        .await?;
        let identity = child.identity();

        self.pool.mark_ready(identity)?;
        self.children.insert(slot_id, child);

        Ok(())
    }

    async fn stop_and_record(
        &mut self,
        slot_id: u32,
        exit: WorkerExit,
    ) -> Result<(), RuntimeError> {
        let child = self
            .children
            .get_mut(&slot_id)
            .ok_or(RuntimeError::MissingChild(slot_id))?;
        let identity = child.identity();

        child.stop(self.config.shutdown_grace()).await?;
        self.children.remove(&slot_id);
        let action = self.pool.worker_exited(identity, exit)?;
        self.apply_exit(slot_id, action).await
    }

    async fn apply_exit(&mut self, slot_id: u32, action: ExitAction) -> Result<(), RuntimeError> {
        if let ExitAction::Restart { generation } = action {
            self.spawn(slot_id, generation).await?;
        }

        Ok(())
    }

    async fn stop_children(
        &mut self,
        grace: Duration,
        hard_deadline: Option<tokio::time::Instant>,
    ) -> Result<(), RuntimeError> {
        let slots = self.children.keys().copied().collect::<Vec<_>>();
        let mut failures = Vec::new();

        for slot_id in slots {
            let remaining = hard_deadline
                .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()));
            let slot_grace = remaining.map_or(grace, |remaining| grace.min(remaining));
            let child = self
                .children
                .get_mut(&slot_id)
                .expect("collected slot remains present");
            let identity = child.identity();
            match child.stop(slot_grace).await {
                Ok(_) => {
                    self.children.remove(&slot_id);
                    if let Err(error) = self
                        .pool
                        .worker_exited_during_shutdown(identity, WorkerExit::Recycle)
                    {
                        failures.push((slot_id, error.to_string()));
                    }
                }
                Err(error) => failures.push((slot_id, error.to_string())),
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(RuntimeError::StopFailures(failures))
        }
    }

    fn child(&mut self, slot_id: u32) -> Result<&mut ChildWorker, RuntimeError> {
        self.children
            .get_mut(&slot_id)
            .ok_or(RuntimeError::MissingChild(slot_id))
    }
}

fn deadline_timeout(
    request_timeout: Duration,
    deadline: Option<Duration>,
    elapsed: Duration,
) -> Duration {
    deadline
        .map(|deadline| deadline.saturating_sub(elapsed).min(request_timeout))
        .unwrap_or(request_timeout)
}

fn hard_deadline_instant(
    started: tokio::time::Instant,
    hard_deadline: Option<Duration>,
) -> Option<tokio::time::Instant> {
    hard_deadline.map(|deadline| started + deadline)
}
