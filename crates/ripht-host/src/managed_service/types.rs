//! Configuration, status snapshots, lifecycle enums, and error types for
//! [`crate::managed_service`].

use std::fmt;
use std::future::Future;
use std::num::{NonZeroU64, NonZeroUsize};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::process::failure_conduit::FailureReceiver;
use crate::process::{
    ProcessIdentity, ProcessLaunchSpec, ProcessOutputBatch, ProcessRegistryError, ProcessSignal,
    RetainedCleanup,
};

use super::failure_guard::{
    FailureRegistration, ManagedServiceCleanupError, ManagedServiceFailureGuard,
};

/// Launch settings and shutdown policy for one [`super::ManagedService`].
///
/// Built from a [`ProcessLaunchSpec`] and a nonzero generation number that
/// distinguishes this run from earlier or later restarts of the same service.
pub struct ManagedServiceConfig {
    pub(crate) launch: ProcessLaunchSpec,
    pub(crate) generation: NonZeroU64,
    pub(crate) command_capacity: NonZeroUsize,
    pub(crate) drain_signal: Option<ProcessSignal>,
    pub(crate) stop_signal: ProcessSignal,
    pub(crate) refusal_kill_after: Option<Duration>,
    pub(super) failure: Option<FailureRegistration>,
}

impl ManagedServiceConfig {
    /// Creates a configuration for `launch` at `generation` with sensible
    /// defaults:
    ///
    /// - command queue capacity of `32`
    /// - no separate drain signal (`None`)
    /// - graceful stop signal [`ProcessSignal::Terminate`] (`SIGTERM`)
    /// - 5-second forced-kill deadline after a startup refusal
    pub fn new(launch: ProcessLaunchSpec, generation: NonZeroU64) -> Self {
        Self {
            launch,
            generation,
            command_capacity: NonZeroUsize::new(32).expect("nonzero command capacity"),
            drain_signal: None,
            stop_signal: ProcessSignal::Terminate,
            refusal_kill_after: Some(Duration::from_secs(5)),
            failure: None,
        }
    }

    /// Sets how many pending [`super::ManagedServiceController`] commands the
    /// supervisor task can buffer before callers wait for backpressure.
    #[must_use]
    pub fn command_capacity(mut self, capacity: NonZeroUsize) -> Self {
        self.command_capacity = capacity;
        self
    }

    /// Sets an optional Unix signal sent only to the root child process when
    /// graceful drain begins (for example, [`ProcessSignal::Urgent`]).
    ///
    /// Defaults to `None`, which relies on an external coordination channel
    /// such as [`crate::service_endpoint::Endpoint`] to notify the child.
    #[must_use]
    pub fn drain_signal(mut self, signal: Option<ProcessSignal>) -> Self {
        self.drain_signal = signal;
        self
    }

    /// Sets the graceful stop signal sent to the child's process group when
    /// drain escalates or [`ManagedServiceStop::Graceful`] is requested.
    ///
    /// Defaults to [`ProcessSignal::Terminate`] (`SIGTERM`).
    #[must_use]
    pub fn stop_signal(mut self, signal: ProcessSignal) -> Self {
        self.stop_signal = signal;
        self
    }

    /// Sets how long to wait after the child reports a startup refusal before
    /// force-killing its process group with `SIGKILL`.
    ///
    /// Defaults to 5 seconds. Pass `None` to wait without a forced-kill timer.
    #[must_use]
    pub fn refusal_kill_after(mut self, timeout: Option<Duration>) -> Self {
        self.refusal_kill_after = timeout;
        self
    }

    /// Attaches a private [`FailureReceiver`] and returns a
    /// [`ManagedServiceFailureGuard`] that lets a separate monitor task trigger
    /// bounded teardown outside the regular command queue.
    ///
    /// Keeping `endpoint` registered here ensures the failure socket directory
    /// stays alive until either launch rollback completes or the entire child
    /// process group has exited. Calling [`ManagedServiceFailureGuard::report`]
    /// (or dropping the guard) starts a drain with a forced-kill deadline of
    /// `observed_at + kill_after`, even if the failure happens before
    /// [`super::ManagedService::launch`] finishes.
    #[must_use]
    pub fn with_failure_guard(
        mut self,
        endpoint: Arc<FailureReceiver>,
        kill_after: Duration,
    ) -> (Self, ManagedServiceFailureGuard) {
        let (registration, guard) = FailureRegistration::new(endpoint, kill_after);

        self.failure = Some(registration);

        (self, guard)
    }
}

/// Graceful drain request with optional escalation deadlines measured from
/// when the supervisor receives the request.
///
/// Sending a second drain request while already draining tightens either
/// deadline if the new one is earlier, and never pushes an existing deadline
/// later.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ManagedServiceDrain {
    /// How long to wait in [`ManagedServicePhase::Draining`] before sending the
    /// configured graceful stop signal to the child's process group.
    pub stop_after: Option<Duration>,
    /// Maximum time to wait before sending `SIGKILL` to the child's entire
    /// process group.
    pub kill_after: Option<Duration>,
}

/// Explicit request to stop a running managed service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedServiceStop {
    /// Sends the configured stop signal (`SIGTERM` by default) to the child's
    /// process group and optionally schedules a `SIGKILL` fallback.
    Graceful {
        /// How long to wait before escalating to `SIGKILL`; `None` waits
        /// indefinitely for the child to exit cleanly.
        kill_after: Option<Duration>,
    },
    /// Immediately sends `SIGKILL` to the child's entire process group.
    Forced,
}

/// Current lifecycle stage of a [`super::ManagedService`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedServicePhase {
    /// The child process has spawned and has not yet reported ready or refused.
    Booting,
    /// The child reported ready and is serving work.
    Ready,
    /// The service is finishing in-flight work before shutting down.
    Draining,
    /// Termination is in progress (either via a stop signal or because the
    /// child accepted shutdown).
    Stopping,
    /// A requested drain or stop finished and the child process was reaped.
    Stopped,
    /// The child refused startup, exited unexpectedly, or encountered a
    /// supervision/cleanup failure.
    Failed,
}

impl ManagedServicePhase {
    /// Returns `true` for [`Self::Stopped`] and [`Self::Failed`], after which
    /// no further lifecycle transitions can occur.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }
}

/// Reason a child service refused to start (for example, a missing config file
/// or an address already in use).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedServiceRefusal {
    /// Human-readable explanation of why startup was refused.
    pub message: String,
    /// Optional application exit code requested by the child process.
    pub exit_code: Option<u8>,
}

/// Startup readiness reported for a [`super::ManagedService`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum ManagedServiceReadiness {
    /// Neither readiness nor refusal has been reported yet.
    Pending,
    /// Startup succeeded and the service is ready to handle work.
    Ready,
    /// Startup was refused by the child service.
    Refused(ManagedServiceRefusal),
}

/// Most recent health status reported for a [`super::ManagedService`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ManagedServiceHealth {
    /// No health status has been reported yet.
    Unknown,
    /// The service reports healthy operation.
    Healthy,
    /// The service reports degraded or unhealthy operation with a short
    /// diagnostic message.
    Unhealthy(String),
}

/// Operating-system exit status collected when the root child process was
/// reaped.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedServiceExit {
    /// Exit code returned by `main`/`exit`, if the child exited normally.
    pub code: Option<i32>,
    /// Unix signal number that terminated the child, if killed by a signal.
    pub signal: Option<i32>,
}

/// Final reason a [`super::ManagedService`] ended.
///
/// Present in [`ManagedServiceStatus::outcome`] once
/// [`ManagedServicePhase::is_terminal`] is `true`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ManagedServiceOutcome {
    /// The service stopped in response to a drain or stop request.
    Stopped {
        /// Reaped exit status of the root child process.
        exit: ManagedServiceExit,
        /// `true` if teardown escalated to `SIGKILL`.
        forced: bool,
    },
    /// The child refused startup, and the refusal was preserved through final
    /// process exit.
    Refused {
        /// Refusal details reported by the child.
        refusal: ManagedServiceRefusal,
        /// Reaped exit status of the root child process.
        exit: ManagedServiceExit,
    },
    /// The child exited on its own without a drain or stop request.
    Exited {
        /// Reaped exit status of the root child process.
        exit: ManagedServiceExit,
    },
    /// Supervision or process-group cleanup failed; background cleanup still
    /// runs to ensure no child processes leak.
    Failed {
        /// Short description of the failure.
        message: String,
    },
}

/// Snapshot of a [`super::ManagedService`]'s current lifecycle state.
///
/// Published over [`super::ManagedService::status`] only when a state change
/// occurs; repeated no-op commands leave [`revision`](Self::revision) unchanged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedServiceStatus {
    /// Generation number assigned when this service was launched.
    pub generation: NonZeroU64,
    /// Exact PID and OS start token of the root child process.
    pub root: ProcessIdentity,
    /// Current lifecycle phase.
    pub phase: ManagedServicePhase,
    /// Monotonic counter incremented only when a snapshot field changes.
    pub revision: u64,
    /// Current startup readiness or refusal state.
    pub readiness: ManagedServiceReadiness,
    /// Most recently reported service health.
    pub health: ManagedServiceHealth,
    /// Instant when drain will escalate to the configured graceful stop signal,
    /// if armed.
    pub stop_deadline: Option<Instant>,
    /// Instant when the child's process group will be force-killed with
    /// `SIGKILL`, if armed.
    pub kill_deadline: Option<Instant>,
    /// `true` once teardown has escalated to `SIGKILL`.
    pub forced: bool,
    /// Final outcome, populated once [`phase`](Self::phase) is terminal.
    pub outcome: Option<ManagedServiceOutcome>,
}

/// Final result produced by [`super::ManagedServiceWait`] after the managed
/// service finishes.
#[derive(Debug)]
pub struct ManagedServiceCompletion {
    /// Final lifecycle snapshot recorded by the supervisor.
    pub status: ManagedServiceStatus,
    /// Any remaining captured stdout/stderr lines drained at shutdown.
    ///
    /// `Ok(None)` means output capture was disabled on [`ProcessLaunchSpec`];
    /// `Err(_)` means final output collection failed (for example, because
    /// process-group cleanup failed first).
    pub output: Result<Option<ProcessOutputBatch>, ManagedServiceControlError>,
    /// Future resolving to the result of background process-group cleanup if
    /// initial cleanup had to continue asynchronously.
    pub cleanup: ManagedServiceCleanupCompletion,
}

/// Future returned in [`ManagedServiceCompletion::cleanup`] that resolves to
/// the result of background process-group cleanup.
///
/// When immediate teardown already verified that every process in the child's
/// group exited, awaiting this future returns `Ok(())` right away. Otherwise
/// it waits for the background cleanup worker's first recovery round.
#[derive(Debug)]
pub struct ManagedServiceCleanupCompletion {
    pub(crate) retained: RetainedCleanup,
}

impl Future for ManagedServiceCleanupCompletion {
    type Output = Result<(), ManagedServiceCleanupError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.retained)
            .poll(context)
            .map(|result| result.map_err(ManagedServiceCleanupError::from))
    }
}

/// Error returned by [`super::ManagedService::launch`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ManagedServiceLaunchError {
    /// Could not register the Unix `SIGCHLD` listener with Tokio.
    ChildEvents(std::io::Error),
    /// Spawning the child process, reading its exact identity, or starting
    /// output capture failed.
    Process(ProcessRegistryError),
}

impl fmt::Display for ManagedServiceLaunchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChildEvents(error) => write!(formatter, "could not observe child exits: {error}"),
            Self::Process(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ManagedServiceLaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ChildEvents(error) => Some(error),
            Self::Process(error) => Some(error),
        }
    }
}

impl From<ProcessRegistryError> for ManagedServiceLaunchError {
    fn from(error: ProcessRegistryError) -> Self {
        Self::Process(error)
    }
}

/// Error returned when a [`super::ManagedServiceController`] command fails.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ManagedServiceControlError {
    /// The supervisor task has already exited and closed its command queue.
    Closed,
    /// The supervisor task stopped after accepting the command but before
    /// sending a reply.
    ResponseDropped,
    /// Adding a relative timeout to the current monotonic clock overflowed
    /// [`tokio::time::Instant`].
    DeadlineOverflow,
    /// Signaling the child process or reading its captured output failed.
    Operation(String),
}

impl fmt::Display for ManagedServiceControlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => formatter.write_str("the managed service is closed"),
            Self::ResponseDropped => {
                formatter.write_str("the managed service ended before acknowledging the command")
            }
            Self::DeadlineOverflow => {
                formatter.write_str("the managed-service deadline exceeds the monotonic clock")
            }
            Self::Operation(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ManagedServiceControlError {}

/// Error returned when [`super::ManagedServiceWait`] cannot retrieve the
/// service's completion record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ManagedServiceWaitError {
    /// The supervisor task was cancelled or panicked before publishing its
    /// [`ManagedServiceCompletion`].
    ActorDropped,
}

impl fmt::Display for ManagedServiceWaitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the managed-service actor ended without completion")
    }
}

impl std::error::Error for ManagedServiceWaitError {}
