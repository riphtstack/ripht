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
pub(crate) mod php_ini;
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
    pub(crate) php_ini: Vec<(String, String)>,
    #[cfg(feature = "native-functions")]
    pub(crate) functions: Vec<crate::PhpFunction>,
    #[cfg(feature = "native-functions")]
    pub(crate) classes: Vec<crate::php_class::NativeClass>,
    #[cfg(feature = "transform")]
    pub(crate) transforms: Vec<crate::transform::AppTransform>,
    #[cfg(feature = "serve")]
    pub(crate) extensions: Option<Extensions>,
    #[cfg(all(feature = "serve", feature = "native-functions"))]
    pub(crate) children: Option<crate::extension::floor::ForkBoot>,
}

/// The function that builds an application's extension set, once in the
/// parent and once in each worker.
#[cfg(feature = "serve")]
#[derive(Clone)]
pub(crate) struct Extensions(
    std::sync::Arc<
        dyn Fn() -> Result<crate::extension::RegisteredExtensions, crate::extension::ExtensionError>
            + Send
            + Sync,
    >,
);

#[cfg(feature = "serve")]
impl Extensions {
    pub(crate) fn build(
        &self,
    ) -> Result<crate::extension::RegisteredExtensions, crate::extension::ExtensionError> {
        (self.0)()
    }
}

#[cfg(feature = "serve")]
impl std::fmt::Debug for Extensions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Extensions(..)")
    }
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
            php_ini: Vec::new(),
            #[cfg(feature = "native-functions")]
            functions: Vec::new(),
            #[cfg(feature = "native-functions")]
            classes: Vec::new(),
            #[cfg(feature = "transform")]
            transforms: Vec::new(),
            #[cfg(feature = "serve")]
            extensions: None,
            #[cfg(all(feature = "serve", feature = "native-functions"))]
            children: None,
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

    /// Sets a PHP INI entry the engine starts with, in-process and in every
    /// served worker, replacing an entry for the same directive; a later call
    /// wins.
    ///
    /// Entries apply before PHP starts, so `PHP_INI_SYSTEM` directives such as
    /// `opcache.*` or `disable_functions` take effect. They win over php.ini,
    /// `PHPRC`, `PHP_INI_SCAN_DIR` and the `[php.ini]` of the configuration
    /// [`load_config`](Self::load_config) loads, before or after this call. A
    /// directive PHP does not know fails the request or the server's startup
    /// with an error naming it and `App::php_ini`. An application plan carries
    /// them in its configuration, so building one needs `load_config`.
    #[must_use]
    pub fn php_ini(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let (name, value) = (name.into(), value.into());
        match self.php_ini.iter_mut().find(|(known, _)| *known == name) {
            Some((_, known)) => *known = value,
            None => self.php_ini.push((name, value)),
        }
        self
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

    /// Registers the extensions this application serves with: Rust routes
    /// mounted beside PHP, and, with `native-functions`, the native functions,
    /// offload jobs and duplex endpoints its workers run.
    ///
    /// `build` runs once in the parent, which reads the routes and the worker
    /// fingerprint, and once in every worker, which keeps its own set. In a
    /// worker it runs after the worker recognizes its linked markers and clears
    /// them, and before the app's environment variables are applied and the
    /// worker handshake happens. It runs synchronously, before Tokio, while the
    /// process is still single-threaded, so it must start no threads and write
    /// nothing to stdout (use stderr for diagnostics). It must build the same
    /// worker-side registrations from the same inputs each time: at the
    /// handshake the parent compares the names and versions of the extensions
    /// that run in the worker, plus the typed functions' and classes' signatures, and refuses
    /// a worker whose set differs. Two different callbacks behind the same
    /// descriptor compare equal. A second call replaces the first.
    ///
    /// The extensions apply to [`App::serve`]: `send()` and `output()` on an
    /// app with extensions return [`AppRequestError::ExtensionsNeedServe`],
    /// and a bundled worker source refuses them with
    /// [`ServeErrorKind::Extensions`](crate::ServeErrorKind::Extensions).
    /// `run()` dispatches workers itself. With Tokio, build the same `App` in
    /// synchronous `main` and return when `ripht::worker::dispatch_with(&app)?`
    /// is `true`, before creating the runtime and calling `start()`.
    #[cfg(feature = "serve")]
    pub fn extensions<F>(mut self, build: F) -> Self
    where
        F: Fn() -> Result<crate::extension::RegisteredExtensions, crate::extension::ExtensionError>
            + Send
            + Sync
            + 'static,
    {
        self.extensions = Some(Extensions(std::sync::Arc::new(build)));
        self
    }

    /// Configure single-use PHP children in linked workers. Paths resolve from the
    /// app root. Register `RuntimeFloorExtension`. Use an absolute app root when
    /// discovering the same app on re-exec, since a worker can change its working
    /// directory. Call `worker::dispatch_with` before starting Tokio, or let
    /// `AppServer::run` dispatch the worker and its children.
    ///
    /// Use `ripht_process_reap` to wait for these children. Leave child status
    /// collection to the runtime, including in signal handlers. On systems without
    /// process descriptors, exclusive reaping keeps a pid reserved until cleanup.
    #[cfg(all(feature = "serve", feature = "native-functions"))]
    #[must_use]
    pub fn children(mut self, boot: crate::extension::floor::ForkBoot) -> Self {
        self.children = Some(boot);
        self
    }

    #[cfg(feature = "serve")]
    fn needs_linked_extensions(&self) -> bool {
        #[cfg(feature = "native-functions")]
        if self.children.is_some() {
            return true;
        }
        self.extensions.is_some()
    }

    pub(crate) fn into_plan(
        self,
        env_vars: EnvVars,
        runtime: RuntimeIdentity,
    ) -> crate::Result<ApplicationPlan> {
        #[cfg(feature = "native-functions")]
        if !self.functions.is_empty() || !self.classes.is_empty() {
            return Err(crate::PhpFunctionError::LinkedWorkerRequired.into());
        }
        #[cfg(feature = "transform")]
        if !self.transforms.is_empty() {
            return Err(crate::TransformError::LinkedWorkerRequired.into());
        }
        #[cfg(feature = "serve")]
        if self.needs_linked_extensions() {
            return Err(crate::serve::ServeError::extensions_need_linked_workers().into());
        }
        let plan = self.project.into_plan(env_vars, runtime);
        match self.config {
            Some(config) => {
                let config = self
                    .php_ini
                    .into_iter()
                    .fold(config, |config, (name, value)| {
                        config.with_php_ini(name, value)
                    });
                Ok(plan.with_config(config)?)
            }
            None if !self.php_ini.is_empty() => Err(PlanError::PhpIniWithoutConfig.into()),
            None => Ok(plan),
        }
    }
}
