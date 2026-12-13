//! PHP application discovery and requests.

use std::path::Path;

use ripht_app::{ApplicationPlan, ConfigError, EnvVars, RiphtConfig};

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

/// A discovered PHP application and its request environment variables.
#[derive(Clone, Debug)]
pub struct App {
    project: ripht_app::App,
    #[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
    source: std::sync::Arc<std::sync::Mutex<Option<crate::SourceEngine>>>,
    pub(crate) config: Option<RiphtConfig>,
    #[cfg(feature = "run")]
    pub(crate) env_vars: Option<EnvVars>,
    #[cfg(feature = "run")]
    pub(crate) trace: Option<crate::execution::TracePatterns>,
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
            env_vars: None,
            #[cfg(feature = "run")]
            trace: None,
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

    /// Loads the application's `ripht.toml` and `RIPHT_*` settings, replacing any loaded before.
    pub fn load_config(mut self) -> Result<Self, ConfigError> {
        self.config = Some(RiphtConfig::load(self.root())?);
        Ok(self)
    }

    /// Returns the configuration loaded by [`App::load_config`].
    pub fn config(&self) -> Option<&RiphtConfig> {
        self.config.as_ref()
    }

    /// Sets environment variables for the application's PHP requests.
    #[cfg(feature = "run")]
    pub fn env_vars(mut self, env_vars: EnvVars) -> Self {
        self.env_vars = Some(env_vars);
        self
    }

    /// Traces the PHP functions `patterns` select in this application's requests.
    ///
    /// Each `send()` and `output()` result carries the call tree in
    /// `trace()`, and a served application publishes it as
    /// `HostFact::RequestTrace`. Patterns select PHP's internal functions too,
    /// such as `json_encode` or `PDO::query`. These patterns replace the
    /// application's `[serve.trace]` configuration, even when empty, which
    /// selects nothing. They apply to this application's requests only: a
    /// selection set through
    /// [`Engine::set_trace_patterns`](crate::Engine::set_trace_patterns) is in
    /// place again after each one. A malformed pattern fails the request or
    /// server that uses it with [`Error::Trace`](crate::Error::Trace).
    ///
    /// The tracer registers when PHP first starts in the process, so trace
    /// before anything else runs PHP: `send()` and `output()` on an engine
    /// already started without it return
    /// `Error::Trace(TraceError::NotRegistered)`.
    #[cfg(feature = "run")]
    pub fn trace(mut self, patterns: crate::execution::TracePatterns) -> Self {
        self.trace = Some(patterns);
        self
    }

    pub(crate) fn into_plan(
        self,
        env_vars: EnvVars,
        runtime: RuntimeIdentity,
    ) -> crate::Result<ApplicationPlan> {
        #[cfg(feature = "native-functions")]
        if !self.functions.is_empty() {
            return Err(crate::NativeFunctionError::LinkedWorkerRequired.into());
        }
        let plan = self.project.into_plan(env_vars, runtime);
        match self.config {
            Some(config) => Ok(plan.with_config(config)?),
            None => Ok(plan),
        }
    }
}
