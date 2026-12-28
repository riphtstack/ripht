//! Per-slot worker actor: owns one child process, one lease at a time.
//!
//! Each slot task loops on `SlotCommand`s from the supervisor, drives the
//! child's stdin/stdout frames for one request at a time, and reports
//! `SlotEvent`s back. The child handle is the only place signals are sent
//! from, so a recycled OS pid can never be targeted.

use std::any::Any;
use std::future::Future;
use std::num::NonZeroU64;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use super::supervisor::{OperationId, SpawnIntent};
use super::{TraceConfiguration, Work, startup_cancelled};
use crate::WorkerExit;
use crate::access::AccessObserver;
use crate::pool::{Job, Lease};
use crate::runtime::{
    ChildWorker, FailedSpawnChild, IdleEvent, RequestSinks, RuntimeError, WorkerCommand,
    WorkerTraceConfigurator,
};
#[cfg(windows)]
use ripht_php_protocol::WORKER_ROLL_ENV;
use ripht_php_protocol::WorkerIdentity;

// Retry cadence for the three externally-paced operations: reaping the child
// of a failed spawn, reaping a child that has not exited yet, and re-sending
// a stop that could not be delivered.
const FAILED_SPAWN_RETRY_DELAY: Duration = Duration::from_millis(100);
const CHILD_WAIT_RETRY_DELAY: Duration = Duration::from_millis(100);
const STOP_RETRY_DELAY: Duration = Duration::from_millis(100);
pub(super) const TRACE_CONFIGURATION_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) enum SlotCommand<P> {
    Run {
        expected: WorkerIdentity,
        lease: Lease<Work<P>>,
    },
    Spawn {
        intent: SpawnIntent,
        trace_configuration: Option<TraceConfiguration>,
    },
    Stop {
        operation: OperationId,
        expected: WorkerIdentity,
        deadline: watch::Receiver<tokio::time::Instant>,
        exit: WorkerExit,
    },
    #[cfg(all(test, unix))]
    Panic,
}

pub(super) enum SlotEvent<P> {
    RequestFinished {
        identity: WorkerIdentity,
        request_id: u64,
        result: Result<(), RuntimeError>,
        /// How the process ended; `None` while it runs.
        status: Option<ExitStatus>,
        completion: oneshot::Sender<Result<(), RuntimeError>>,
        observer: Option<AccessObserver>,
    },
    RunRejected {
        expected: WorkerIdentity,
        lease: Lease<Work<P>>,
    },
    Spawned {
        operation: OperationId,
        identity: WorkerIdentity,
        /// Roll epoch of the template the worker was forked from.
        template_epoch: Option<u64>,
        trace_generation: Option<u64>,
        trace_configurator: WorkerTraceConfigurator,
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
        /// How the process ended; `None` while it runs.
        status: Option<ExitStatus>,
    },
    Exited {
        identity: WorkerIdentity,
        exit: WorkerExit,
        status: ExitStatus,
    },
    /// Every PHP child the worker starts ahead of requests has booted.
    Prespawned {
        identity: WorkerIdentity,
        children: u32,
    },
    StopRejected {
        operation: OperationId,
        expected: WorkerIdentity,
    },
    FailedSpawnReaped {
        operation: OperationId,
        slot_id: u32,
        generation: NonZeroU64,
        result: Result<(), RuntimeError>,
        child_live: bool,
    },
}

pub(super) enum OwnedChild {
    Ready(ChildWorker),
    Failed {
        operation: OperationId,
        generation: NonZeroU64,
        child: FailedSpawnChild,
    },
}

pub(super) type SharedChild = Arc<Mutex<Option<OwnedChild>>>;

impl OwnedChild {
    pub(super) fn identity(&self) -> Option<WorkerIdentity> {
        match self {
            Self::Ready(child) => Some(child.identity()),
            Self::Failed { child, .. } => child.identity(),
        }
    }

    pub(super) fn is_live(&self) -> bool {
        match self {
            Self::Ready(child) => child.is_live(),
            Self::Failed { child, .. } => child.is_live(),
        }
    }

    pub(super) async fn stop(&mut self) -> Result<(), RuntimeError> {
        match self {
            Self::Ready(child) => child.stop(Duration::ZERO).await.map(|_| ()),
            Self::Failed { child, .. } => child.stop().await,
        }
    }

    pub(super) fn generation(&self) -> NonZeroU64 {
        match self {
            Self::Ready(child) => child.identity().generation(),
            Self::Failed { generation, .. } => *generation,
        }
    }
}

pub(super) struct SlotExit {
    pub(super) slot_id: u32,
    pub(super) identity: Option<WorkerIdentity>,
    pub(super) generation: Option<NonZeroU64>,
    /// How the slot's process ended; `None` without a reaped worker.
    pub(super) status: Option<ExitStatus>,
    pub(super) retained: Option<OwnedChild>,
    pub(super) cleanup: Result<(), RuntimeError>,
    pub(super) actor_failure: Option<String>,
}

pub(super) fn matches_expected_identity(
    actual: Option<WorkerIdentity>,
    expected: WorkerIdentity,
) -> bool {
    actual == Some(expected)
}

enum SlotFlow {
    Continue,
    Break,
}

/// What ends a worker's start before the worker is ready.
#[derive(Clone)]
pub(super) struct StartLimits {
    pub(super) timeout: Duration,
    pub(super) canceled: watch::Receiver<bool>,
}

struct SlotActor<I, P> {
    slot_id: u32,
    command: WorkerCommand,
    init: Arc<I>,
    start_limits: StartLimits,
    commands: mpsc::Receiver<SlotCommand<P>>,
    events: mpsc::Sender<SlotEvent<P>>,
    failed_retry_at: Option<tokio::time::Instant>,
    child_wait_retry_at: Option<tokio::time::Instant>,
    stop_retry_at: Option<tokio::time::Instant>,
}

enum SlotWake<P> {
    Command(Option<SlotCommand<P>>),
    Child(Result<IdleEvent, RuntimeError>),
    RetryChildWait,
}

pub(super) async fn run_slot<I, P>(
    slot_id: u32,
    owner: SharedChild,
    command: WorkerCommand,
    init: Arc<I>,
    start_limits: StartLimits,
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
        start_limits,
        commands,
        events,
        failed_retry_at: None,
        child_wait_retry_at: None,
        stop_retry_at: None,
    };
    // The actor body is fallible host logic; a panic in it must not kill
    // the slot task silently — catch it, record it as the slot's failure,
    // and still run finish_slot so the child is stopped and reaped. The
    // AssertUnwindSafe is sound because neither `actor` nor `child` is
    // observed again on the panic path except by finish_slot, which only
    // stops/reaps the child handle.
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
            if matches!(child, Some(OwnedChild::Failed { .. })) {
                let retry_at = self
                    .failed_retry_at
                    .unwrap_or_else(tokio::time::Instant::now);
                let flow = tokio::select! {
                    command = self.commands.recv() => match command {
                        Some(command) => self.handle_command(command, child).await,
                        None => SlotFlow::Break,
                    },
                    _ = tokio::time::sleep_until(retry_at) => self.reap_failed_spawn(child).await,
                };
                if matches!(flow, SlotFlow::Break) {
                    return;
                }
                self.failed_retry_at = child
                    .as_ref()
                    .is_some_and(OwnedChild::is_live)
                    .then(|| tokio::time::Instant::now() + FAILED_SPAWN_RETRY_DELAY);

                continue;
            }

            let wake = match child.as_mut() {
                Some(OwnedChild::Ready(current)) => {
                    if let Some(retry_at) = self.child_wait_retry_at {
                        tokio::select! {
                            biased;
                            command = self.commands.recv() => SlotWake::Command(command),
                            _ = tokio::time::sleep_until(retry_at) => SlotWake::RetryChildWait,
                        }
                    } else {
                        tokio::select! {
                            biased;
                            command = self.commands.recv() => SlotWake::Command(command),
                            event = current.next_event() => SlotWake::Child(event),
                        }
                    }
                }
                Some(OwnedChild::Failed { .. }) => unreachable!("failed spawn handled above"),
                None => SlotWake::Command(self.commands.recv().await),
            };
            let flow = match wake {
                SlotWake::Command(Some(command)) => self.handle_command(command, child).await,
                SlotWake::Command(None) => SlotFlow::Break,
                SlotWake::Child(event) => self.handle_child_event(event, child).await,
                SlotWake::RetryChildWait => {
                    self.child_wait_retry_at = None;
                    SlotFlow::Continue
                }
            };
            if matches!(flow, SlotFlow::Break) {
                return;
            }
        }
    }

    async fn handle_command(
        &mut self,
        command: SlotCommand<P>,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
        match command {
            SlotCommand::Run { expected, lease } => self.run_request(expected, lease, child).await,
            SlotCommand::Spawn {
                intent,
                trace_configuration,
            } => self.spawn(intent, trace_configuration, child).await,
            SlotCommand::Stop {
                operation,
                expected,
                deadline,
                exit,
            } => {
                if let Some(retry_at) = self.stop_retry_at.take() {
                    tokio::time::sleep_until(retry_at).await;
                }
                self.stop(operation, expected, deadline, exit, child).await
            }
            #[cfg(all(test, unix))]
            SlotCommand::Panic => panic!("injected slot actor panic"),
        }
    }

    async fn run_request(
        &mut self,
        expected: WorkerIdentity,
        lease: Lease<Work<P>>,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
        let actual = child.as_ref().and_then(OwnedChild::identity);
        if !matches_expected_identity(actual, expected) || lease.worker != expected {
            return self.send(SlotEvent::RunRejected { expected, lease }).await;
        }
        let identity = lease.worker;
        let request_id = lease.job.request_id;
        let Work {
            payload,
            frames,
            cancel_tx,
            cancelled,
            completion,
            worker_control,
            host_port,
            observer,
            _permit: permit,
            deadline,
            sampled,
            trace,
        } = lease.job.payload;
        let Some(OwnedChild::Ready(current)) = child.as_mut() else {
            return self
                .send(SlotEvent::RunRejected {
                    expected,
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
                                worker_control,
                                host_port,
                                observer,
                                _permit: permit,
                                deadline,
                                sampled,
                                trace,
                            },
                        },
                    },
                })
                .await;
        };
        let events = &self.events;
        let result = current
            .execute(
                request_id,
                &payload,
                trace,
                deadline,
                cancelled,
                RequestSinks {
                    frames,
                    control: worker_control,
                    host_port: host_port.as_ref(),
                    prespawned: |children| async move {
                        let _ = events
                            .send(SlotEvent::Prespawned { identity, children })
                            .await;
                    },
                },
            )
            .await;
        let status = current.exit_status();
        if status.is_some() {
            *child = None;
            self.clear_child_retry_state();
        }
        let flow = self
            .send(SlotEvent::RequestFinished {
                identity,
                request_id,
                result,
                status,
                completion,
                observer: observer.into_observer(),
            })
            .await;
        drop(permit);

        // A worker can only fork while it is executing application code, so a
        // request boundary is the one moment worth spending a process census
        // on: the tree has just had its only chance to change, and the worker
        // is known to have survived doing it. An idle worker is skipped
        // entirely, and a busy one pays at most once per interval. Everything
        // after the permit, so admission and the response never wait on it.
        if let Some(OwnedChild::Ready(current)) = child.as_mut()
            && current.is_descendant_read_due()
        {
            current.read_descendants().await;
        }

        flow
    }

    async fn spawn(
        &mut self,
        intent: SpawnIntent,
        trace_configuration: Option<TraceConfiguration>,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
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
        self.clear_child_retry_state();
        #[cfg(unix)]
        let command = &self.command;
        #[cfg(windows)]
        let command = &self
            .command
            .clone()
            .env(WORKER_ROLL_ENV, intent.epoch.to_string());
        match ChildWorker::spawn(
            command,
            self.slot_id,
            intent.generation,
            self.init.as_ref().clone(),
            self.start_limits.timeout,
            startup_cancelled(Some(&mut self.start_limits.canceled)),
        )
        .await
        {
            Ok(mut spawned) => {
                let identity = spawned.identity();

                let trace_generation = trace_configuration
                    .as_ref()
                    .map(|configuration| configuration.revision);
                if let Some(configuration) = trace_configuration {
                    let bytes = match configuration.encoded_for(identity) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            return self
                                .fail_configured_spawn(intent, spawned, error, child)
                                .await;
                        }
                    };
                    if let Err(error) = tokio::time::timeout(
                        TRACE_CONFIGURATION_TIMEOUT,
                        spawned.configure_trace(configuration.revision, bytes),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(RuntimeError::TraceDelivery {
                            revision: configuration.revision,
                            failed_slots: vec![identity.slot_id()],
                        })
                    }) {
                        return self
                            .fail_configured_spawn(intent, spawned, error, child)
                            .await;
                    }
                }

                let trace_configurator = spawned.trace_configurator();
                let template_epoch = spawned.template_epoch();
                *child = Some(OwnedChild::Ready(spawned));
                self.send(SlotEvent::Spawned {
                    operation: intent.operation,
                    identity,
                    template_epoch,
                    trace_generation,
                    trace_configurator,
                })
                .await
            }
            Err(failure) => {
                let (error, mut retained_child) = failure.into_parts();
                if let Some(failed) = &mut retained_child
                    && failed.stop().await.is_ok()
                {
                    retained_child = None;
                }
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

    async fn fail_configured_spawn(
        &mut self,
        intent: SpawnIntent,
        mut spawned: ChildWorker,
        error: RuntimeError,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
        let identity = spawned.identity();
        let _ = spawned.stop(Duration::ZERO).await;
        let child_retained = spawned.is_live();
        if child_retained {
            *child = Some(OwnedChild::Ready(spawned));
        }

        self.send(SlotEvent::SpawnFailed {
            operation: intent.operation,
            slot_id: self.slot_id,
            generation: intent.generation,
            error,
            child_retained,
            retained: child_retained.then_some(identity),
        })
        .await
    }

    async fn stop(
        &mut self,
        operation: OperationId,
        expected: WorkerIdentity,
        deadline: watch::Receiver<tokio::time::Instant>,
        exit: WorkerExit,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
        let actual = child.as_ref().and_then(OwnedChild::identity);
        let Some(OwnedChild::Ready(current)) = child.as_mut() else {
            return self
                .send(SlotEvent::StopRejected {
                    operation,
                    expected,
                })
                .await;
        };
        if !matches_expected_identity(actual, expected) {
            return self
                .send(SlotEvent::StopRejected {
                    operation,
                    expected,
                })
                .await;
        }
        let identity = current.identity();
        let result = current.stop_until(deadline).await.map(|_| ());
        let status = current.exit_status();
        if status.is_some() {
            *child = None;
            self.clear_child_retry_state();
        } else if result.is_err() {
            self.stop_retry_at = Some(tokio::time::Instant::now() + STOP_RETRY_DELAY);
        }
        self.send(SlotEvent::Stopped {
            operation: Some(operation),
            identity,
            exit,
            result,
            status,
        })
        .await
    }

    async fn reap_failed_spawn(&mut self, child: &mut Option<OwnedChild>) -> SlotFlow {
        let Some(OwnedChild::Failed {
            operation,
            generation,
            child: failed,
        }) = child.as_mut()
        else {
            return SlotFlow::Continue;
        };
        let result = failed.stop().await;
        let child_live = failed.is_live();
        let operation = *operation;
        let generation = *generation;
        if !child_live {
            *child = None;
            self.clear_child_retry_state();
        }

        self.send(SlotEvent::FailedSpawnReaped {
            operation,
            slot_id: self.slot_id,
            generation,
            result,
            child_live,
        })
        .await
    }

    async fn handle_child_event(
        &mut self,
        event: Result<IdleEvent, RuntimeError>,
        child: &mut Option<OwnedChild>,
    ) -> SlotFlow {
        let Some(OwnedChild::Ready(current)) = child.as_mut() else {
            return SlotFlow::Continue;
        };
        let identity = current.identity();
        match event {
            Ok(IdleEvent::Prespawned(children)) => {
                self.send(SlotEvent::Prespawned { identity, children })
                    .await
            }
            Ok(IdleEvent::Exited(status)) => {
                let exit = if status.success() {
                    WorkerExit::Clean
                } else {
                    WorkerExit::Crash
                };
                *child = None;
                self.clear_child_retry_state();
                self.send(SlotEvent::Exited {
                    identity,
                    exit,
                    status,
                })
                .await
            }
            Err(operation) => {
                let cleanup = current.stop(Duration::ZERO).await.map(|_| ());
                let status = current.exit_status();
                if status.is_some() {
                    *child = None;
                    self.clear_child_retry_state();
                } else {
                    self.child_wait_retry_at =
                        Some(tokio::time::Instant::now() + CHILD_WAIT_RETRY_DELAY);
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
                    status,
                })
                .await
            }
        }
    }

    fn clear_child_retry_state(&mut self) {
        self.failed_retry_at = None;
        self.child_wait_retry_at = None;
        self.stop_retry_at = None;
    }

    async fn send(&self, event: SlotEvent<P>) -> SlotFlow {
        if self.events.send(event).await.is_ok() {
            SlotFlow::Continue
        } else {
            SlotFlow::Break
        }
    }
}

pub(super) async fn finish_slot(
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
    let status = match child {
        Some(OwnedChild::Ready(worker)) => worker.exit_status(),
        Some(OwnedChild::Failed { .. }) | None => None,
    };
    let retained = if cleanup.is_err() { child.take() } else { None };
    if cleanup.is_ok() {
        child.take();
    }
    SlotExit {
        slot_id,
        identity,
        generation,
        status,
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

#[cfg(test)]
mod tests;
