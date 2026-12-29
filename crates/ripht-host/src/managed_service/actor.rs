//! Supervisor task, controller handle, and completion future for a
//! [`Service`].

use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::signal::unix::{Signal, SignalKind};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{mpsc, oneshot, watch};

use crate::process::{
    OwnedProcessRegistry, ProcessIdentity, ProcessOutputActivity, ProcessOutputBatch, ProcessWait,
    RetainedCleanup,
};

use super::children::{Children, Launched};
use super::failure_guard::FailureRegistration;
use super::state::{ServiceAction, ServiceEvent, ServiceState};
use super::types::{
    CleanupCompletion, Completion, Config, ControlError, Drain, Exit, Health, LaunchError, Refusal,
    Status, Stop, WaitError,
};

type CommandResult = Result<Status, ControlError>;
type CommandResponse = oneshot::Sender<CommandResult>;
type OutputResponse = oneshot::Sender<Result<ProcessOutputBatch, ControlError>>;

enum ServiceCommand {
    #[cfg(test)]
    Panic,
    #[cfg(test)]
    FailCleanup,
    Ready(CommandResponse),
    Refused {
        refusal: Refusal,
        response: CommandResponse,
    },
    Health {
        health: Health,
        response: CommandResponse,
    },
    AcceptStop(CommandResponse),
    Drain {
        request: Drain,
        response: CommandResponse,
    },
    Stop {
        request: Stop,
        response: CommandResponse,
    },
    ReadOutput {
        max: usize,
        response: OutputResponse,
    },
}

/// Cloneable handle for sending lifecycle commands to a running
/// [`Service`] and reading its captured output.
///
/// Dropping all controllers for a running service immediately triggers a forced
/// stop (`SIGKILL`) of the child's process group so orphaned services cannot
/// outlive their supervisor.
#[derive(Clone)]
pub struct Control {
    run_id: NonZeroU64,
    commands: mpsc::Sender<ServiceCommand>,
    status: watch::Receiver<Status>,
    output: Option<watch::Receiver<ProcessOutputActivity>>,
}

impl Control {
    /// Returns the nonzero run ID fixed when this service was
    /// launched.
    pub fn run_id(&self) -> NonZeroU64 {
        self.run_id
    }

    /// Returns a new [`watch::Receiver`] that receives [`Status`]
    /// updates whenever the service's lifecycle state changes.
    pub fn subscribe(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// Returns a [`watch::Receiver`] notified whenever new captured stdout or
    /// stderr lines arrive, or `None` if output capture was disabled.
    ///
    /// Use this as a wake signal and then call [`Self::read_output`] to drain
    /// the buffered lines.
    pub fn subscribe_output(&self) -> Option<watch::Receiver<ProcessOutputActivity>> {
        self.output.clone()
    }

    /// Marks the service as ready to handle work, moving it from
    /// [`crate::managed_service::Phase::Booting`] to
    /// [`crate::managed_service::Phase::Ready`].
    ///
    /// Calling this after the service has left `Booting` is a no-op and returns
    /// the current status unchanged.
    ///
    /// # Errors
    ///
    /// Returns a [`ControlError`] if the supervisor task has
    /// already closed.
    pub async fn report_ready(&self) -> Result<Status, ControlError> {
        self.call(ServiceCommand::Ready).await
    }

    /// Records a startup refusal from the child service, sends the configured
    /// stop signal to its process group, and arms the refusal kill deadline.
    ///
    /// Ignored if the service is no longer in
    /// [`crate::managed_service::Phase::Booting`].
    ///
    /// # Errors
    ///
    /// Returns a [`ControlError`] if the supervisor task is
    /// closed, the refusal deadline overflows, or signaling the child fails.
    pub async fn report_refused(&self, refusal: Refusal) -> Result<Status, ControlError> {
        self.call(|response| ServiceCommand::Refused { refusal, response })
            .await
    }

    /// Records the latest health status reported for the child service.
    ///
    /// Ignored once the service reaches a terminal phase.
    ///
    /// # Errors
    ///
    /// Returns a [`ControlError`] if the supervisor task is
    /// closed.
    pub async fn report_health(&self, health: Health) -> Result<Status, ControlError> {
        self.call(|response| ServiceCommand::Health { health, response })
            .await
    }

    /// Tells the supervisor that the child has acknowledged a drain request and
    /// is shutting down on its own.
    ///
    /// Moves the service from
    /// [`crate::managed_service::Phase::Draining`] to
    /// [`crate::managed_service::Phase::Stopping`] and cancels
    /// the soft stop timer while keeping any armed `SIGKILL` deadline in place.
    ///
    /// # Errors
    ///
    /// Returns a [`ControlError`] if the supervisor task is
    /// closed.
    pub async fn accept_stop(&self) -> Result<Status, ControlError> {
        self.call(ServiceCommand::AcceptStop).await
    }

    /// Starts graceful drain or tightens existing drain/kill deadlines.
    ///
    /// On the first transition into
    /// [`crate::managed_service::Phase::Draining`], sends the
    /// optional [`Config::drain_signal`] to the root child
    /// process. Subsequent calls never extend an earlier deadline.
    ///
    /// # Errors
    ///
    /// Returns a [`ControlError`] if the supervisor task is
    /// closed, a deadline overflows, or delivering the drain signal fails.
    pub async fn request_drain(&self, request: Drain) -> Result<Status, ControlError> {
        self.call(|response| ServiceCommand::Drain { request, response })
            .await
    }

    /// Requests a graceful or immediate forced stop of the child's process
    /// group.
    ///
    /// # Errors
    ///
    /// Returns a [`ControlError`] if the supervisor task is
    /// closed, a deadline overflows, or signaling the child fails.
    pub async fn request_stop(&self, request: Stop) -> Result<Status, ControlError> {
        self.call(|response| ServiceCommand::Stop { request, response })
            .await
    }

    /// Drains up to `max` buffered stdout/stderr lines captured from the child
    /// process.
    ///
    /// # Errors
    ///
    /// Returns a [`ControlError`] if the supervisor task is
    /// closed or reading the output transcript fails.
    pub async fn read_output(&self, max: usize) -> Result<ProcessOutputBatch, ControlError> {
        let (response, received) = oneshot::channel();
        self.commands
            .send(ServiceCommand::ReadOutput { max, response })
            .await
            .map_err(|_| ControlError::Closed)?;

        received.await.map_err(|_| ControlError::ResponseDropped)?
    }

    async fn call<F>(&self, command: F) -> CommandResult
    where
        F: FnOnce(CommandResponse) -> ServiceCommand,
    {
        let (response, received) = oneshot::channel();
        self.commands
            .send(command(response))
            .await
            .map_err(|_| ControlError::Closed)?;

        received.await.map_err(|_| ControlError::ResponseDropped)?
    }
}

/// Future that resolves once the managed child process has exited, its process
/// group has been cleaned up, and final output has been drained.
///
/// Await this (from [`Service::completion`]) to obtain the final
/// [`Completion`].
pub struct Wait {
    completion: oneshot::Receiver<Completion>,
}

impl Future for Wait {
    type Output = Result<Completion, WaitError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.completion)
            .poll(context)
            .map(|result| result.map_err(|_| WaitError::ActorDropped))
    }
}

/// Handles returned by [`Service::launch`] for controlling, observing,
/// and awaiting one supervised child process.
pub struct Service {
    /// Cloneable handle for sending lifecycle commands and reading captured
    /// output.
    pub control: Control,
    /// Watch channel updated whenever [`Status`] changes.
    pub status: watch::Receiver<Status>,
    /// Future that resolves when the child exits and cleanup finishes.
    ///
    /// Safe to await even after all controllers have been dropped.
    pub completion: Wait,
}

impl Service {
    /// Spawns the child process described by `configuration` and starts its
    /// background Tokio supervisor task.
    ///
    /// The child runs in its own Unix session so stop and kill signals target
    /// the entire process tree. If spawning, identity lookup, or output
    /// capture setup fails, any partially started child is cleaned up before
    /// returning an error.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::ChildEvents`] if Tokio cannot
    /// listen for `SIGCHLD`, [`LaunchError::Process`] if the
    /// child could not be launched or registered, or
    /// [`LaunchError::RuntimeStopped`] if the runtime has shut down.
    pub async fn launch(configuration: Config) -> Result<Self, LaunchError> {
        let children = Children::new(OwnedProcessRegistry::default(), configuration.failure);
        let child_events =
            tokio::signal::unix::signal(SignalKind::child()).map_err(LaunchError::ChildEvents)?;
        let specification = configuration.launch;
        let Launched { identity, output } = match children.launch(specification) {
            Ok(launched) => launched,
            Err(failed) => {
                let (_, error) =
                    on_own_thread(children, |children| children.roll_back(failed)).await;

                return Err(error.into());
            }
        };
        let state = ServiceState::new(
            configuration.run_id,
            identity,
            configuration.drain_signal,
            configuration.stop_signal,
        );
        let (status_tx, status) = watch::channel(state.status().clone());
        let (commands, command_rx) = mpsc::channel(configuration.command_capacity.get());
        let (completion_tx, completion) = oneshot::channel();
        let captured = output.is_some();
        let control = Control {
            run_id: configuration.run_id,
            commands,
            status: status.clone(),
            output,
        };
        let actor = ServiceActor {
            children,
            state,
            identity,
            captured,
            refusal_kill_after: configuration.refusal_kill_after,
            commands: command_rx,
            status: status_tx,
            completion: completion_tx,
            child_events,
            commands_open: true,
        };

        let (started, mut runs) = oneshot::channel();

        tokio::spawn(async move {
            let _ = started.send(());

            actor.run().await;
        });

        // A stopped runtime has dropped the supervisor by now. Any other runs it
        // when it gets to it.
        if matches!(runs.try_recv(), Err(TryRecvError::Closed)) {
            return Err(LaunchError::RuntimeStopped);
        }

        Ok(Self {
            control,
            status,
            completion: Wait { completion },
        })
    }
}

/// Runs `work`, which may wait for processes to end, on a thread of its own: it
/// would hold up the runtime's threads, and the runtime's blocking pool may be
/// full or stopped. A canceled caller leaves `children` to be dropped, and with
/// that cleaned up, once `work` returns.
async fn on_own_thread<T, W>(mut children: Children, work: W) -> (Children, T)
where
    T: Send + 'static,
    W: FnOnce(&mut Children) -> T + Send + 'static,
{
    let (hand_over, handed_over) = std::sync::mpsc::channel::<(Children, W)>();
    let (finished, result) = oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("service-cleanup".to_owned())
        .spawn(move || {
            let (mut children, work) = handed_over.recv().expect("sent once this thread runs");
            let result = work(&mut children);
            let _ = finished.send((children, result));
        });
    let Ok(thread) = thread else {
        // The system has no thread left, so the work has to run here.
        let result = work(&mut children);

        return (children, result);
    };

    hand_over
        .send((children, work))
        .expect("the thread waits for its work");

    match result.await {
        Ok(finished) => finished,
        Err(_) => std::panic::resume_unwind(
            thread
                .join()
                .expect_err("only a panic drops the result unsent"),
        ),
    }
}

struct ServiceActor {
    children: Children,
    state: ServiceState,
    identity: ProcessIdentity,
    captured: bool,
    refusal_kill_after: Option<Duration>,
    commands: mpsc::Receiver<ServiceCommand>,
    status: watch::Sender<Status>,
    completion: oneshot::Sender<Completion>,
    child_events: Signal,
    commands_open: bool,
}

impl ServiceActor {
    async fn run(mut self) {
        self.poll_child().await;
        self.publish();

        while !self.state.status().phase.is_terminal() {
            self.receive_once().await;
            self.publish();
        }

        self.complete().await;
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
                let _ = self.apply(ServiceEvent::Deadline(tokio::time::Instant::now())).await;
            }
            event = observe_failure(&mut self.children.failure) => {
                let _ = self.apply(event).await;
            }
            event = self.child_events.recv() => {
                if event.is_some() {
                    self.poll_child().await;
                } else {
                    self.fail("the child-exit event source closed".to_string());
                }
            }
            command = self.commands.recv(), if self.commands_open => {
                self.handle_command(command).await;
            }
        }
    }

    async fn handle_command(&mut self, command: Option<ServiceCommand>) {
        let Some(command) = command else {
            self.commands_open = false;
            let _ = self
                .apply(ServiceEvent::Stop {
                    kill_at: None,
                    forced: true,
                })
                .await;
            return;
        };

        let (event, response) = match command {
            #[cfg(test)]
            ServiceCommand::Panic => panic!("injected managed actor failure"),
            #[cfg(test)]
            ServiceCommand::FailCleanup => {
                self.children
                    .registry()
                    .inject_cleanup_failure(self.identity);

                self.poll_child().await;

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
                    .children
                    .registry()
                    .read_output(self.identity, max)
                    .map_err(|error| ControlError::Operation(error.to_string()));
                let _ = response.send(result);
                return;
            }
        };
        let result = match event {
            Ok(event) => self.apply(event).await,
            Err(error) => Err(error),
        };
        let _ = response.send(result.map(|()| self.state.status().clone()));
    }

    async fn apply(&mut self, event: ServiceEvent) -> Result<(), ControlError> {
        let actions = self.state.reduce(event);
        for action in actions {
            if let Err(error) = self.perform(action) {
                self.fail(error.to_string());
                return Err(ControlError::Operation(error.to_string()));
            }
        }
        self.poll_child().await;

        Ok(())
    }

    fn perform(&self, action: ServiceAction) -> Result<(), crate::process::ProcessRegistryError> {
        let registry = self.children.registry();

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

    async fn poll_child(&mut self) {
        if self.state.status().phase.is_terminal()
            || self.children.registry().is_running(self.identity)
        {
            return;
        }

        let identity = self.identity;
        let (children, result) =
            on_own_thread(std::mem::take(&mut self.children), move |children| {
                children.registry().poll(identity)
            })
            .await;

        self.children = children;

        match result {
            Ok(ProcessWait::Running) => {}
            Ok(ProcessWait::Exited { code, signal }) => {
                self.state
                    .reduce(ServiceEvent::ChildExited(Exit { code, signal }));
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

    fn publish(&self) {
        let next = self.state.status();
        if *self.status.borrow() != *next {
            self.status.send_replace(next.clone());
        }
    }

    async fn complete(mut self) {
        let (mut children, cleanup) =
            on_own_thread(std::mem::take(&mut self.children), Children::cleanup).await;
        let (output, retained) = match cleanup {
            Ok(()) if self.captured => (
                children
                    .registry()
                    .read_output(self.identity, usize::MAX)
                    .map(Some)
                    .map_err(|error| ControlError::Operation(error.to_string())),
                RetainedCleanup::finished(),
            ),
            Ok(()) => (Ok(None), RetainedCleanup::finished()),
            Err(error) => {
                self.state.fail(error.to_string());

                (
                    Err(ControlError::Operation(error.to_string())),
                    children.retain(),
                )
            }
        };

        self.publish();

        let _ = self.completion.send(Completion {
            status: self.state.status().clone(),
            output,
            cleanup: CleanupCompletion { retained },
        });
    }
}

async fn observe_failure(failure: &mut Option<FailureRegistration>) -> ServiceEvent {
    match failure {
        Some(failure) => failure.observe().await,
        None => std::future::pending().await,
    }
}

fn drain_event(request: Drain) -> Result<ServiceEvent, ControlError> {
    let stop_at = deadline_after(request.stop_after)?;
    let kill_at = deadline_after(request.kill_after)?;

    Ok(ServiceEvent::Drain { stop_at, kill_at })
}

fn stop_event(request: Stop) -> Result<ServiceEvent, ControlError> {
    match request {
        Stop::Graceful { kill_after } => Ok(ServiceEvent::Stop {
            kill_at: deadline_after(kill_after)?,
            forced: false,
        }),
        Stop::Forced => Ok(ServiceEvent::Stop {
            kill_at: None,
            forced: true,
        }),
    }
}

fn deadline_after(
    duration: Option<Duration>,
) -> Result<Option<tokio::time::Instant>, ControlError> {
    duration
        .map(|duration| {
            tokio::time::Instant::now()
                .checked_add(duration)
                .ok_or(ControlError::DeadlineOverflow)
        })
        .transpose()
}

#[cfg(test)]
mod tests;
