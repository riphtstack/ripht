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

/// Configuration for one host-neutral managed child service.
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
    /// Creates a managed service with a bounded 32-command mailbox.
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

    /// Sets the bounded actor mailbox capacity.
    #[must_use]
    pub fn command_capacity(mut self, capacity: NonZeroUsize) -> Self {
        self.command_capacity = capacity;
        self
    }

    /// Sets the optional signal delivered when drain begins.
    #[must_use]
    pub fn drain_signal(mut self, signal: Option<ProcessSignal>) -> Self {
        self.drain_signal = signal;
        self
    }

    /// Sets the graceful stop signal delivered after drain or on stop.
    #[must_use]
    pub fn stop_signal(mut self, signal: ProcessSignal) -> Self {
        self.stop_signal = signal;
        self
    }

    /// Sets the forced-stop deadline used after startup refusal.
    #[must_use]
    pub fn refusal_kill_after(mut self, timeout: Option<Duration>) -> Self {
        self.refusal_kill_after = timeout;
        self
    }

    /// Registers one prelaunch monitor outside the ordinary command mailbox.
    ///
    /// The endpoint remains owned until launch rollback or exact tree cleanup.
    /// The guard freezes the hard budget at its first observation, including
    /// observations made before the actor is launched.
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

/// One drain request expressed as real deadlines relative to receipt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ManagedServiceDrain {
    /// Delay before the actor escalates from drain to graceful stop.
    pub stop_after: Option<Duration>,
    /// Delay before the actor forces the exact process tree to stop.
    pub kill_after: Option<Duration>,
}

/// One explicit stop request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedServiceStop {
    /// Delivers the configured stop signal and optionally forces later.
    Graceful {
        /// Delay before forced stop; `None` leaves no deadline armed.
        kill_after: Option<Duration>,
    },
    /// Forces the exact process tree immediately.
    Forced,
}

/// Lifecycle phase owned by the managed-service actor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedServicePhase {
    /// The child exists but has not reported readiness.
    Booting,
    /// The child accepted service work.
    Ready,
    /// New work is closed while existing work drains.
    Draining,
    /// Process termination is underway by actor signal or child acceptance.
    Stopping,
    /// Requested teardown completed and the child was reaped.
    Stopped,
    /// Startup or runtime ended without a successful requested stop.
    Failed,
}

impl ManagedServicePhase {
    /// Reports whether no later lifecycle transition is possible.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }
}

/// A typed startup refusal from the child service.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedServiceRefusal {
    /// Human-readable refusal detail.
    pub message: String,
    /// Product exit code requested by the child, when present.
    pub exit_code: Option<u8>,
}

/// Startup readiness observed by the actor.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum ManagedServiceReadiness {
    /// No startup result has arrived.
    Pending,
    /// The child accepted service work.
    Ready,
    /// The child refused startup.
    Refused(ManagedServiceRefusal),
}

/// Latest service health reported by an authorized adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ManagedServiceHealth {
    /// No health report has arrived.
    Unknown,
    /// The child reports normal operation.
    Healthy,
    /// The child reports a bounded diagnostic reason for degraded operation.
    Unhealthy(String),
}

/// Reaped operating-system exit facts.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedServiceExit {
    /// Normal exit code, when the platform supplied one.
    pub code: Option<i32>,
    /// Termination signal, when the platform supplied one.
    pub signal: Option<i32>,
}

/// Terminal meaning assigned by the single lifecycle owner.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ManagedServiceOutcome {
    /// A requested stop completed.
    Stopped {
        /// Reaped child status.
        exit: ManagedServiceExit,
        /// Whether teardown reached forced process termination.
        forced: bool,
    },
    /// Startup refusal was preserved through final reap.
    Refused {
        /// Child-provided refusal.
        refusal: ManagedServiceRefusal,
        /// Reaped child status.
        exit: ManagedServiceExit,
    },
    /// The child exited without a stop request.
    Exited {
        /// Reaped child status.
        exit: ManagedServiceExit,
    },
    /// Lifecycle mechanics failed and owned-child drop performed the backstop cleanup.
    Failed {
        /// Bounded failure detail.
        message: String,
    },
}

/// Changed-only lifecycle snapshot published by the actor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedServiceStatus {
    /// Service generation fixed at construction.
    pub generation: NonZeroU64,
    /// Exact root process identity.
    pub root: ProcessIdentity,
    /// Current lifecycle phase.
    pub phase: ManagedServicePhase,
    /// Revision incremented only by effective state changes.
    pub revision: u64,
    /// Startup readiness or refusal.
    pub readiness: ManagedServiceReadiness,
    /// Latest accepted health report.
    pub health: ManagedServiceHealth,
    /// Deadline for escalating drain into graceful stop.
    pub stop_deadline: Option<Instant>,
    /// Deadline for forcing the exact process tree to stop.
    pub kill_deadline: Option<Instant>,
    /// Whether teardown has escalated to forced process termination.
    pub forced: bool,
    /// Terminal outcome, present only in a terminal phase.
    pub outcome: Option<ManagedServiceOutcome>,
}

/// Terminal lifecycle result plus any bounded captured output.
#[derive(Debug)]
pub struct ManagedServiceCompletion {
    /// Final actor-owned status.
    pub status: ManagedServiceStatus,
    /// Final bounded output drain, explicit about disabled capture or failure.
    pub output: Result<Option<ProcessOutputBatch>, ManagedServiceControlError>,
    /// Result of Ripht's first bounded retained cleanup recovery round.
    pub cleanup: ManagedServiceCleanupCompletion,
}

/// Result of the first retained cleanup recovery round after actor completion.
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

/// Why managed-service construction failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ManagedServiceLaunchError {
    /// The process-event source could not be opened.
    ChildEvents(std::io::Error),
    /// Exact owned-child launch failed.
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

/// Why a typed controller command did not complete.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ManagedServiceControlError {
    /// The actor mailbox is closed.
    Closed,
    /// The actor ended before acknowledging an accepted command.
    ResponseDropped,
    /// A relative deadline cannot be represented by the monotonic clock.
    DeadlineOverflow,
    /// An exact lifecycle operation failed.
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

/// Why the completion future ended without a terminal actor result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ManagedServiceWaitError {
    /// The actor task ended without publishing completion.
    ActorDropped,
}

impl fmt::Display for ManagedServiceWaitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the managed-service actor ended without completion")
    }
}

impl std::error::Error for ManagedServiceWaitError {}
