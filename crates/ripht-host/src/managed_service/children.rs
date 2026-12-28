//! The registry that owns a service's child, and the failure endpoint that has
//! to stay open until the child's group is gone.

use crate::process::{
    OwnedProcessRegistry, ProcessIdentity, ProcessLaunchSpec, ProcessOutputActivity,
    ProcessRegistryError, RetainedCleanup,
};

use tokio::sync::watch;

use super::failure_guard::{CleanupError, FailureRegistration};

/// Empty after [`Self::retain`] or while a blocking call has it.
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
            .expect("a blocking call returns the registry before the next use")
    }

    /// Launches the service's child, or reports how rolling it back went.
    pub(super) fn launch(
        &mut self,
        specification: ProcessLaunchSpec,
    ) -> Result<Launched, ProcessRegistryError> {
        let registry = self.registry();
        let launched = registry.launch(specification).and_then(|launch| {
            Ok(Launched {
                identity: launch.identity(),
                output: registry.subscribe_output(launch.identity())?,
            })
        });

        match &launched {
            Ok(_) => {}
            Err(ProcessRegistryError::Cleanup { .. } | ProcessRegistryError::Wait { .. }) => {
                self.report(&Err(CleanupError::LaunchRollbackUnverified));
            }
            Err(_) => {
                let _ = self.cleanup();
            }
        }

        launched
    }

    /// Ends the group and tells the failure guard the result. May wait for the
    /// group and its output.
    pub(super) fn cleanup(&mut self) -> Result<(), CleanupError> {
        let result = self
            .registry
            .as_mut()
            .expect("a blocking call returns the registry before the next use")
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
