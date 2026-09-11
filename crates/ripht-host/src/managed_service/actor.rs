use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::signal::unix::{Signal, SignalKind};
use tokio::sync::{mpsc, oneshot, watch};

use crate::process::{
    OwnedProcessRegistry, ProcessIdentity, ProcessOutputActivity, ProcessOutputBatch, ProcessWait,
};

use super::failure_guard::{FailureRegistration, ManagedServiceCleanupError};
use super::state::{ServiceAction, ServiceEvent, ServiceState};
use super::types::{
    ManagedServiceCleanupCompletion, ManagedServiceCompletion, ManagedServiceConfig,
    ManagedServiceControlError, ManagedServiceDrain, ManagedServiceExit, ManagedServiceHealth,
    ManagedServiceLaunchError, ManagedServiceRefusal, ManagedServiceStatus, ManagedServiceStop,
    ManagedServiceWaitError,
};

type CommandResult = Result<ManagedServiceStatus, ManagedServiceControlError>;
type CommandResponse = oneshot::Sender<CommandResult>;
type OutputResponse = oneshot::Sender<Result<ProcessOutputBatch, ManagedServiceControlError>>;

enum ServiceCommand {
    #[cfg(test)]
    Panic,
    #[cfg(test)]
    FailCleanup,
    Ready(CommandResponse),
    Refused {
        refusal: ManagedServiceRefusal,
        response: CommandResponse,
    },
    Health {
        health: ManagedServiceHealth,
        response: CommandResponse,
    },
    AcceptStop(CommandResponse),
    Drain {
        request: ManagedServiceDrain,
        response: CommandResponse,
    },
    Stop {
        request: ManagedServiceStop,
        response: CommandResponse,
    },
    ReadOutput {
        max: usize,
        response: OutputResponse,
    },
    RefreshChild(CommandResponse),
}

/// Cloneable typed control surface for one managed-service generation.
#[derive(Clone)]
pub struct ManagedServiceController {
    generation: NonZeroU64,
    commands: mpsc::Sender<ServiceCommand>,
    status: watch::Receiver<ManagedServiceStatus>,
    output: Option<watch::Receiver<ProcessOutputActivity>>,
}

impl ManagedServiceController {
    /// Returns the generation fixed at service construction.
    pub fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    /// Returns a new changed-only status subscription.
    pub fn subscribe(&self) -> watch::Receiver<ManagedServiceStatus> {
        self.status.clone()
    }

    /// Returns a changed-only captured-output subscription when capture is enabled.
    pub fn subscribe_output(&self) -> Option<watch::Receiver<ProcessOutputActivity>> {
        self.output.clone()
    }

    /// Reports that startup accepted service work.
    pub async fn report_ready(&self) -> Result<ManagedServiceStatus, ManagedServiceControlError> {
        self.call(ServiceCommand::Ready).await
    }

    /// Reports a typed startup refusal.
    pub async fn report_refused(
        &self,
        refusal: ManagedServiceRefusal,
    ) -> Result<ManagedServiceStatus, ManagedServiceControlError> {
        self.call(|response| ServiceCommand::Refused { refusal, response })
            .await
    }

    /// Publishes the latest service health.
    pub async fn report_health(
        &self,
        health: ManagedServiceHealth,
    ) -> Result<ManagedServiceStatus, ManagedServiceControlError> {
        self.call(|response| ServiceCommand::Health { health, response })
            .await
    }

    /// Accepts responsibility for stopping after a requested drain.
    ///
    /// This cancels the supervisor's soft stop signal while retaining the
    /// forced-stop deadline.
    pub async fn accept_stop(&self) -> Result<ManagedServiceStatus, ManagedServiceControlError> {
        self.call(ServiceCommand::AcceptStop).await
    }

    /// Starts or tightens graceful drain.
    pub async fn request_drain(
        &self,
        request: ManagedServiceDrain,
    ) -> Result<ManagedServiceStatus, ManagedServiceControlError> {
        self.call(|response| ServiceCommand::Drain { request, response })
            .await
    }

    /// Requests graceful or forced stop.
    pub async fn request_stop(
        &self,
        request: ManagedServiceStop,
    ) -> Result<ManagedServiceStatus, ManagedServiceControlError> {
        self.call(|response| ServiceCommand::Stop { request, response })
            .await
    }

    /// Drains at most `max` retained child-output records.
    pub async fn read_output(
        &self,
        max: usize,
    ) -> Result<ProcessOutputBatch, ManagedServiceControlError> {
        let (response, received) = oneshot::channel();
        self.commands
            .send(ServiceCommand::ReadOutput { max, response })
            .await
            .map_err(|_| ManagedServiceControlError::Closed)?;

        received
            .await
            .map_err(|_| ManagedServiceControlError::ResponseDropped)?
    }

    /// Asks the actor to collect a pending exact-child exit.
    ///
    /// The caller supplies no status and cannot manufacture completion; the
    /// actor reads the owned child handle itself.
    pub async fn refresh_child(&self) -> Result<ManagedServiceStatus, ManagedServiceControlError> {
        self.call(ServiceCommand::RefreshChild).await
    }

    async fn call<F>(&self, command: F) -> CommandResult
    where
        F: FnOnce(CommandResponse) -> ServiceCommand,
    {
        let (response, received) = oneshot::channel();
        self.commands
            .send(command(response))
            .await
            .map_err(|_| ManagedServiceControlError::Closed)?;

        received
            .await
            .map_err(|_| ManagedServiceControlError::ResponseDropped)?
    }
}

/// Future resolving exactly once after the owned child is terminal and reaped.
pub struct ManagedServiceWait {
    completion: oneshot::Receiver<ManagedServiceCompletion>,
}

impl Future for ManagedServiceWait {
    type Output = Result<ManagedServiceCompletion, ManagedServiceWaitError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.completion)
            .poll(context)
            .map(|result| result.map_err(|_| ManagedServiceWaitError::ActorDropped))
    }
}

/// Controller, status subscription, and completion future for one actor.
pub struct ManagedService {
    /// Typed generation-scoped command surface.
    pub controller: ManagedServiceController,
    /// Changed-only lifecycle subscription.
    pub status: watch::Receiver<ManagedServiceStatus>,
    /// Terminal completion independent from controller lifetimes.
    pub completion: ManagedServiceWait,
}

impl ManagedService {
    /// Launches one exact owned child and its wake-driven lifecycle actor.
    ///
    /// # Errors
    ///
    /// Returns a typed process-event or owned-launch failure. A launch that
    /// cannot establish exact identity is cleaned up before returning.
    pub async fn launch(
        configuration: ManagedServiceConfig,
    ) -> Result<Self, ManagedServiceLaunchError> {
        // Declare the endpoint/cleanup lease before the registry so every
        // launch error destroys owned children before acknowledging cleanup.
        let failure = configuration.failure;
        let child_events = match tokio::signal::unix::signal(SignalKind::child()) {
            Ok(events) => events,
            Err(error) => {
                if let Some(failure) = failure {
                    failure.finish(Ok(()));
                }

                return Err(ManagedServiceLaunchError::ChildEvents(error));
            }
        };
        let registry = OwnedProcessRegistry::default();
        let launched = match registry.launch(configuration.launch) {
            Ok(launched) => launched,
            Err(error) => {
                let cleanup = match &error {
                    crate::process::ProcessRegistryError::Cleanup(_)
                    | crate::process::ProcessRegistryError::Wait { .. } => {
                        Err(ManagedServiceCleanupError::LaunchRollbackUnverified)
                    }
                    _ => registry.cleanup().map_err(ManagedServiceCleanupError::from),
                };

                match cleanup {
                    Ok(()) => {
                        if let Some(failure) = failure {
                            failure.finish(Ok(()));
                        }

                        drop(registry.retain_cleanup(|| {}));
                    }
                    Err(error) => {
                        if let Some(failure) = &failure {
                            failure.fail(error);
                        }

                        drop(registry.retain_cleanup(move || {
                            if let Some(failure) = failure {
                                failure.finish(Ok(()));
                            }
                        }));
                    }
                }

                return Err(error.into());
            }
        };
        let identity = launched.identity();
        let captured = launched.captured();
        let output = match registry.subscribe_output(identity) {
            Ok(output) => output,
            Err(error) => {
                let cleanup = registry.cleanup().map_err(ManagedServiceCleanupError::from);

                match cleanup {
                    Ok(()) => {
                        if let Some(failure) = failure {
                            failure.finish(Ok(()));
                        }

                        drop(registry.retain_cleanup(|| {}));
                    }
                    Err(error) => {
                        if let Some(failure) = &failure {
                            failure.fail(error);
                        }

                        drop(registry.retain_cleanup(move || {
                            if let Some(failure) = failure {
                                failure.finish(Ok(()));
                            }
                        }));
                    }
                }

                return Err(error.into());
            }
        };
        let state = ServiceState::new(
            configuration.generation,
            identity,
            configuration.drain_signal,
            configuration.stop_signal,
        );
        let (status_tx, status) = watch::channel(state.status().clone());
        let (commands, command_rx) = mpsc::channel(configuration.command_capacity.get());
        let (completion_tx, completion) = oneshot::channel();
        let controller = ManagedServiceController {
            generation: configuration.generation,
            commands,
            status: status.clone(),
            output,
        };
        let actor = ServiceActor {
            registry: Some(registry),
            state,
            identity,
            captured,
            refusal_kill_after: configuration.refusal_kill_after,
            commands: command_rx,
            status: status_tx,
            completion: Some(completion_tx),
            child_events,
            commands_open: true,
            failure,
            cleanup_outcome: None,
            cleanup_completion: None,
        };

        tokio::spawn(actor.run());

        Ok(Self {
            controller,
            status,
            completion: ManagedServiceWait { completion },
        })
    }
}

struct ServiceActor {
    registry: Option<OwnedProcessRegistry>,
    state: ServiceState,
    identity: ProcessIdentity,
    captured: bool,
    refusal_kill_after: Option<Duration>,
    commands: mpsc::Receiver<ServiceCommand>,
    status: watch::Sender<ManagedServiceStatus>,
    completion: Option<oneshot::Sender<ManagedServiceCompletion>>,
    child_events: Signal,
    commands_open: bool,
    // The actor's Drop explicitly verifies registry cleanup before releasing
    // this endpoint lease and acknowledging its outcome.
    failure: Option<FailureRegistration>,
    cleanup_outcome: Option<Result<(), ManagedServiceCleanupError>>,
    cleanup_completion: Option<ManagedServiceCleanupCompletion>,
}

impl ServiceActor {
    async fn run(mut self) {
        self.poll_child();
        self.publish();

        while !self.state.status().phase.is_terminal() {
            self.receive_once().await;
            self.publish();
        }

        self.complete();
    }

    async fn receive_once(&mut self) {
        let deadline = self.state.next_deadline();
        let deadline = async move {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(deadline);

        tokio::select! {
            biased;
            _ = &mut deadline => {
                let _ = self.apply(ServiceEvent::Deadline(tokio::time::Instant::now()));
            }
            event = observe_failure(&mut self.failure) => {
                let _ = self.apply(event);
            }
            event = self.child_events.recv() => {
                if event.is_some() {
                    self.poll_child();
                } else {
                    self.fail("the child-exit event source closed".to_string());
                }
            }
            command = self.commands.recv(), if self.commands_open => self.handle_command(command),
        }
    }

    fn handle_command(&mut self, command: Option<ServiceCommand>) {
        let Some(command) = command else {
            self.commands_open = false;
            let _ = self.apply(ServiceEvent::Stop {
                kill_at: None,
                forced: true,
            });
            return;
        };

        let (event, response) = match command {
            #[cfg(test)]
            ServiceCommand::Panic => panic!("injected managed actor failure"),
            #[cfg(test)]
            ServiceCommand::FailCleanup => {
                self.registry
                    .as_ref()
                    .unwrap()
                    .inject_cleanup_failure(self.identity);

                self.poll_child();

                return;
            }
            ServiceCommand::Ready(response) => (Ok(ServiceEvent::Ready), response),
            ServiceCommand::Refused { refusal, response } => (
                deadline_after(self.refusal_kill_after)
                    .map(|kill_at| ServiceEvent::Refused { refusal, kill_at }),
                response,
            ),
            ServiceCommand::Health { health, response } => {
                (Ok(ServiceEvent::Health(health)), response)
            }
            ServiceCommand::AcceptStop(response) => (Ok(ServiceEvent::AcceptStop), response),
            ServiceCommand::Drain { request, response } => (drain_event(request), response),
            ServiceCommand::Stop { request, response } => (stop_event(request), response),
            ServiceCommand::ReadOutput { max, response } => {
                let result = self
                    .registry
                    .as_ref()
                    .expect("live actor registry")
                    .read_output(self.identity, max)
                    .map_err(|error| ManagedServiceControlError::Operation(error.to_string()));
                let _ = response.send(result);
                return;
            }
            ServiceCommand::RefreshChild(response) => {
                self.poll_child();
                let _ = response.send(Ok(self.state.status().clone()));
                return;
            }
        };
        let result = match event {
            Ok(event) => self.apply(event),
            Err(error) => Err(error),
        };
        let _ = response.send(result.map(|()| self.state.status().clone()));
    }

    fn apply(&mut self, event: ServiceEvent) -> Result<(), ManagedServiceControlError> {
        let actions = self.state.reduce(event);
        for action in actions {
            if let Err(error) = self.perform(action) {
                self.fail(error.to_string());
                return Err(ManagedServiceControlError::Operation(error.to_string()));
            }
        }
        self.poll_child();

        Ok(())
    }

    fn perform(&self, action: ServiceAction) -> Result<(), crate::process::ProcessRegistryError> {
        let registry = self.registry.as_ref().expect("live actor registry");
        match action {
            ServiceAction::SignalRoot(signal) => {
                registry.signal_root(self.state.status().root, signal)?;
                Ok(())
            }
            ServiceAction::SignalTree(signal) => {
                registry.signal(self.state.status().root, signal)?;
                Ok(())
            }
        }
    }

    fn poll_child(&mut self) {
        if self.state.status().phase.is_terminal() {
            return;
        }
        let result = self
            .registry
            .as_ref()
            .expect("live actor registry")
            .poll(self.identity);
        match result {
            Ok(ProcessWait::Running) => {}
            Ok(ProcessWait::Exited { code, signal }) => {
                self.state
                    .reduce(ServiceEvent::ChildExited(ManagedServiceExit {
                        code,
                        signal,
                    }));
            }
            Ok(ProcessWait::Unknown) => {
                self.fail(
                    "the owned child disappeared before its status was collected".to_string(),
                );
            }
            Err(error) => self.fail(error.to_string()),
        }
    }

    fn fail(&mut self, message: String) {
        self.state.fail(message);
        self.publish();
    }

    fn cleanup(&mut self) -> Result<(), ManagedServiceCleanupError> {
        if let Some(result) = &self.cleanup_outcome {
            return result.clone();
        }

        let result = self.registry.as_ref().map_or(Ok(()), |registry| {
            registry.cleanup().map_err(ManagedServiceCleanupError::from)
        });

        self.cleanup_outcome = Some(result.clone());

        let retained = if let Err(error) = &result {
            self.state.fail(error.to_string());

            let failure = self.failure.take();

            if let Some(failure) = &failure {
                failure.fail(error.clone());
            }

            self.registry.take().map_or_else(
                crate::process::RetainedCleanup::finished,
                |registry| {
                    registry.retain_cleanup(move || {
                        if let Some(failure) = failure {
                            failure.finish(Ok(()));
                        }
                    })
                },
            )
        } else {
            if let Some(failure) = self.failure.take() {
                failure.finish(Ok(()));
            }

            crate::process::RetainedCleanup::finished()
        };

        self.cleanup_completion = Some(ManagedServiceCleanupCompletion { retained });

        result
    }

    fn publish(&self) {
        let next = self.state.status();
        if *self.status.borrow() != *next {
            self.status.send_replace(next.clone());
        }
    }

    fn complete(&mut self) {
        let cleanup = self.cleanup();
        let cleanup_completion = self
            .cleanup_completion
            .take()
            .expect("cleanup establishes its completion");

        self.publish();

        let output = match cleanup {
            Err(error) => Err(ManagedServiceControlError::Operation(error.to_string())),
            Ok(()) if self.captured => match self.registry.as_ref() {
                Some(registry) => registry
                    .read_output(self.identity, usize::MAX)
                    .map(Some)
                    .map_err(|error| ManagedServiceControlError::Operation(error.to_string())),
                None => Err(ManagedServiceControlError::Operation(
                    "captured output is unavailable after lifecycle failure".to_string(),
                )),
            },
            Ok(()) => Ok(None),
        };

        if let Some(completion) = self.completion.take() {
            let _ = completion.send(ManagedServiceCompletion {
                status: self.state.status().clone(),
                output,
                cleanup: cleanup_completion,
            });
        }
    }
}

impl Drop for ServiceActor {
    fn drop(&mut self) {
        let failure = self.failure.take();

        if let Some(registry) = self.registry.take() {
            drop(registry.retain_cleanup(move || {
                if let Some(failure) = failure {
                    failure.finish(Ok(()));
                }
            }));
        }
    }
}

async fn observe_failure(failure: &mut Option<FailureRegistration>) -> ServiceEvent {
    match failure {
        Some(failure) => failure.observe().await,
        None => std::future::pending().await,
    }
}

fn drain_event(request: ManagedServiceDrain) -> Result<ServiceEvent, ManagedServiceControlError> {
    let stop_at = deadline_after(request.stop_after)?;
    let kill_at = deadline_after(request.kill_after)?;

    Ok(ServiceEvent::Drain { stop_at, kill_at })
}

fn stop_event(request: ManagedServiceStop) -> Result<ServiceEvent, ManagedServiceControlError> {
    match request {
        ManagedServiceStop::Graceful { kill_after } => Ok(ServiceEvent::Stop {
            kill_at: deadline_after(kill_after)?,
            forced: false,
        }),
        ManagedServiceStop::Forced => Ok(ServiceEvent::Stop {
            kill_at: None,
            forced: true,
        }),
    }
}

fn deadline_after(
    duration: Option<Duration>,
) -> Result<Option<tokio::time::Instant>, ManagedServiceControlError> {
    duration
        .map(|duration| {
            tokio::time::Instant::now()
                .checked_add(duration)
                .ok_or(ManagedServiceControlError::DeadlineOverflow)
        })
        .transpose()
}

#[cfg(test)]
mod tests;
