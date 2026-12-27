//! Out-of-band failure guard and cleanup-completion handle for a
//! [`super::ManagedService`].

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use crate::process::ProcessRegistryError;
use crate::process::failure_conduit::FailureReceiver;

use super::state::ServiceEvent;

/// Error reported when process-group cleanup for a managed service could not
/// be verified.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ManagedServiceCleanupError {
    /// The supervisor dropped its cleanup registration without reporting
    /// success or failure.
    Abandoned,
    /// Launch failed part-way through and rolling back the partially spawned
    /// child could not be verified.
    LaunchRollbackUnverified,
    /// Process-group cleanup returned a [`ProcessRegistryError`].
    Operation(Arc<ProcessRegistryError>),
}

impl fmt::Display for ManagedServiceCleanupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Abandoned => {
                formatter.write_str("managed-service cleanup owner disappeared before verification")
            }
            Self::LaunchRollbackUnverified => formatter
                .write_str("managed-service launch rollback could not verify producer cleanup"),
            Self::Operation(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ManagedServiceCleanupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Operation(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<ProcessRegistryError> for ManagedServiceCleanupError {
    fn from(error: ProcessRegistryError) -> Self {
        Self::Operation(Arc::new(error))
    }
}

/// Out-of-band trigger paired with [`super::ManagedServiceConfig::with_failure_guard`]
/// that initiates bounded teardown when a separate failure monitor sees a
/// child crash or failure packet.
///
/// Unlike [`super::ManagedServiceController`] commands, signaling this guard
/// bypasses the regular command queue so a full queue cannot block emergency
/// shutdown. Calling [`Self::report`] (or dropping the guard) locks in the
/// forced-kill deadline at `observed_at + kill_after`.
///
/// The guard also keeps the associated [`FailureReceiver`] alive until the
/// entire child process group has been cleaned up, and lets callers await that
/// cleanup through [`Self::subscribe_cleanup`].
pub struct ManagedServiceFailureGuard {
    notification: Option<oneshot::Sender<Instant>>,
    cleanup: watch::Receiver<Option<Result<(), ManagedServiceCleanupError>>>,
}

impl ManagedServiceFailureGuard {
    /// Records the first failure timestamp and triggers bounded drain on the
    /// supervised service.
    ///
    /// Only the first call takes effect; later calls are ignored so the
    /// forced-kill deadline cannot be pushed back.
    pub fn report(&mut self, observed_at: Instant) {
        if let Some(notification) = self.notification.take() {
            let _ = notification.send(observed_at);
        }
    }

    /// Returns a cloneable [`ManagedServiceCleanup`] handle that resolves once
    /// launch rollback or full child process-group cleanup has been verified.
    pub fn subscribe_cleanup(&self) -> ManagedServiceCleanup {
        ManagedServiceCleanup {
            completed: self.cleanup.clone(),
        }
    }
}

impl Drop for ManagedServiceFailureGuard {
    fn drop(&mut self) {
        self.report(Instant::now());
    }
}

/// Cloneable handle for awaiting verified cleanup of a managed service's child
/// process group.
///
/// Obtain one from [`ManagedServiceFailureGuard::subscribe_cleanup`] before
/// launching the service so cleanup can be awaited even if launch fails or the
/// supervisor task panics.
#[derive(Clone)]
pub struct ManagedServiceCleanup {
    completed: watch::Receiver<Option<Result<(), ManagedServiceCleanupError>>>,
}

impl ManagedServiceCleanup {
    /// Waits until launch rollback or full process-group cleanup finishes.
    ///
    /// # Errors
    ///
    /// Returns [`ManagedServiceCleanupError::Operation`] or
    /// [`ManagedServiceCleanupError::LaunchRollbackUnverified`] if cleanup
    /// failed, or [`ManagedServiceCleanupError::Abandoned`] if the supervisor
    /// dropped without reporting an outcome.
    pub async fn wait(&mut self) -> Result<(), ManagedServiceCleanupError> {
        loop {
            if let Some(result) = self.completed.borrow_and_update().clone() {
                return result;
            }

            self.completed
                .changed()
                .await
                .map_err(|_| ManagedServiceCleanupError::Abandoned)?;
        }
    }
}

pub(super) struct FailureRegistration {
    notification: Option<oneshot::Receiver<Instant>>,
    kill_after: Duration,
    // Explicit actor cleanup settles before this lease is released, even
    // when the receiving task panics and loses every other endpoint reference.
    _endpoint: Arc<FailureReceiver>,
    completion: watch::Sender<Option<Result<(), ManagedServiceCleanupError>>>,
}

impl FailureRegistration {
    pub(super) fn new(
        endpoint: Arc<FailureReceiver>,
        kill_after: Duration,
    ) -> (Self, ManagedServiceFailureGuard) {
        let (notification, received) = oneshot::channel();
        let (completion, cleanup) = watch::channel(None);
        let registration = Self {
            notification: Some(received),
            kill_after,
            _endpoint: endpoint,
            completion,
        };
        let guard = ManagedServiceFailureGuard {
            notification: Some(notification),
            cleanup,
        };

        (registration, guard)
    }

    pub(super) fn fail(&self, error: ManagedServiceCleanupError) {
        self.completion.send_if_modified(|outcome| {
            if outcome.is_some() {
                return false;
            }

            *outcome = Some(Err(error));

            true
        });
    }

    pub(super) fn finish(self, result: Result<(), ManagedServiceCleanupError>) {
        let Self {
            completion,
            _endpoint,
            ..
        } = self;

        // The exact tree is terminal. Release the endpoint before publishing
        // completion; a previously reported failure remains sticky.
        drop(_endpoint);

        completion.send_if_modified(|outcome| {
            if outcome.is_some() {
                return false;
            }

            *outcome = Some(result);

            true
        });
    }

    pub(super) async fn observe(&mut self) -> ServiceEvent {
        let Some(notification) = self.notification.as_mut() else {
            return std::future::pending().await;
        };
        let observed_at = notification.await.unwrap_or_else(|_| Instant::now());

        self.notification = None;

        match observed_at.checked_add(self.kill_after) {
            Some(kill_at) => ServiceEvent::Drain {
                stop_at: None,
                kill_at: Some(kill_at),
            },
            None => ServiceEvent::Stop {
                kill_at: None,
                forced: true,
            },
        }
    }
}

#[cfg(test)]
mod tests;
