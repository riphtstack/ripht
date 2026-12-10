//! PHP application discovery and requests.

use std::path::Path;

use ripht_app::{ApplicationPlan, Environment, RiphtConfig};

pub use ripht_app::{
    ComposerAutoload, ComposerProject, ConsoleEntrypoint, DiscoveryError, DiscoveryFingerprint,
    Entrypoints, PlanError, ProjectCandidate, ProjectDescriptor, ProjectDiscovery, ProjectPath,
    ProjectRoot, ProjectSelection, Psr0Root, Psr4Root, Requirement, RequirementScope,
    RuntimeIdentity, SourceIdentity, WebEntrypoint,
};

#[cfg(feature = "run")]
mod request;

#[cfg(feature = "run")]
pub use request::{AppCommand, AppRequestError, AppWebRequest};

#[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
mod index;

#[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
pub use index::IndexRefresh;

/// A discovered PHP application and its request environment.
#[derive(Clone, Debug)]
pub struct App {
    project: ripht_app::App,
    #[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
    source: std::sync::Arc<std::sync::Mutex<Option<crate::SourceEngine>>>,
    pub(crate) config: Option<RiphtConfig>,
    #[cfg(feature = "run")]
    pub(crate) environment: Option<Environment>,
    #[cfg(feature = "native-functions")]
    pub(crate) functions: Vec<crate::NativeFunction>,
}

impl App {
    /// Discovers a Composer project at or above the supplied path.
    pub fn discover(path: impl AsRef<Path>) -> Result<Self, DiscoveryError> {
        Ok(Self {
            project: ripht_app::App::discover(path)?,
            #[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
            source: Default::default(),
            config: None,
            #[cfg(feature = "run")]
            environment: None,
            #[cfg(feature = "native-functions")]
            functions: Vec::new(),
        })
    }

    /// Returns the application's canonical root directory.
    pub fn root(&self) -> &Path {
        self.descriptor().root().path()
    }

    /// Returns the parsed Composer project.
    pub fn composer(&self) -> &ComposerProject {
        self.descriptor().composer()
    }

    /// Returns the discovered web entrypoint.
    pub fn web(&self) -> Option<&WebEntrypoint> {
        self.descriptor().entrypoints().web()
    }

    /// Returns the discovered console entrypoint.
    pub fn console(&self) -> Option<&ConsoleEntrypoint> {
        self.descriptor().entrypoints().console()
    }

    /// Returns the application's discovery fingerprint.
    pub fn fingerprint(&self) -> &DiscoveryFingerprint {
        self.descriptor().fingerprint()
    }

    /// Returns the immutable discovered project metadata.
    pub fn descriptor(&self) -> &ProjectDescriptor {
        self.project.descriptor()
    }

    /// Attaches configuration for the application's canonical root.
    pub fn config(mut self, config: RiphtConfig) -> Result<Self, PlanError> {
        if self.config.is_some() {
            return Err(PlanError::ConfigAlreadyAttached);
        }
        if config.app_root() != self.root() {
            return Err(PlanError::ConfigRootMismatch);
        }
        self.config = Some(config);
        Ok(self)
    }

    /// Sets environment values for the application's PHP requests.
    #[cfg(feature = "run")]
    pub fn environment(mut self, environment: Environment) -> Self {
        self.environment = Some(environment);
        self
    }

    pub(crate) fn into_plan(
        self,
        environment: Environment,
        runtime: RuntimeIdentity,
    ) -> crate::Result<ApplicationPlan> {
        #[cfg(feature = "native-functions")]
        if !self.functions.is_empty() {
            return Err(crate::NativeFunctionError::LinkedWorkerRequired.into());
        }
        let plan = self.project.into_plan(environment, runtime);
        match self.config {
            Some(config) => Ok(plan.with_config(config)?),
            None => Ok(plan),
        }
    }
}
