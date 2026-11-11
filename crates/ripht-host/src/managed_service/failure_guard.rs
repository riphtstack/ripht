use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use crate::process::ProcessRegistryError;
use crate::process::failure_conduit::FailureReceiver;

use super::state::ServiceEvent;

/// Why producer-tree cleanup could not be verified.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ManagedServiceCleanupError {
    /// The registration disappeared without acknowledging a cleanup result.
    Abandoned,
    /// Launch rollback failed before the actor could own the child.
    LaunchRollbackUnverified,
    /// Exact owned-process cleanup failed.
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

/// One monitor's independent obligation to drain its exact managed service.
///
/// Reporting or dropping this guard bypasses the ordinary command mailbox.
/// Its registration retains the failure endpoint through owned-tree cleanup.
pub struct ManagedServiceFailureGuard {
    notification: Option<oneshot::Sender<Instant>>,
    cleanup: watch::Receiver<Option<Result<(), ManagedServiceCleanupError>>>,
}

impl ManagedServiceFailureGuard {
    /// Freezes the first observed failure time; subsequent reports do nothing.
    pub fn report(&mut self, observed_at: Instant) {
        if let Some(notification) = self.notification.take() {
            let _ = notification.send(observed_at);
        }
    }

    /// Subscribes to launch rollback or exact managed-tree cleanup completion.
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

/// Cloneable completion authority available before the child is launched.
#[derive(Clone)]
pub struct ManagedServiceCleanup {
    completed: watch::Receiver<Option<Result<(), ManagedServiceCleanupError>>>,
}

impl ManagedServiceCleanup {
    /// Waits for verified cleanup; loss of the owner is an error, not completion.
    ///
    /// # Errors
    ///
    /// Returns the cleanup failure or an abandoned-registration diagnostic.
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
