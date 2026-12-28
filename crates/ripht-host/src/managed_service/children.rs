//! The registry that owns a service's child, and the failure endpoint that has
//! to stay open until the child's group is gone.

use crate::process::{
    FailedLaunch, OwnedProcessRegistry, ProcessIdentity, ProcessLaunchSpec, ProcessOutputActivity,
    ProcessRegistryError, RetainedCleanup,
};

use tokio::sync::watch;

use super::failure_guard::{CleanupError, FailureRegistration};

/// Empty after [`Self::retain`] or while its own thread has it.
#[derive(Default)]
pub(super) struct Children {
    registry: Option<OwnedProcessRegistry>,
    pub(super) failure: Option<FailureRegistration>,
}

pub(super) struct Launched {
    pub(super) identity: ProcessIdentity,
    pub(super) output: Option<watch::Receiver<ProcessOutputActivity>>,
}

impl Children {
    pub(super) fn new(
        registry: OwnedProcessRegistry,
        failure: Option<FailureRegistration>,
    ) -> Self {
        Self {
            registry: Some(registry),
            failure,
        }
    }

    pub(super) fn registry(&self) -> &OwnedProcessRegistry {
        self.registry
            .as_ref()
            .expect("the work on it returns the registry before the next use")
    }

    /// Launches the service's child from the caller's thread, without waiting
    /// for any process.
    pub(super) fn launch(
        &self,
        specification: ProcessLaunchSpec,
    ) -> Result<Launched, FailedLaunch> {
        let registry = self.registry();
        let identity = registry.start(specification)?.identity();

        Ok(Launched {
            identity,
            output: registry.subscribe_output(identity)?,
        })
    }

    /// Ends what a failed launch started and tells the failure guard the
    /// result. May wait for the group and its output.
    pub(super) fn roll_back(&mut self, launch: FailedLaunch) -> ProcessRegistryError {
        let error = launch.roll_back();

        match &error {
            ProcessRegistryError::Cleanup { .. } | ProcessRegistryError::Wait { .. } => {
                self.report(&Err(CleanupError::LaunchRollbackUnverified));
            }
            _ => {
                let _ = self.cleanup();
            }
        }

        error
    }

    /// Ends the group and tells the failure guard the result. May wait for the
    /// group and its output.
    pub(super) fn cleanup(&mut self) -> Result<(), CleanupError> {
        let result = self
            .registry
            .as_mut()
            .expect("the work on it returns the registry before the next use")
            .cleanup()
            .map_err(CleanupError::from);

        self.report(&result);

        result
    }

    /// Leaves what is left of the group to the retirement worker.
    pub(super) fn retain(&mut self) -> RetainedCleanup {
        let failure = self.failure.take();
        let Some(registry) = self.registry.take() else {
            return RetainedCleanup::finished();
        };

        registry.retain_cleanup(move || {
            if let Some(failure) = failure {
                failure.finish(Ok(()));
            }
        })
    }

    fn report(&mut self, cleanup: &Result<(), CleanupError>) {
        match cleanup {
            Ok(()) => {
                if let Some(failure) = self.failure.take() {
                    failure.finish(Ok(()));
                }
            }
            Err(error) => {
                if let Some(failure) = &self.failure {
                    failure.fail(error.clone());
                }
            }
        }
    }
}

impl Drop for Children {
    fn drop(&mut self) {
        drop(self.retain());
    }
}
