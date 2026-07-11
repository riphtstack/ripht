use std::any::Any;
use std::future::Future;
use std::num::NonZeroU64;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{Mutex, mpsc, oneshot};

use super::Work;
use super::supervisor::{OperationId, SpawnIntent};
use crate::protocol::WorkerIdentity;
use crate::runtime::{ChildWorker, FailedSpawnChild, RuntimeError, WorkerCommand};
use crate::{Job, Lease, WorkerExit};

pub(super) enum SlotCommand<P> {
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

pub(super) enum SlotEvent<P> {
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

struct SlotActor<I, P> {
    slot_id: u32,
    command: WorkerCommand,
    init: Arc<I>,
    startup_timeout: Duration,
    commands: mpsc::Receiver<SlotCommand<P>>,
    events: mpsc::Sender<SlotEvent<P>>,
    ticker: tokio::time::Interval,
}

pub(super) async fn run_slot<I, P>(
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
            worker_control,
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
                                worker_control,
                                _permit: permit,
                                deadline,
                            },
                        },
                    },
                })
                .await;
        };
        let result = current
            .execute(
                request_id,
                &payload,
                deadline,
                cancelled,
                frames,
                worker_control,
            )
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

#[cfg(test)]
mod tests;
