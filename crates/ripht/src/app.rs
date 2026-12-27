//! Discover a Composer PHP project and run or serve it from Rust.
//!
//! [`App`] is the main starting point for working with a PHP application.
//! Point [`App::discover`] at any directory inside a Composer project to locate
//! `composer.json`, the web front controller (`public/index.php` by default),
//! and any console script (`artisan`, `bin/console`, `console`, or `bin/app`).
//!
//! From an [`App`], you can:
//! - Load `ripht.toml` and `RIPHT_*` overrides with [`App::load_config`].
//! - Configure startup PHP INI directives with [`App::php_ini`].
//! - Attach environment variables (`App::env_vars`), function tracing
//!   (`App::trace`), or Rust functions and classes (`App::function`,
//!   `App::class`).
//! - Run in-process HTTP requests (`App::get`, `App::post`, `App::request`) or
//!   console commands (`App::command`).
//! - Index PHP source files without running PHP (`App::index`).
//! - Serve the application over HTTP with a pool of worker processes
//!   (`App::serve`, `App::pool`).
//!
//! ```rust,no_run
//! # #[cfg(feature = "run")]
//! # fn main() -> ripht::Result<()> {
//! use ripht::App;
//!
//! let app = App::discover("hello")?.load_config()?;
//! let response = app.get("/hello?name=Rust").send()?;
//! println!("{} {}", response.status(), response.text());
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "run"))]
//! # fn main() {}
//! ```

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

#[cfg(feature = "serve")]
pub(crate) use request::configure_linked_worker;
#[cfg(feature = "run")]
pub use request::{AppCommand, AppRequestError, AppWebRequest};

#[cfg(all(
    feature = "run",
    feature = "runtime-bundle",
    any(target_os = "linux", target_os = "macos")
))]
pub use crate::embedded::{EmbeddedApp, EmbeddedAppError};
#[cfg(all(
    feature = "run",
    feature = "runtime-bundle",
    any(target_os = "linux", target_os = "macos")
))]
pub use ripht_build::ApplicationBundleError;

#[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
mod index;

#[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
pub use index::IndexRefresh;

/// A discovered Composer PHP application together with its runtime settings.
///
/// Build an `App` with [`App::discover`], then chain configuration methods
/// before sending in-process requests or starting an HTTP server:
///
/// - [`App::load_config`] loads `ripht.toml` and `RIPHT_*` environment
///   overrides.
/// - [`App::php_ini`] adds startup INI entries applied before PHP boots.
/// - `App::env_vars` and `App::trace` (with the `run` feature) attach default
///   environment variables and function-call tracing.
/// - `App::function` and `App::class` (with the `native-functions` feature)
///   register Rust closures and classes callable from PHP.
/// - `App::transform` (with the `transform` feature) rewrites or rejects each
///   PHP file as PHP compiles it.
/// - `App::extensions` and `App::serve` (with the `serve` feature) mount Rust
///   extensions and start a multi-process HTTP server.
///
/// Cloning an `App` is cheap and shares its discovered project metadata and
/// any registered Rust closures.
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
    /// Whether the files were unpacked from this executable.
    pub(crate) embedded: bool,
}

/// Factory closure that builds an application's extension set once in the
/// parent process and once in each worker process.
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
    /// Discovers a Composer PHP project at or above `path`.
    ///
    /// Walks upward from `path` until it finds `composer.json`, then records
    /// the project's canonical root, autoload metadata, web entrypoint
    /// (`public/index.php`), and console script (`artisan`, `bin/console`,
    /// `console`, or `bin/app`, whichever exists first).
    ///
    /// # Errors
    ///
    /// Returns [`DiscoveryError`] if `path` does not exist, no `composer.json`
    /// is found, or `composer.json` cannot be parsed.
    pub fn discover(path: impl AsRef<Path>) -> Result<Self, DiscoveryError> {
        ripht_app::App::discover(path).map(Self::from_project)
    }

    pub(crate) fn from_project(project: ripht_app::App) -> Self {
        Self {
            project,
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
            embedded: false,
        }
    }

    /// Returns the application's canonical root directory (the directory
    /// containing `composer.json`).
    pub fn root(&self) -> &Path {
        self.descriptor().root().path()
    }

    /// Returns the parsed `composer.json` metadata (package name, autoload
    /// roots, and requirements).
    pub fn composer(&self) -> &ComposerProject {
        self.descriptor().composer()
    }

    /// Returns the discovered web entrypoint (`public/` and front controller),
    /// or `None` if no conventional front controller was found.
    pub fn web(&self) -> Option<&WebEntrypoint> {
        self.descriptor().entrypoints().web()
    }

    /// Returns the discovered console script (`artisan`, `bin/console`,
    /// `console`, or `bin/app`), or `None` if none exists.
    pub fn console(&self) -> Option<&ConsoleEntrypoint> {
        self.descriptor().entrypoints().console()
    }

    /// Returns the deterministic fingerprint of the discovered project layout.
    pub fn fingerprint(&self) -> &DiscoveryFingerprint {
        self.descriptor().fingerprint()
    }

    /// Returns the full immutable metadata produced by project discovery.
    pub fn descriptor(&self) -> &ProjectDescriptor {
        self.project.descriptor()
    }

    /// Loads `ripht.toml` from [`App::root`] (walking up parent directories to
    /// the user's home directory if none exists in [`App::root`]) and applies
    /// `RIPHT_*` environment variable overrides, replacing any configuration
    /// loaded earlier.
    ///
    /// For an app that `App::embedded` opened, only [`App::root`] is searched.
    ///
    /// Call this before `get()`/`post()` or `serve()` when you want Ripht to
    /// honor `[app] public`, `[app] front_controller`, `[php.ini]`, `[serve]`,
    /// and `[serve.trace]` from `ripht.toml`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if `ripht.toml` contains invalid TOML, an
    /// unknown key, or an invalid override value.
    pub fn load_config(mut self) -> Result<Self, ConfigError> {
        self.config = Some(if self.embedded {
            RiphtConfig::builder(self.root())
                .environment(std::env::vars_os())
                .build()?
        } else {
            RiphtConfig::load(self.root())?
        });
        Ok(self)
    }

    /// Returns the configuration loaded by [`App::load_config`], or `None` if
    /// configuration has not been loaded.
    pub fn config(&self) -> Option<&RiphtConfig> {
        self.config.as_ref()
    }

    /// Sets a PHP INI directive applied before PHP starts, both in-process and
    /// in every served worker.
    ///
    /// Because these entries are applied before engine startup, startup-only
    /// (`PHP_INI_SYSTEM`) directives such as `opcache.*` and `disable_functions`
    /// take effect. Entries added here override `php.ini`, `PHPRC`,
    /// `PHP_INI_SCAN_DIR`, and `[php.ini]` from [`load_config`](Self::load_config)
    /// regardless of call order. Calling `php_ini` twice for the same directive
    /// keeps the later value.
    ///
    /// PHP reads `value` as `php -d` does. One that starts with a letter or a
    /// digit can be an expression, such as `E_ALL & ~E_NOTICE`, so put a Windows
    /// path that holds `~`, `(` or `&` in double quotes: `"\"C:\\Logs~1\\php.log\""`.
    ///
    /// If PHP does not recognize a directive name, the first request or server
    /// startup fails with an error naming both the directive and `App::php_ini`.
    /// When converting an `App` into an `ApplicationPlan`, call
    /// [`load_config`](Self::load_config) first so the plan has a configuration
    /// object to carry these entries.
    ///
    /// ```rust,no_run
    /// use ripht::App;
    ///
    /// let app = App::discover("hello")?
    ///     .php_ini("memory_limit", "512M")
    ///     .php_ini("opcache.enable", "1");
    /// # Ok::<(), ripht::Error>(())
    /// ```
    #[must_use]
    pub fn php_ini(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let (name, value) = (name.into(), value.into());
        match self.php_ini.iter_mut().find(|(known, _)| *known == name) {
            Some((_, known)) => *known = value,
            None => self.php_ini.push((name, value)),
        }
        self
    }

    /// Attaches environment variables exposed to PHP via `getenv()` and `$_ENV`
    /// for in-process requests and every served worker.
    ///
    /// Per-request `.env(name, value)` calls on [`AppWebRequest`] or
    /// [`AppCommand`] override matching variables from this set for that
    /// request only.
    #[cfg(feature = "run")]
    pub fn env_vars(mut self, env_vars: EnvVars) -> Self {
        self.env_vars = Some(env_vars);
        self
    }

    /// Enables PHP function-call tracing for requests executed through this
    /// `App`.
    ///
    /// Each in-process `send()` and `output()` returns the recorded call tree
    /// in `ExecutionResult::trace()`, and a served application publishes it as
    /// `HostFact::RequestTrace`. Patterns match both userland PHP functions and
    /// built-in functions such as `json_encode` or `PDO::query`.
    ///
    /// Calling `trace` replaces any `[serve.trace]` patterns loaded from
    /// `ripht.toml` — even when `patterns` is empty, which disables tracing for
    /// this `App`. Any process-wide selection set directly through
    /// [`Engine::set_trace_patterns`](crate::Engine::set_trace_patterns) is
    /// restored after each request. A malformed pattern fails the request or
    /// server startup with [`Error::Trace`](crate::Error::Trace).
    ///
    /// PHP's function-trace hook must be registered before PHP first starts in
    /// the process. If another request already started PHP without tracing,
    /// `send()` and `output()` return
    /// `Error::Trace(TraceError::NotRegistered)`.
    #[cfg(feature = "run")]
    pub fn trace(mut self, patterns: crate::execution::TracePatterns) -> Self {
        self.trace = Some(patterns);
        self
    }

    /// Registers statically linked Rust extensions for [`App::serve`].
    ///
    /// Extensions can mount Rust HTTP routes alongside PHP and, with the
    /// `native-functions` feature, register native PHP functions, background
    /// offload jobs, and duplex byte channels inside workers.
    ///
    /// `build` runs once in the parent server process (to collect HTTP routes
    /// and compute the worker fingerprint) and once in each worker process
    /// (to register worker-side capabilities). Inside a worker, `build` runs
    /// synchronously before Tokio starts and while the process is still
    /// single-threaded, so it must not spawn threads or write to stdout (write
    /// diagnostics to stderr).
    ///
    /// `build` must produce the same worker-side registrations on every run:
    /// during the worker handshake, the parent compares worker extension names,
    /// versions, and typed function/class signatures, and refuses any worker
    /// that does not match. Calling `extensions` a second time replaces the
    /// earlier factory.
    ///
    /// Extensions work only with [`App::serve`] using linked workers:
    /// - Calling `send()` or `output()` returns
    ///   [`AppRequestError::ExtensionsNeedServe`].
    /// - Using a separate bundled worker source fails with
    ///   [`ServeErrorKind::Extensions`](crate::ServeErrorKind::Extensions).
    /// - In an async binary with Tokio, build the same `App` in synchronous
    ///   `main` and return early if [`crate::worker::dispatch_with`] returns
    ///   `Ok(true)`, before creating the Tokio runtime.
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

    /// Configures single-use PHP child processes started via
    /// `ripht_process_run` inside linked workers.
    ///
    /// Relative paths in `boot` resolve against [`App::root`]. Register
    /// [`RuntimeFloorExtension`](crate::advanced::extension::RuntimeFloorExtension)
    /// alongside this call so PHP can invoke `ripht_process_run`. Pass an
    /// absolute path to [`App::discover`] when re-executing the same binary,
    /// because a worker may change its working directory. In an async binary,
    /// call [`crate::worker::dispatch_with`] before starting Tokio (or let
    /// [`AppServer::run`](crate::AppServer::run) dispatch workers and children).
    ///
    /// Reap child processes from PHP with `ripht_process_reap` rather than
    /// installing custom `SIGCHLD` or `waitpid` handlers, so the runtime can
    /// track child exit status without racing PID reuse.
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
