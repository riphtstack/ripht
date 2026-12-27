//! Stable application serving over the generic host lifecycle.

use std::error::Error;
use std::fmt;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ripht_app::{ApplicationPlan, PlanError, RiphtConfig, WebEntrypoint};
use ripht_host::{
    DynamicRequest, HeldStreams, HostCalls, HostRouterConfig, PhpBuild, PhpBuildError,
    PhpRequestPayload, PhpResponseEvent, PoolConfig, ResolverConfig, RouteMount, RuntimeAdapter,
    RuntimeError, ServeResolver, TraceSelection, WorkerCount, project_request,
};
use serde::{Deserialize, Serialize};

use crate::app::php_ini::{self, PhpIniEntry};
use crate::command::extension_dir;
use crate::extension::RegisteredExtensions;
use crate::extension::fingerprint::{self, LinkedNatives};

mod app_server;
mod stop_signals;

#[doc(hidden)]
pub use stop_signals::{RollSignal, StopSignal, StopSignals};

pub use app_server::dispatch_with;
pub use app_server::{AppPool, AppServer, ListenAddress, WorkerSource, dispatch};

use ripht_host::{Acceptor, ListenerSource, TransportAcceptor};

type RouterTransform = Box<dyn FnOnce(axum::Router) -> axum::Router + Send + 'static>;

const DEFAULT_BODY_LIMIT: usize = 128 * 1024 * 1024;

/// Begins serving one validated application with one validated runtime bundle.
///
/// The returned builder performs no I/O. Set a listener address before
/// startup; Ripht derives the standard worker initialization from the runtime
/// bundle.
#[must_use]
pub fn serve(application: ApplicationPlan, runtime: PhpBuild) -> ServeBuilder {
    ServeBuilder::new(ServeApplication::Plan(Box::new(application)), runtime)
}

/// Begins serving the PHP application in `root` with one validated runtime
/// bundle, without a discovered application plan.
///
/// Workers run in `root` and receive no application environment. Requests
/// resolve through [`ResolverConfig::default`] until [`ServeBuilder::resolver`] replaces
/// it, relative to `root`. No declared runtime identity exists to compare, so
/// the bundle's own identity is the one workers must announce. Everything else
/// matches [`serve`], including the standard worker initialization.
#[must_use]
pub fn serve_directory(root: impl Into<PathBuf>, runtime: PhpBuild) -> ServeBuilder {
    ServeBuilder::new(ServeApplication::Directory(root.into()), runtime)
}

/// What one server serves: a discovered application plan, or a directory.
enum ServeApplication {
    Plan(Box<ApplicationPlan>),
    Directory(PathBuf),
}

impl ServeApplication {
    fn root(&self) -> &Path {
        match self {
            Self::Plan(plan) => plan.root(),
            Self::Directory(root) => root,
        }
    }
}

/// Progressive configuration for one PHP HTTP server.
pub struct ServeBuilder {
    application: ServeApplication,
    runtime: PhpBuild,
    listener: Option<ListenerSource>,
    acceptor: Option<TransportAcceptor>,
    pool: PoolConfig,
    resolver: Option<ResolverConfig>,
    router: HostRouterConfig,
    router_transform: Option<RouterTransform>,
    trace_selection: Option<TraceSelection>,
    function_tracing: bool,
    mounts: Vec<RouteMount>,
    host_calls: HostCalls,
    linked_natives: LinkedNatives,
    php_ini: Vec<PhpIniEntry>,
    app_server: bool,
    drain_workers_on_signal: bool,
    write_timeout: Option<Duration>,
}

impl ServeBuilder {
    fn new(application: ServeApplication, runtime: PhpBuild) -> Self {
        let (php_ini, write_timeout) = match &application {
            ServeApplication::Plan(plan) => (
                php_ini::entries(plan.config(), &[]),
                plan.config().and_then(RiphtConfig::write_timeout),
            ),
            ServeApplication::Directory(_) => (Vec::new(), None),
        };
        Self {
            application,
            runtime,
            listener: None,
            acceptor: None,
            pool: PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
                .build()
                .expect("the documented default pool policy is valid"),
            resolver: None,
            router: HostRouterConfig::new(
                NonZeroUsize::new(DEFAULT_BODY_LIMIT).expect("default body limit is nonzero"),
            ),
            router_transform: None,
            trace_selection: None,
            function_tracing: true,
            mounts: Vec::new(),
            host_calls: HostCalls::default(),
            linked_natives: LinkedNatives::new(),
            php_ini,
            app_server: false,
            drain_workers_on_signal: false,
            write_timeout,
        }
    }

    /// Starts every worker's engine with `config`'s INI entries
    /// ([`RiphtConfig::php_ini`]), replacing the entries of the application
    /// plan's configuration.
    ///
    /// A worker refuses to start when PHP does not know one of the directives,
    /// and the startup error names it and the setting it came from.
    #[must_use]
    pub fn php_ini(mut self, config: &RiphtConfig) -> Self {
        self.php_ini = php_ini::entries(Some(config), &[]);
        self
    }

    /// Whether a standard worker whose PHP forks children through
    /// `ripht_process_run` can hand them its INI entries: with the worker's own
    /// engine settings and `php_binary` as `PHP_BINARY`, they must encode to at
    /// most 2,048 bytes, or the worker refuses to start.
    ///
    /// # Errors
    ///
    /// Returns [`ServeErrorKind::RuntimePathNotUtf8`] when the bundle's
    /// `lib/php/extensions` or `php_binary` is not UTF-8.
    #[cfg(all(
        feature = "native-functions",
        any(target_os = "linux", target_os = "macos")
    ))]
    pub fn fork_ini_fits(&self, php_binary: Option<&Path>) -> Result<bool, ServeError> {
        let settings = WorkerSettings {
            function_tracing: false,
            app_server: false,
            drain_on_signal: false,
        };
        let config =
            bundled_worker_config(self.runtime.root(), &settings, php_binary, &self.php_ini)
                .map_err(|_| ServeError::runtime_path_not_utf8())?;
        Ok(crate::extension::floor::fork_ini_fits(&config))
    }

    /// Lets standard PHP workers finish requests when they receive SIGINT or SIGTERM.
    ///
    /// The host must handle these signals and request shutdown.
    #[must_use]
    pub fn drain_workers_on_signal(mut self) -> Self {
        self.drain_workers_on_signal = true;
        self
    }

    /// Sets the resolver policy for an advanced host.
    #[must_use]
    pub fn resolver(mut self, resolver: ResolverConfig) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// Sets the HTTP router policy for an advanced host.
    #[must_use]
    pub fn router(mut self, router: HostRouterConfig) -> Self {
        self.router = router;
        self
    }

    /// Holds the server-sent event streams PHP grants, within `limits`, as
    /// [`HostRouterConfig::held_streams`] describes; a later
    /// [`router`](Self::router) call replaces the setting. A bundle's workers
    /// hold streams without registering `Ripht\Stream\Native\publish`;
    /// publish from Rust through [`RunningServer::streams`].
    #[must_use]
    pub fn held_streams(mut self, limits: HeldStreams) -> Self {
        self.router = self.router.held_streams(limits);
        self
    }

    /// Applies a transformation to the HTTP router before binding.
    ///
    /// Only the last transformation is used.
    #[must_use]
    pub fn router_transform(
        mut self,
        transform: impl FnOnce(axum::Router) -> axum::Router + Send + 'static,
    ) -> Self {
        self.router_transform = Some(Box::new(transform));
        self
    }

    /// Supplies an advanced worker's initialization record.
    ///
    /// The record replaces the standard [`ApplicationWorkerInit`], so the INI
    /// entries from the plan's configuration or [`php_ini`](Self::php_ini) do
    /// not reach these workers.
    #[must_use]
    pub fn worker<I>(self, init: I) -> ConfiguredServeBuilder<I>
    where
        I: Clone + Serialize + Send + Sync + 'static,
    {
        ConfiguredServeBuilder {
            builder: self,
            init,
        }
    }

    /// Selects the TCP address that will be bound before workers start.
    #[must_use]
    pub fn bind(self, address: SocketAddr) -> Self {
        self.listener(address)
    }

    /// Adopts the caller's bound standard or Tokio TCP listener.
    #[must_use]
    pub fn listener(mut self, listener: impl Into<ListenerSource>) -> Self {
        self.listener = Some(listener.into());
        self
    }

    /// Runs a transport handshake before the listener serves HTTP.
    #[must_use]
    pub fn acceptor(mut self, acceptor: impl Acceptor) -> Self {
        self.acceptor = Some(TransportAcceptor::new(acceptor));
        self
    }

    /// Closes a connection once a write, flush or shutdown on it stays
    /// pending for `timeout` with none completing, replacing the
    /// application plan's `[serve] write_timeout`; off unless set. See
    /// [`AppServer::write_timeout`] for what counts as a completed write and
    /// the HTTP/2 limit.
    #[must_use]
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    /// Replaces the worker-pool policy.
    #[must_use]
    pub fn pool(mut self, pool: PoolConfig) -> Self {
        self.pool = pool;
        self
    }

    /// Selects function traces before the listener accepts traffic.
    #[must_use]
    pub fn trace_selection(mut self, selection: TraceSelection) -> Self {
        self.trace_selection = Some(selection);
        self
    }

    /// Whether workers install the function-trace observer, on by default. With it
    /// off, workers run without per-call observer cost, and a trace selection —
    /// here or later through [`ServerControl::set_trace_selection`] — records
    /// nothing.
    #[must_use]
    pub fn function_tracing(mut self, enabled: bool) -> Self {
        self.function_tracing = enabled;
        self
    }

    /// Serves the routes that registered extensions mounted, runs their host
    /// calls, and requires the worker to link their native functions.
    ///
    /// The host capability adds routes, and the host call capability adds the
    /// handlers the workers' PHP calls. Native PHP functions register in the
    /// worker process; pass the same registrations to
    /// [`run_application_worker_with`]. Calling this again adds routes and host
    /// calls and adds to the native-function extensions the workers must link.
    ///
    /// The generic host validates the mounts when `start` runs, before it binds
    /// the listener or spawns a worker. `start` fails with
    /// [`ServeErrorKind::Extensions`], carrying the host's route-mount error as
    /// its source, when mounts overlap each other or the host status path, or
    /// when axum cannot nest a mounted router.
    ///
    /// Every worker must link exactly the extensions that declare
    /// [`Capability::PhpNative`](crate::extension::Capability::PhpNative) across
    /// all calls: the worker announces a fingerprint of them in its handshake,
    /// and the host compares it byte for byte. A worker with an extension
    /// missing or one more, or at another version, is stopped, and `start`
    /// fails with [`ServeErrorKind::Host`] whose source chain holds
    /// `RuntimeError::ExtensionMismatch`. An extension that declares only
    /// [`Capability::Host`](crate::extension::Capability::Host) is not
    /// compared, so the host may register routes the worker never links. Without
    /// a call to this method the host expects a worker with no extensions, which
    /// is what [`run_application_worker`] is.
    #[must_use]
    pub fn extensions(mut self, registered: &RegisteredExtensions) -> Self {
        self.mounts.extend(registered.host_mounts());
        self.host_calls
            .extend(crate::extension::host_call::host_calls(registered));
        self.linked_natives.extend(registered.linked_natives());

        self
    }

    /// Starts a server whose bundled worker uses Ripht's standard application
    /// bootstrap contract.
    ///
    /// # Errors
    ///
    /// Returns a typed application, runtime, resolver, worker-command, or host
    /// lifecycle failure.
    pub async fn start(self) -> Result<RunningServer, ServeError> {
        self.start_inner(None).await
    }

    /// Starts the server with a caller-controlled startup cancellation signal.
    ///
    /// If sending `true` interrupts startup, its workers are reaped before the
    /// interruption error is returned. A signal racing with successful startup
    /// can return a running server. The caller must shut it down.
    ///
    /// # Errors
    ///
    /// Returns the same failures as [`Self::start`] and
    /// [`ServeErrorKind::StartupInterrupted`] when cancelled.
    #[doc(hidden)]
    pub async fn start_with_cancellation(
        self,
        cancellation: tokio::sync::watch::Receiver<bool>,
    ) -> Result<RunningServer, ServeError> {
        self.start_inner(Some(cancellation)).await
    }

    async fn start_inner(
        self,
        cancellation: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RunningServer, ServeError> {
        let init = ApplicationWorkerInit::new(self.runtime.root(), self.php_ini.clone())?;
        self.worker(init).start_inner(cancellation).await
    }
}

/// The initialization payload the standard host sends and the standard worker
/// reads: the runtime generation the worker validates itself against, and the
/// INI entries its engine starts with.
///
/// [`ServeBuilder::start`] sends it inside the worker protocol's init frame, and
/// [`run_application_worker`], [`run_application_worker_with`], and
/// `run_application_worker_in` decode it before announcing readiness. A worker
/// that stands in for the standard one decodes this type, so a host that sends
/// anything else fails that worker's startup the same way.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ApplicationWorkerInit {
    runtime_root: String,
    php_ini: Vec<PhpIniEntry>,
}

impl ApplicationWorkerInit {
    fn new(runtime_root: &Path, php_ini: Vec<PhpIniEntry>) -> Result<Self, ServeError> {
        let runtime_root = runtime_root
            .to_str()
            .ok_or_else(ServeError::runtime_path_not_utf8)?
            .to_string();
        Ok(Self {
            runtime_root,
            php_ini,
        })
    }

    /// Returns the runtime generation root the worker loads its bundle from.
    #[must_use]
    pub fn runtime_root(&self) -> &Path {
        Path::new(&self.runtime_root)
    }
}

/// Runs the standard worker half of [`serve`].
///
/// Call this from `main` before argument parsing and before any thread is
/// spawned, when [`is_worker_process`] is true: it removes the worker markers
/// from the process environment, so a process a request spawns is not a worker.
/// Before announcing readiness to the host, the worker loads its runtime bundle
/// with [`PhpBuild::open_in_worker`], which checks the bundle's manifests and
/// layout but leaves the executable and archive digests to the host, and
/// checks that it runs the bundle's worker executable and PHP version.
///
/// # Errors
///
/// Returns [`ApplicationWorkerErrorKind::Environment`], with the markers left
/// in place, when another thread already runs; otherwise a typed SAPI
/// configuration or worker lifecycle failure.
pub fn run_application_worker() -> Result<(), ApplicationWorkerError> {
    run_application_worker_with(&RegisteredExtensions::default())
}

/// Runs the standard worker half of [`serve`] with registered extensions.
///
/// Native PHP functions from `extensions` are registered before the engine
/// starts, `extension_dir` defaults to the runtime bundle's
/// `lib/php/extensions`, and the worker announces a fingerprint of the extensions that declare
/// [`Capability::PhpNative`](crate::extension::Capability::PhpNative) in its
/// handshake. Build `extensions` with the same function the host binary uses, so
/// both processes agree on what is linked: a host that expects a different set
/// refuses this worker at startup. With no extension registered this behaves
/// exactly like [`run_application_worker`], including its contract to be called
/// before any thread is spawned.
///
/// # Errors
///
/// Returns a typed SAPI configuration or worker lifecycle failure. Engine
/// configuration and startup run inside the worker bootstrap, once the runtime
/// bundle is known. A configuration failure, a bundle root whose
/// `lib/php/extensions` path is not UTF-8 among them, is returned as
/// [`ApplicationWorkerErrorKind::Configure`] with its cause as the source; a
/// startup failure such as
/// [`SapiError::NativeFunctionCollision`](ripht_php_sapi::SapiError::NativeFunctionCollision)
/// is returned as [`ApplicationWorkerErrorKind::Worker`], with the SAPI error
/// in the source chain. Either way the host sees the worker exit before it is
/// ready.
pub fn run_application_worker_with(
    extensions: &RegisteredExtensions,
) -> Result<(), ApplicationWorkerError> {
    let settings = take_worker_markers()?;

    let worker = ripht_php_worker::PhpWorker::new(|init: ApplicationWorkerInit| {
        let bundle = PhpBuild::open_in_worker(init.runtime_root())?;
        PhpVersionMismatch::check(bundle.metadata().php_version())?;
        let current = std::env::current_exe()?.canonicalize()?;
        let expected = bundle
            .root()
            .join(bundle.metadata().artifacts().worker().as_str())
            .canonicalize()?;
        if current != expected {
            return Err(ApplicationWorkerBootstrapError::ExecutableMismatch {
                expected,
                actual: current,
            });
        }
        let metadata = bundle.metadata();
        let php_extensions = metadata
            .extensions()
            .iter()
            .map(|extension| extension.name().to_string())
            .collect();
        let runtime = ripht_php_worker::WorkerRuntimeIdentity::try_new(
            metadata.runtime_fingerprint(),
            metadata.php_version(),
            php_extensions,
        )?;
        configure_worker_engine(
            bundled_worker_config(bundle.root(), &settings, None, &init.php_ini)?,
            extensions,
        )
        .map_err(ApplicationWorkerBootstrapError::Configure)?;
        ripht_php_sapi::Engine::start()?;
        php_ini::check_known(&init.php_ini)?;

        Ok(ripht_php_worker::WorkerEngine::new(runtime))
    });
    worker
        .drain_on_signal(settings.app_server || settings.drain_on_signal)
        .extension_fingerprint(fingerprint::worker_fingerprint(extensions))
        .serve()
        .map_err(ApplicationWorkerError::worker)
}

/// Runs the standard worker half of [`serve`] inside an entered
/// [`EngineProcess`](crate::advanced::extension::EngineProcess).
///
/// Enter the process first in `main`, before [`is_worker_process`]: a child that
/// `ripht_process_run` spawns inherits this worker's environment, so it must be
/// dispatched by `EngineProcess::enter` before the worker branch is reached.
/// Spawn no thread between the two: this removes the worker markers from the
/// process environment, so a process a request spawns is not a worker.
///
/// The worker bootstrap starts the engine through
/// [`EngineProcess::start`](crate::advanced::extension::EngineProcess::start)
/// with the `embed` SAPI name and `extension_dir` defaulting to the runtime
/// bundle's `lib/php/extensions`, which registers the entered set's native
/// functions and ignores `SIGPIPE`. The handshake announces a fingerprint of the
/// entered set, so the host's [`ServeBuilder::extensions`] must name the same
/// set. After every request, before the host is told it is done, the runtime
/// floor's handles are closed, so a handle id one request opened is refused
/// `unknown_handle` in the next.
///
/// Set the fork boot and fingerprint secret on `process` before calling this.
///
/// # Errors
///
/// Returns [`ApplicationWorkerErrorKind::Environment`] when another thread
/// already runs as the worker markers leave the environment,
/// [`ApplicationWorkerErrorKind::Configure`] for a bundle root whose
/// `lib/php/extensions` path is not UTF-8, and
/// [`ApplicationWorkerErrorKind::Worker`] for every other failure: engine
/// startup runs inside the worker bootstrap, so a start failure such as
/// [`SapiError::NativeFunctionCollision`](ripht_php_sapi::SapiError::NativeFunctionCollision)
/// or an engine already started in this process is in the source chain, and the
/// host sees the worker exit before it is ready. A panic in the after-request
/// reset ends the worker with the same kind.
#[cfg(feature = "native-functions")]
pub fn run_application_worker_in(
    process: &crate::extension::floor::EngineProcess,
) -> Result<(), ApplicationWorkerError> {
    run_application_worker_in_with_php_binary(process, None)
}

/// Runs the application worker with an optional absolute path for PHP_BINARY.
///
/// # Errors
///
/// Returns the worker bootstrap failures from [`run_application_worker_in`].
#[cfg(feature = "native-functions")]
pub fn run_application_worker_in_with_php_binary(
    process: &crate::extension::floor::EngineProcess,
    php_binary: Option<&Path>,
) -> Result<(), ApplicationWorkerError> {
    let settings = take_worker_markers()?;
    let drain_on_signal = settings.app_server || settings.drain_on_signal;

    let worker = ripht_php_worker::PhpWorker::new(move |init: ApplicationWorkerInit| {
        let bundle = PhpBuild::open_in_worker(init.runtime_root())?;
        PhpVersionMismatch::check(bundle.metadata().php_version())?;
        let current = std::env::current_exe()?.canonicalize()?;
        let expected = bundle
            .root()
            .join(bundle.metadata().artifacts().worker().as_str())
            .canonicalize()?;
        if current != expected {
            return Err(ApplicationWorkerBootstrapError::ExecutableMismatch {
                expected,
                actual: current,
            });
        }
        let metadata = bundle.metadata();
        let php_extensions = metadata
            .extensions()
            .iter()
            .map(|extension| extension.name().to_string())
            .collect();
        let runtime = ripht_php_worker::WorkerRuntimeIdentity::try_new(
            metadata.runtime_fingerprint(),
            metadata.php_version(),
            php_extensions,
        )?;

        process.start(bundled_worker_config(
            bundle.root(),
            &settings,
            php_binary,
            &init.php_ini,
        )?)?;
        php_ini::check_known(&init.php_ini)?;

        Ok(ripht_php_worker::WorkerEngine::new(runtime))
    })
    .drain_on_signal(drain_on_signal)
    .extension_fingerprint(fingerprint::worker_fingerprint(process.registered()));
    // Windows has no capability runtime.
    #[cfg(unix)]
    let worker = worker.request_scope(process.capability_scopes());
    let worker = match process.floor() {
        Some(floor) => worker.after_request(floor.request_reset()),
        None => worker,
    };

    worker.serve().map_err(ApplicationWorkerError::worker)
}

/// The engine configuration a bundled worker starts with, its INI entries last.
fn bundled_worker_config(
    bundle_root: &Path,
    settings: &WorkerSettings,
    php_binary: Option<&Path>,
    php_ini: &[PhpIniEntry],
) -> Result<ripht_php_sapi::SapiConfig, ApplicationWorkerBootstrapError> {
    // Explicit: served requests rely on embed's stdio duplicates and `opcache.enable`; a changed default must not reach serving.
    let mut config = serving_sapi_config()
        .sapi_name("embed")
        .function_tracing(settings.function_tracing)
        .server_environment(settings.app_server)
        .ini_default("extension_dir", extension_dir(bundle_root)?);
    if let Some(php_binary) = php_binary {
        let path = php_binary.to_str().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "PHP executable path must be UTF-8",
            )
        })?;
        config = config.executable_location(path);
    }
    Ok(worker_closing_entries(
        php_ini::apply(config, php_ini),
        settings,
    ))
}

/// Marks a worker of [`DevelopmentServer`]; [`run_development_worker_in`]
/// removes it with the other worker markers.
const DEVELOPMENT_WORKER_ENV: &str = "RIPHT_DEVELOPMENT_WORKER";

/// What a [`DevelopmentServer`] worker starts its engine with.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DevelopmentWorkerInit {
    startup: crate::command::CommandStartup,
    php_binary: PathBuf,
}

/// php's development server (`php -S`) on the Ripht host: `ripht run -S`.
///
/// Requests resolve as php's server resolves them, with an optional router
/// first; each worker starts its engine from the `ripht run` options that
/// started the server and inherits the server's environment, and reports
/// `SERVER_SOFTWARE` as `PHP/<version> (Development Server)`. Each request is
/// logged on stderr in php's format.
#[derive(Clone, Debug)]
pub struct DevelopmentServer {
    address: SocketAddr,
    document_root: PathBuf,
    router: Option<PathBuf>,
    server_name: Option<String>,
    workers: NonZeroU32,
    linked_natives: LinkedNatives,
    init: DevelopmentWorkerInit,
}

impl DevelopmentServer {
    /// A server on `address` for `document_root`, one worker, no router.
    /// `startup` and `php_binary` configure each worker's engine as
    /// [`CommandStartup::sapi_config`](crate::command::CommandStartup::sapi_config)
    /// configures it.
    #[must_use]
    pub fn new(
        address: SocketAddr,
        document_root: impl Into<PathBuf>,
        startup: crate::command::CommandStartup,
        php_binary: impl Into<PathBuf>,
    ) -> Self {
        Self {
            address,
            document_root: document_root.into(),
            router: None,
            server_name: None,
            workers: NonZeroU32::MIN,
            linked_natives: LinkedNatives::new(),
            init: DevelopmentWorkerInit {
                startup: crate::command::CommandStartup {
                    trace: None,
                    ..startup
                },
                php_binary: php_binary.into(),
            },
        }
    }

    /// Runs `router` first for every request; an absolute path, or one
    /// relative to the document root.
    #[must_use]
    pub fn router(mut self, router: impl Into<PathBuf>) -> Self {
        self.router = Some(router.into());
        self
    }

    /// Expects workers that link `registered`'s native functions, as
    /// [`ServeBuilder::extensions`] does; the workers register them from the
    /// same set.
    #[must_use]
    pub fn extensions(mut self, registered: &RegisteredExtensions) -> Self {
        self.linked_natives.extend(registered.linked_natives());
        self
    }

    /// The local time as php's development server writes it in its log:
    /// `Tue Nov  3 08:23:01 2026`.
    #[must_use]
    pub fn log_time() -> String {
        ripht_host::php_log_time()
    }

    /// Names `host`, the `-S` host as given, as every request's
    /// `SERVER_NAME`; otherwise it comes from the request.
    #[must_use]
    pub fn server_name(mut self, host: impl Into<String>) -> Self {
        self.server_name = Some(host.into());
        self
    }

    /// Serves with `workers` PHP workers (`PHP_CLI_SERVER_WORKERS`).
    #[must_use]
    pub fn workers(mut self, workers: NonZeroU32) -> Self {
        self.workers = workers;
        self
    }

    /// Binds the listener and starts the workers.
    ///
    /// # Errors
    ///
    /// Returns a typed resolver, worker-command, or host lifecycle failure; a
    /// router that is not an existing file is a resolver failure.
    pub async fn start(self) -> Result<RunningServer, ServeError> {
        let mut resolver_config = ResolverConfig::default();
        resolver_config.public_root = PathBuf::from(".");
        resolver_config.mode = ripht_host::ServeMode::DevelopmentServer;
        // php -S follows links wherever they lead.
        resolver_config.symlinks = ripht_host::SymlinkPolicy::Allow;
        resolver_config.router = self.router;
        resolver_config.server_name = self.server_name;
        let resolver = ServeResolver::new(&self.document_root, &resolver_config)
            .map_err(ServeError::resolver)?;
        let pool = PoolConfig::builder(WorkerCount::Fixed(self.workers))
            .request_timeout(Duration::from_secs(24 * 60 * 60))
            .build()
            .map_err(|error| {
                ServeError::with_source(ServeErrorKind::Host, error.to_string(), error)
            })?;
        let executable = std::env::current_exe().map_err(|error| {
            ServeError::with_source(
                ServeErrorKind::Host,
                format!("resolving the worker executable: {error}"),
                error,
            )
        })?;
        let extension_fingerprint = fingerprint::render(&self.linked_natives);
        let mut commands = Vec::new();
        for _ in 0..self.workers.get() {
            let mut command = ripht_host::WorkerCommand::new(executable.clone())
                .map_err(ServeError::host_runtime)?;
            for (name, value) in std::env::vars_os() {
                command = command.env(name, value);
            }
            commands.push(
                command
                    .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN)
                    .env(DEVELOPMENT_WORKER_ENV, "1")
                    .function_tracing(false)
                    .extension_fingerprint(&extension_fingerprint),
            );
        }
        #[cfg(windows)]
        let commands = one_server(commands);

        ripht_host::ServerBuilder::new(
            self.address,
            pool,
            commands,
            self.init,
            resolver,
            DevelopmentPhpAdapter::default,
            HostRouterConfig::new(
                NonZeroUsize::new(DEFAULT_BODY_LIMIT).expect("default body limit is nonzero"),
            ),
        )
        .start()
        .await
        .map(RunningServer::new)
        .map_err(ServeError::host)
    }
}

/// The standard adapter, plus php's development-server log of each request's
/// messages (`error_log()` and logged errors) on stderr, as
/// `sapi_cli_server_log_message` writes them.
#[derive(Default)]
struct DevelopmentPhpAdapter;

impl RuntimeAdapter<DynamicRequest> for DevelopmentPhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let PhpResponseEvent::RequestDone { report, .. } = event {
            let time = ripht_host::php_log_time();
            let mut stderr = std::io::stderr().lock();
            for message in &report.messages {
                let _ = std::io::Write::write_fmt(
                    &mut stderr,
                    format_args!("[{time}] {}\n", message.message),
                );
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

/// Whether this process is a [`DevelopmentServer`] worker; check it after
/// [`is_worker_process`] and before [`run_application_worker_in`].
#[must_use]
pub fn is_development_worker() -> bool {
    is_worker_process() && std::env::var_os(DEVELOPMENT_WORKER_ENV).is_some()
}

/// Runs a [`DevelopmentServer`] worker inside an entered
/// [`EngineProcess`](crate::advanced::extension::EngineProcess), as
/// [`run_application_worker_in`] runs an application worker: the same
/// markers, registered extensions, capability scope and after-request reset,
/// with the engine configured from the server's `ripht run` options.
///
/// # Errors
///
/// As [`run_application_worker_in`].
#[cfg(feature = "native-functions")]
pub fn run_development_worker_in(
    process: &crate::extension::floor::EngineProcess,
) -> Result<(), ApplicationWorkerError> {
    let settings = take_worker_markers()?;
    crate::process_env::remove_while_single_threaded(&[DEVELOPMENT_WORKER_ENV])
        .map_err(ApplicationWorkerError::environment)?;

    let worker = ripht_php_worker::PhpWorker::new(move |init: DevelopmentWorkerInit| {
        // php -S keeps PHP's own defaults for these, below php.ini and `-d`.
        let mut base = ripht_php_sapi::SapiConfig::new();
        base.ini_entries.retain(|(key, _)| {
            !matches!(
                key.as_str(),
                "html_errors"
                    | "output_buffering"
                    | "implicit_flush"
                    | "display_errors"
                    | "log_errors"
            )
        });
        let config = init
            .startup
            .sapi_config_from(base, &init.php_binary)?
            .pretty_name("Built-in HTTP server")
            .phpinfo_as_text(false)
            .cli_functions(false)
            .server_software(format!(
                "PHP/{} (Development Server)",
                ripht_php_sapi::PHP_VERSION
            ))
            .function_tracing(settings.function_tracing);
        process.start(worker_closing_entries(config, &settings))?;
        let runtime = ripht_php_worker::WorkerRuntimeIdentity::try_new(
            "development-server",
            ripht_php_sapi::PHP_VERSION,
            Vec::new(),
        )?;

        Ok::<_, ApplicationWorkerBootstrapError>(ripht_php_worker::WorkerEngine::new(runtime))
    })
    // Windows hands Ctrl-C to every process on the console; the host decides.
    .drain_on_signal(cfg!(windows))
    .extension_fingerprint(fingerprint::worker_fingerprint(process.registered()));
    // Windows has no capability runtime.
    #[cfg(unix)]
    let worker = worker.request_scope(process.capability_scopes());
    let worker = match process.floor() {
        Some(floor) => worker.after_request(floor.request_reset()),
        None => worker,
    };

    worker.serve().map_err(ApplicationWorkerError::worker)
}

/// The entries every worker's engine configuration ends with, after php.ini,
/// `-d` and the app's own entries.
///
/// A Windows worker shares the host's console, so a script's
/// `sapi_windows_generate_ctrl_event` would Ctrl-C or Ctrl-Break the host too.
/// It joins whatever `disable_functions` already holds: PHP resolves
/// `${disable_functions}` to the value set before this entry. The worker's
/// `opcache.cache_id` is its server's and its roll's, from `opcache_cache_id`.
pub(crate) fn worker_closing_entries(
    config: ripht_php_sapi::SapiConfig,
    #[cfg_attr(not(windows), allow(unused_variables))] settings: &WorkerSettings,
) -> ripht_php_sapi::SapiConfig {
    #[cfg(windows)]
    let config = config
        .ini_entry(
            "disable_functions",
            r#"${disable_functions} ",sapi_windows_generate_ctrl_event""#,
        )
        .ini_entry("opcache.cache_id", &settings.opcache_cache_id);

    config
}

/// An `opcache.cache_id` for this executable within `server`, as of its
/// `roll`th roll.
///
/// Windows maps one OPcache segment per id, and a process whose executable
/// sits at another path dies attaching to another's: "Opcode handlers are
/// unusable due to ASLR". A segment lives until its last process ends, so the
/// workers a roll starts beside older ones need an id of their own.
#[cfg(windows)]
#[doc(hidden)]
pub fn opcache_cache_id(server: &str, roll: u64) -> std::io::Result<String> {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::hash::DefaultHasher::new();
    server.hash(&mut hasher);
    roll.hash(&mut hasher);
    std::env::current_exe()?.hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

/// Names one server to each of its workers, so the workers of one roll share
/// one OPcache and no other server's workers attach to it.
#[cfg(windows)]
fn one_server(commands: Vec<ripht_host::WorkerCommand>) -> Vec<ripht_host::WorkerCommand> {
    // It mirrors the operating system's one namespace of OPcache segment
    // names: the process id tells this process's servers from another's.
    static SERVERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let server = SERVERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let instance = format!("{}.{server}", std::process::id());
    commands
        .into_iter()
        .map(|command| command.env(SERVER_INSTANCE_ENV, &instance))
        .collect()
}

/// The engine settings a served app's workers start from: `display_errors` and
/// `log_errors` sit below php.ini, so the app's php.ini decides them, as it
/// does under PHP-FPM.
pub(crate) fn serving_sapi_config() -> ripht_php_sapi::SapiConfig {
    let mut config = ripht_php_sapi::SapiConfig::new();
    config
        .ini_entries
        .retain(|(key, _)| !matches!(key.as_str(), "display_errors" | "log_errors"));
    config
        .ini_default("display_errors", "1")
        .ini_default("log_errors", "1")
}

const APP_SERVER_WORKER_ENV: &str = "RIPHT_APP_SERVER_WORKER";
const DRAIN_WORKER_ON_SIGNAL_ENV: &str = "RIPHT_WORKER_DRAIN_ON_SIGNAL";
#[cfg(windows)]
const SERVER_INSTANCE_ENV: &str = "RIPHT_SERVER_INSTANCE";

pub(super) struct WorkerSettings {
    function_tracing: bool,
    app_server: bool,
    drain_on_signal: bool,
    #[cfg(windows)]
    opcache_cache_id: String,
}

fn take_worker_markers() -> Result<WorkerSettings, ApplicationWorkerError> {
    let settings = WorkerSettings {
        function_tracing: ripht_php_worker::trace_observer_requested(),
        app_server: std::env::var_os(APP_SERVER_WORKER_ENV).is_some_and(|value| value == "1"),
        drain_on_signal: std::env::var_os(DRAIN_WORKER_ON_SIGNAL_ENV)
            .is_some_and(|value| value == "1"),
        #[cfg(windows)]
        opcache_cache_id: opcache_cache_id(
            &std::env::var(SERVER_INSTANCE_ENV).unwrap_or_default(),
            std::env::var(ripht_php_worker::WORKER_ROLL_ENV)
                .ok()
                .and_then(|roll| roll.parse().ok())
                .unwrap_or_default(),
        )
        .map_err(ApplicationWorkerError::configure)?,
    };
    crate::process_env::remove_while_single_threaded(&[
        ripht_php_worker::WORKER_ENV,
        ripht_php_worker::WORKER_TRACE_ENV,
        APP_SERVER_WORKER_ENV,
        DRAIN_WORKER_ON_SIGNAL_ENV,
    ])
    .map_err(ApplicationWorkerError::environment)?;
    #[cfg(windows)]
    crate::process_env::remove_while_single_threaded(&[
        SERVER_INSTANCE_ENV,
        ripht_php_worker::WORKER_ROLL_ENV,
    ])
    .map_err(ApplicationWorkerError::environment)?;
    Ok(settings)
}

#[cfg(feature = "native-functions")]
fn configure_worker_engine(
    config: ripht_php_sapi::SapiConfig,
    extensions: &RegisteredExtensions,
) -> Result<(), ripht_php_sapi::SapiError> {
    let functions = extensions.native_functions();
    let owned = extensions.owned_native_functions();

    if functions.is_empty() && owned.is_empty() {
        return ripht_php_sapi::Engine::configure(config);
    }

    ripht_php_sapi::native::configure_owned(config, functions, owned.to_vec())
}

#[cfg(not(feature = "native-functions"))]
fn configure_worker_engine(
    config: ripht_php_sapi::SapiConfig,
    _extensions: &RegisteredExtensions,
) -> Result<(), ripht_php_sapi::SapiError> {
    ripht_php_sapi::Engine::configure(config)
}

/// Reports whether this process was launched as a Ripht worker.
#[must_use]
pub fn is_worker_process() -> bool {
    ripht_php_worker::is_worker_process()
}

/// A serve builder with an explicit worker initialization contract.
pub struct ConfiguredServeBuilder<I> {
    builder: ServeBuilder,
    init: I,
}

impl<I> ConfiguredServeBuilder<I>
where
    I: Clone + Serialize + Send + Sync + 'static,
{
    /// Binds the listener, starts workers, installs trace selection, and then
    /// begins accepting requests.
    ///
    /// # Errors
    ///
    /// Returns a typed application, runtime, resolver, worker-command, extension
    /// route, or host lifecycle failure. The delegated host transaction reaps
    /// every worker before returning a failure that follows worker startup;
    /// extension routes are validated before any worker starts.
    pub async fn start(self) -> Result<RunningServer, ServeError> {
        self.start_inner(None).await
    }

    async fn start_inner(
        self,
        cancellation: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RunningServer, ServeError> {
        let ServeBuilder {
            application,
            runtime,
            listener,
            acceptor,
            pool,
            resolver,
            router,
            router_transform,
            trace_selection,
            function_tracing,
            mounts,
            host_calls,
            linked_natives,
            php_ini: _,
            app_server,
            drain_workers_on_signal,
            write_timeout,
        } = self.builder;

        PhpVersionMismatch::check(runtime.metadata().php_version())
            .map_err(ServeError::php_version_mismatch)?;
        if let ServeApplication::Plan(plan) = &application {
            validate_runtime_identity(plan, &runtime)?;
        }
        let listener = required_listener(listener)?;
        let resolver_config = match (resolver, &application) {
            (Some(config), _) => config,
            (None, ServeApplication::Plan(plan)) => resolver_config(plan)?,
            (None, ServeApplication::Directory(_)) => ResolverConfig::default(),
        };
        let resolver = ServeResolver::new(application.root(), &resolver_config)
            .map_err(ServeError::resolver)?;
        let fingerprint = fingerprint::render(&linked_natives);
        let checking = std::time::Instant::now();
        let mut commands = worker_commands(
            &application,
            &runtime,
            &pool,
            &fingerprint,
            function_tracing,
        )?;
        tracing::info!(
            target: "ripht::worker",
            event = "worker.commands_checked",
            workers = commands.len(),
            duration_ms = u64::try_from(checking.elapsed().as_millis()).unwrap_or(u64::MAX),
            "checked the PHP build for {} worker(s)",
            commands.len()
        );

        if app_server {
            commands = commands
                .into_iter()
                .map(|command| command.env(APP_SERVER_WORKER_ENV, "1"))
                .collect();
        }
        if drain_workers_on_signal {
            commands = commands
                .into_iter()
                .map(|command| command.env(DRAIN_WORKER_ON_SIGNAL_ENV, "1"))
                .collect();
        }
        #[cfg(windows)]
        let commands = one_server(commands);
        let mut server = ripht_host::ServerBuilder::unbound(
            pool,
            commands,
            self.init,
            resolver,
            StandardPhpAdapter::default,
            router,
        )
        .listener(listener);
        if let Some(selection) = trace_selection {
            server = server.trace_selection(selection);
        }

        for mount in mounts {
            server = server.mount(mount);
        }
        server = server.host_calls(host_calls);
        if let Some(transform) = router_transform {
            server = server.router_transform(transform);
        }

        if let Some(acceptor) = acceptor {
            server = server.acceptor(acceptor);
        }
        if let Some(timeout) = write_timeout {
            server = server.write_timeout(timeout);
        }

        match cancellation {
            Some(cancellation) => server.start_with_cancellation(cancellation).await,
            None => server.start().await,
        }
        .map(RunningServer::new)
        .map_err(ServeError::bundled_host)
    }
}

/// A running server started through the stable application facade.
pub struct RunningServer {
    inner: ripht_host::RunningServer,
}

impl RunningServer {
    fn new(inner: ripht_host::RunningServer) -> Self {
        Self { inner }
    }

    /// Returns the address selected by the bound listener.
    #[must_use]
    pub fn local_address(&self) -> SocketAddr {
        self.inner.local_address()
    }

    /// Returns observation and lifecycle authority without request payloads.
    #[must_use]
    pub fn control(&self) -> ServerControl {
        ServerControl {
            inner: self.inner.control(),
        }
    }

    /// Returns the hub that publishes to this server's held streams.
    ///
    /// Clones share the hub and may publish from any task. Until the server
    /// holds streams (`held_streams` on the builder that started it), every
    /// publish returns `0`.
    #[must_use]
    pub fn streams(&self) -> crate::StreamHub {
        self.inner.streams()
    }

    /// Takes the subscriber that observed worker startup facts.
    pub fn take_startup_facts(&mut self) -> Option<crate::host::FactSubscriber> {
        self.inner.take_startup_facts()
    }

    /// Stops acceptance and waits for listener and worker cleanup.
    ///
    /// # Errors
    ///
    /// Returns the same stable failure family used by startup.
    pub async fn shutdown(
        self,
        request: crate::ShutdownRequest,
    ) -> Result<crate::ShutdownOutcome, ServeError> {
        self.inner.shutdown(request).await.map_err(ServeError::host)
    }

    /// Waits for shutdown requested through any control handle.
    ///
    /// # Errors
    ///
    /// Returns the same stable failure family used by startup.
    pub async fn wait(self) -> Result<crate::ShutdownOutcome, ServeError> {
        self.inner.wait().await.map_err(ServeError::host)
    }
}

/// Cloneable stable observation and shutdown authority.
#[derive(Clone)]
pub struct ServerControl {
    inner: ripht_host::ServerControl,
}

impl ServerControl {
    /// Subscribes to facts published after this call.
    #[must_use]
    pub fn subscribe_facts(&self) -> crate::host::FactSubscriber {
        self.inner.subscribe_facts()
    }

    /// Returns the latest complete immutable snapshot.
    ///
    /// # Errors
    ///
    /// Returns a typed reason when no complete snapshot is available.
    pub fn snapshot(
        &self,
    ) -> Result<Arc<crate::host::HostSnapshot>, crate::host::HostSnapshotUnavailable> {
        self.inner.snapshot()
    }

    /// Reports whether the latest snapshot is newer than `cursor`.
    ///
    /// # Errors
    ///
    /// Returns a typed unavailable, stale, or foreign-cursor reason.
    pub fn snapshot_after(
        &self,
        cursor: &crate::host::HostSnapshotCursor,
    ) -> Result<crate::host::HostSnapshotChange, crate::host::HostSnapshotUnavailable> {
        self.inner.snapshot_after(cursor)
    }

    /// Replaces every PHP worker with a new generation while the listener
    /// keeps accepting, and returns once every worker is replaced.
    ///
    /// A busy worker finishes its request first. Forked workers fork from a
    /// new template process, which starts PHP again and reads `PHPRC`, the
    /// php.ini scan directory and preload afresh with an empty OPcache. INI
    /// entries from `App::php_ini` and `[php.ini]` stay as the server started
    /// with them, and so does the worker executable.
    ///
    /// # Errors
    ///
    /// Returns [`crate::RollError`] when the server is shutting down or a
    /// replacement fails to start; the remaining workers keep serving.
    pub async fn roll_workers(
        &self,
        request: crate::RollRequest,
    ) -> Result<crate::RollOutcome, crate::RollError> {
        self.inner.roll_workers(request).await
    }

    /// Applies a trace selection to every worker's next request.
    ///
    /// # Errors
    ///
    /// Returns the stable serve error when delivery or validation fails.
    pub async fn set_trace_selection(&self, selection: TraceSelection) -> Result<u64, ServeError> {
        self.inner
            .set_trace_selection(selection)
            .await
            .map_err(ServeError::host_runtime)
    }

    /// Stops acceptance and begins or tightens shutdown.
    ///
    /// # Errors
    ///
    /// Returns the stable serve error when the supervisor refuses the request.
    pub async fn request_shutdown(
        &self,
        request: crate::ShutdownRequest,
    ) -> Result<crate::host::ControlSnapshot, ServeError> {
        self.inner
            .request_shutdown(request)
            .await
            .map_err(ServeError::host_runtime)
    }

    /// Waits until all exact child processes are reaped.
    ///
    /// # Errors
    ///
    /// Returns the stable serve error when cleanup fails.
    pub async fn wait_stopped(&self) -> Result<crate::ShutdownOutcome, ServeError> {
        self.inner
            .wait_stopped()
            .await
            .map_err(ServeError::host_runtime)
    }

    /// Stops acceptance, requests shutdown, and waits for exact worker cleanup.
    ///
    /// # Errors
    ///
    /// Returns the stable serve error when shutdown or cleanup fails.
    pub async fn shutdown(
        &self,
        request: crate::ShutdownRequest,
    ) -> Result<crate::ShutdownOutcome, ServeError> {
        self.inner
            .shutdown(request)
            .await
            .map_err(ServeError::host_runtime)
    }
}

#[derive(Default)]
struct StandardPhpAdapter;

impl RuntimeAdapter<DynamicRequest> for StandardPhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, _event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

fn resolver_config(application: &ApplicationPlan) -> Result<ResolverConfig, ServeError> {
    project_resolver_config(
        application.config(),
        application.descriptor().entrypoints().web(),
    )
}

fn project_resolver_config(
    config: Option<&RiphtConfig>,
    web: Option<&WebEntrypoint>,
) -> Result<ResolverConfig, ServeError> {
    let (public_root, entry) = match config {
        Some(config) => (
            config.public_root().to_path_buf(),
            config.front_controller().to_path_buf(),
        ),
        None => {
            let web =
                web.ok_or_else(|| ServeError::application(PlanError::MissingWebEntrypoint))?;
            (
                web.public_root().declared().to_path_buf(),
                web.front_controller().declared().to_path_buf(),
            )
        }
    };
    let entry_name = entry
        .strip_prefix(&public_root)
        .unwrap_or(&entry)
        .to_string_lossy()
        .replace('\\', "/");

    let mut config = ResolverConfig::default();
    config.public_root = public_root;
    config.entry = entry;
    config.index = vec![entry_name, "index.html".to_string()];

    Ok(config)
}

/// A runtime bundle recording a PHP release other than the one this binary
/// links. Releases compare as whole `PHP_VERSION` strings, so `8.6.0RC6` is
/// not `8.6.0`.
#[derive(Debug)]
struct PhpVersionMismatch {
    bundle: String,
}

impl PhpVersionMismatch {
    fn check(bundle: &str) -> Result<(), Self> {
        if bundle == ripht_php_sapi::PHP_VERSION {
            return Ok(());
        }

        Err(Self {
            bundle: bundle.to_string(),
        })
    }
}

impl fmt::Display for PhpVersionMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "runtime bundle records PHP {}, but this binary links PHP {}",
            self.bundle,
            ripht_php_sapi::PHP_VERSION
        )
    }
}

impl Error for PhpVersionMismatch {}

fn validate_runtime_identity(
    application: &ApplicationPlan,
    runtime: &PhpBuild,
) -> Result<(), ServeError> {
    let expected = application.runtime();
    let actual = runtime.metadata();
    validate_runtime_identity_values(
        expected.php_version(),
        expected.fingerprint(),
        actual.php_version(),
        actual.runtime_fingerprint(),
    )
}

fn validate_runtime_identity_values(
    expected_version: &str,
    expected_fingerprint: &str,
    actual_version: &str,
    actual_fingerprint: &str,
) -> Result<(), ServeError> {
    if expected_version != actual_version {
        return Err(ServeError::runtime_identity_mismatch(
            "PHP version",
            expected_version,
            actual_version,
        ));
    }
    if !expected_fingerprint.eq_ignore_ascii_case(actual_fingerprint) {
        return Err(ServeError::runtime_identity_mismatch(
            "runtime fingerprint",
            expected_fingerprint,
            actual_fingerprint,
        ));
    }

    Ok(())
}

fn worker_commands(
    application: &ServeApplication,
    runtime: &PhpBuild,
    pool: &PoolConfig,
    extension_fingerprint: &str,
    function_tracing: bool,
) -> Result<Vec<ripht_host::WorkerCommand>, ServeError> {
    worker_commands_with(
        application,
        pool,
        extension_fingerprint,
        function_tracing,
        || {
            runtime
                .worker_command(application.root())
                .map_err(ServeError::runtime_bundle)
        },
    )
}

fn worker_commands_with(
    application: &ServeApplication,
    pool: &PoolConfig,
    extension_fingerprint: &str,
    function_tracing: bool,
    command: impl FnOnce() -> Result<ripht_host::WorkerCommand, ServeError>,
) -> Result<Vec<ripht_host::WorkerCommand>, ServeError> {
    let command_count = worker_count(pool.workers())?;
    let mut command = command()?;
    if let ServeApplication::Plan(plan) = application {
        for entry in plan.env_vars().entries() {
            if entry.key().as_os_str() != DRAIN_WORKER_ON_SIGNAL_ENV {
                command = command.env(entry.key().as_os_str(), entry.value().as_os_str());
            }
        }
    }
    let command = command
        .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN)
        .function_tracing(function_tracing)
        .extension_fingerprint(extension_fingerprint);

    Ok(std::iter::repeat_n(command, command_count).collect())
}

fn observed_protocol_failure(error: &ripht_host::ServeError) -> bool {
    match error {
        ripht_host::ServeError::Runtime(error) => runtime_startup_failure(error),
        ripht_host::ServeError::Cleanup { operation, .. } => observed_protocol_failure(operation),
        _ => false,
    }
}

fn runtime_startup_failure(error: &RuntimeError) -> bool {
    match error {
        RuntimeError::Protocol(_) | RuntimeError::StartupTimeout | RuntimeError::UnexpectedEof => {
            true
        }
        // A worker that exits before its init frame breaks the pipe instead of
        // closing it, depending on which side moves first.
        RuntimeError::Io(error) => matches!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe
        ),
        RuntimeError::StartupCleanup { startup, .. } => runtime_startup_failure(startup),
        RuntimeError::Cleanup { operation, .. } => runtime_startup_failure(operation),
        _ => false,
    }
}

fn required_listener<T>(listener: Option<T>) -> Result<T, ServeError> {
    listener.ok_or_else(ServeError::missing_bind_address)
}

fn worker_count(policy: WorkerCount) -> Result<usize, ServeError> {
    match policy {
        WorkerCount::Fixed(count) => Ok(count.get() as usize),
        WorkerCount::Auto => std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .map_err(ServeError::available_parallelism),
    }
}

/// Failure to validate the application wrapper or start the delegated host.
#[derive(Debug)]
pub struct ServeError {
    kind: ServeErrorKind,
    message: String,
    source: Option<Box<dyn Error + Send + Sync>>,
}

impl ServeError {
    fn without_source(kind: ServeErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            source: None,
        }
    }

    fn with_source(
        kind: ServeErrorKind,
        message: impl Into<String>,
        source: impl Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            source: Some(Box::new(source)),
        }
    }

    fn missing_bind_address() -> Self {
        Self::without_source(
            ServeErrorKind::MissingBindAddress,
            "a listener address is required",
        )
    }

    fn application(error: PlanError) -> Self {
        Self::with_source(
            ServeErrorKind::Application,
            format!("invalid application plan: {error}"),
            error,
        )
    }

    fn runtime_identity_mismatch(field: &'static str, expected: &str, actual: &str) -> Self {
        Self::without_source(
            ServeErrorKind::RuntimeIdentityMismatch,
            format!("application {field} {expected} does not match runtime bundle {actual}"),
        )
    }

    fn php_version_mismatch(error: PhpVersionMismatch) -> Self {
        Self::with_source(ServeErrorKind::PhpVersionMismatch, error.to_string(), error)
    }

    fn runtime_path_not_utf8() -> Self {
        Self::without_source(
            ServeErrorKind::RuntimePathNotUtf8,
            "runtime generation path is not valid UTF-8",
        )
    }

    fn resolver(error: ripht_host::ResolverBuildError) -> Self {
        Self::with_source(
            ServeErrorKind::Resolver,
            format!("building the application resolver: {error}"),
            error,
        )
    }

    fn runtime_bundle(error: ripht_host::PhpBuildError) -> Self {
        Self::with_source(
            ServeErrorKind::PhpBuild,
            format!("preparing the runtime bundle worker: {error}"),
            error,
        )
    }

    fn available_parallelism(error: std::io::Error) -> Self {
        Self::with_source(
            ServeErrorKind::AvailableParallelism,
            format!("reading available parallelism: {error}"),
            error,
        )
    }

    /// An application's extension builder refused to build.
    pub(crate) fn extension_build(error: crate::extension::ExtensionError) -> Self {
        Self::with_source(
            ServeErrorKind::Extensions,
            format!("building the application's extensions: {error}"),
            error,
        )
    }

    /// `App::extensions` on a bundled worker source.
    pub(crate) fn extensions_need_linked_workers() -> Self {
        Self::without_source(
            ServeErrorKind::Extensions,
            "App::extensions needs linked workers; serve the app with its own binary as the worker",
        )
    }

    fn host(error: ripht_host::ServeError) -> Self {
        let kind = match error {
            ripht_host::ServeError::RouteMount(_) => ServeErrorKind::Extensions,
            ripht_host::ServeError::Runtime(RuntimeError::StartupInterrupted) => {
                ServeErrorKind::StartupInterrupted
            }
            ripht_host::ServeError::Cleanup { .. }
            | ripht_host::ServeError::Runtime(
                RuntimeError::StartupCleanup { .. } | RuntimeError::Cleanup { .. },
            ) => ServeErrorKind::WorkerCleanup,
            _ => ServeErrorKind::Host,
        };

        Self::with_source(kind, error.to_string(), error)
    }

    /// [`host`](Self::host) for a bundle's workers: one that ends before its
    /// handshake may be a worker made by an earlier Ripht.
    fn bundled_host(error: ripht_host::ServeError) -> Self {
        if let ripht_host::ServeError::Runtime(RuntimeError::WorkerStartupFailed(_)) = &error {
            return Self::with_source(ServeErrorKind::WorkerNotReady, error.to_string(), error);
        }
        let ended_early = observed_protocol_failure(&error);
        let serve = Self::host(error);
        if serve.kind != ServeErrorKind::Host || !ended_early {
            return serve;
        }
        Self {
            kind: ServeErrorKind::WorkerNotReady,
            message: format!(
                "{}: the PHP worker ended before its handshake. A runtime bundle made by an earlier Ripht has a worker that cannot read this Ripht's init frame; replace or rebuild the bundle with this Ripht",
                serve.message
            ),
            source: serve.source,
        }
    }

    fn host_runtime(error: RuntimeError) -> Self {
        Self::with_source(
            ServeErrorKind::Host,
            format!("PHP host runtime failed: {error}"),
            error,
        )
    }

    fn io(error: std::io::Error) -> Self {
        Self::with_source(ServeErrorKind::Host, error.to_string(), error)
    }

    /// Returns the stable failure category.
    #[must_use]
    pub fn kind(&self) -> ServeErrorKind {
        self.kind
    }
}

/// Stable category for an application-serving failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ServeErrorKind {
    /// The builder has no listener address.
    MissingBindAddress,
    /// The listener address is not a numeric IP address and port.
    Address,
    /// A worker failed before announcing readiness.
    WorkerNotReady,
    /// Startup was cancelled and the workers were reaped.
    StartupInterrupted,
    /// Worker mode was entered without dispatching the worker.
    WorkerDispatch,
    /// One or more requests could not finish during shutdown.
    RequestsAbandoned,
    /// Blocking server startup was called inside Tokio.
    NestedRuntime,
    /// Worker pool settings are invalid.
    Pool,
    /// The application plan has no required serving input.
    Application,
    /// The selected runtime bundle does not match the application plan.
    RuntimeIdentityMismatch,
    /// The runtime bundle records a PHP release other than the one this binary
    /// links, compared as the whole `PHP_VERSION` string. `start` refuses the
    /// bundle before any worker starts, and the standard worker refuses it
    /// before announcing readiness; the message names both releases.
    PhpVersionMismatch,
    /// The runtime generation path cannot cross the worker protocol.
    RuntimePathNotUtf8,
    /// The application resolver could not be built.
    Resolver,
    /// The validated runtime bundle could not produce a worker command.
    PhpBuild,
    /// Available parallelism could not be read for an automatic pool.
    AvailableParallelism,
    /// A host operation failed and its worker cleanup also failed.
    WorkerCleanup,
    /// The generic host startup or lifecycle transaction failed.
    Host,
    /// The application's extensions were refused: the `App::extensions`
    /// builder returned an error, registered routes overlap each other or the
    /// host status path, axum cannot nest a mounted router, or the app's
    /// extensions were given a bundled worker source.
    Extensions,
    /// A path given to `AppServer::reload_on_change` could not be watched.
    Watch,
}

impl ServeErrorKind {
    /// Returns whether the runtime bundle could not produce a worker command;
    /// every other kind fails validating the application or starting the host.
    #[must_use]
    pub fn is_worker_command_failure(self) -> bool {
        match self {
            Self::PhpBuild | Self::RuntimePathNotUtf8 => true,
            Self::MissingBindAddress
            | Self::Address
            | Self::WorkerNotReady
            | Self::StartupInterrupted
            | Self::WorkerDispatch
            | Self::RequestsAbandoned
            | Self::NestedRuntime
            | Self::Pool
            | Self::Application
            | Self::RuntimeIdentityMismatch
            | Self::PhpVersionMismatch
            | Self::Resolver
            | Self::AvailableParallelism
            | Self::WorkerCleanup
            | Self::Host
            | Self::Extensions
            | Self::Watch => false,
        }
    }
}

impl fmt::Display for ServeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ServeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|source| source as &dyn Error)
    }
}

/// Failure to configure or run the standard application worker.
#[derive(Debug)]
pub struct ApplicationWorkerError {
    kind: ApplicationWorkerErrorKind,
    source: Box<dyn Error + Send + Sync>,
}

impl ApplicationWorkerError {
    /// A configuration failure in the bootstrap is reported as
    /// [`ApplicationWorkerErrorKind::Configure`], its cause the direct source.
    fn worker(error: ripht_php_worker::WorkerError) -> Self {
        let error = match error {
            ripht_php_worker::WorkerError::Bootstrap(source) => {
                match source.downcast::<ApplicationWorkerBootstrapError>() {
                    Ok(bootstrap) => match *bootstrap {
                        ApplicationWorkerBootstrapError::Configure(error) => {
                            return Self::configure(error);
                        }
                        ApplicationWorkerBootstrapError::EngineConfig(error) => {
                            return Self::configure(error);
                        }
                        bootstrap => ripht_php_worker::WorkerError::Bootstrap(Box::new(bootstrap)),
                    },
                    Err(source) => ripht_php_worker::WorkerError::Bootstrap(source),
                }
            }
            error => error,
        };

        Self {
            kind: ApplicationWorkerErrorKind::Worker,
            source: Box::new(error),
        }
    }

    fn configure(error: impl Error + Send + Sync + 'static) -> Self {
        Self {
            kind: ApplicationWorkerErrorKind::Configure,
            source: Box::new(error),
        }
    }

    fn environment(error: crate::process_env::OtherThreads) -> Self {
        Self {
            kind: ApplicationWorkerErrorKind::Environment,
            source: Box::new(error),
        }
    }

    /// Returns the stable worker failure category.
    #[must_use]
    pub fn kind(&self) -> ApplicationWorkerErrorKind {
        self.kind
    }
}

/// Stable category for a standard application-worker failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ApplicationWorkerErrorKind {
    /// The embedded PHP engine could not be configured.
    Configure,
    /// The worker handshake, bootstrap, request loop, or response failed.
    Worker,
    /// The worker markers could not leave the process environment: another
    /// thread was running, so the worker was not started before any thread.
    Environment,
}

impl fmt::Display for ApplicationWorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            ApplicationWorkerErrorKind::Configure => {
                write!(formatter, "configuring the PHP worker: {}", self.source)
            }
            ApplicationWorkerErrorKind::Worker => {
                write!(formatter, "running the PHP worker: {}", self.source)
            }
            ApplicationWorkerErrorKind::Environment => {
                write!(formatter, "starting the PHP worker: {}", self.source)
            }
        }
    }
}

impl Error for ApplicationWorkerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[derive(Debug)]
enum ApplicationWorkerBootstrapError {
    PhpBuild(PhpBuildError),
    PhpVersion(PhpVersionMismatch),
    Io(std::io::Error),
    WorkerEnvironment(crate::process_env::OtherThreads),
    RuntimeIdentity(ripht_php_worker::WorkerRuntimeIdentityError),
    Configure(ripht_php_sapi::SapiError),
    #[cfg(feature = "native-functions")]
    TypedRegistration(crate::PhpFunctionError),
    EngineStartup(ripht_php_sapi::SapiError),
    EngineConfig(crate::command::CommandConfigError),
    PhpIni(crate::app::AppRequestError),
    #[cfg(feature = "native-functions")]
    EngineProcess(crate::extension::floor::EngineProcessError),
    ExecutableMismatch {
        expected: std::path::PathBuf,
        actual: std::path::PathBuf,
    },
}

impl fmt::Display for ApplicationWorkerBootstrapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PhpBuild(error) => {
                write!(formatter, "validating the runtime bundle: {error}")
            }
            Self::PhpVersion(error) => error.fmt(formatter),
            Self::Io(error) => error.fmt(formatter),
            Self::WorkerEnvironment(_) => formatter.write_str("setting the PHP worker environment"),
            Self::RuntimeIdentity(error) => {
                write!(formatter, "validating runtime identity: {error}")
            }
            Self::Configure(error) => write!(formatter, "configuring the PHP engine: {error}"),
            #[cfg(feature = "native-functions")]
            Self::TypedRegistration(error) => error.fmt(formatter),
            Self::EngineStartup(error) => write!(formatter, "starting the PHP engine: {error}"),
            Self::EngineConfig(error) => write!(formatter, "configuring the PHP engine: {error}"),
            Self::PhpIni(error) => error.fmt(formatter),
            #[cfg(feature = "native-functions")]
            Self::EngineProcess(error) => write!(formatter, "starting the engine process: {error}"),
            Self::ExecutableMismatch { expected, actual } => write!(
                formatter,
                "worker executable {} does not match runtime artifact {}",
                actual.display(),
                expected.display()
            ),
        }
    }
}

impl Error for ApplicationWorkerBootstrapError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PhpBuild(error) => Some(error),
            Self::PhpVersion(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::WorkerEnvironment(error) => Some(error),
            Self::RuntimeIdentity(error) => Some(error),
            Self::Configure(error) => Some(error),
            #[cfg(feature = "native-functions")]
            Self::TypedRegistration(error) => Some(error),
            Self::EngineStartup(error) => Some(error),
            Self::EngineConfig(error) => Some(error),
            Self::PhpIni(error) => Some(error),
            #[cfg(feature = "native-functions")]
            Self::EngineProcess(error) => Some(error),
            Self::ExecutableMismatch { .. } => None,
        }
    }
}

impl From<crate::app::AppRequestError> for ApplicationWorkerBootstrapError {
    fn from(error: crate::app::AppRequestError) -> Self {
        Self::PhpIni(error)
    }
}

impl From<PhpBuildError> for ApplicationWorkerBootstrapError {
    fn from(error: PhpBuildError) -> Self {
        Self::PhpBuild(error)
    }
}

impl From<PhpVersionMismatch> for ApplicationWorkerBootstrapError {
    fn from(error: PhpVersionMismatch) -> Self {
        Self::PhpVersion(error)
    }
}

impl From<std::io::Error> for ApplicationWorkerBootstrapError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ripht_php_worker::WorkerRuntimeIdentityError> for ApplicationWorkerBootstrapError {
    fn from(error: ripht_php_worker::WorkerRuntimeIdentityError) -> Self {
        Self::RuntimeIdentity(error)
    }
}

impl From<crate::command::CommandConfigError> for ApplicationWorkerBootstrapError {
    fn from(error: crate::command::CommandConfigError) -> Self {
        Self::EngineConfig(error)
    }
}

impl From<ripht_php_sapi::SapiError> for ApplicationWorkerBootstrapError {
    fn from(error: ripht_php_sapi::SapiError) -> Self {
        Self::EngineStartup(error)
    }
}

/// An engine that would not start reads exactly as it does from
/// [`run_application_worker_with`]; the other process failures keep their own
/// variant.
#[cfg(feature = "native-functions")]
impl From<crate::extension::floor::EngineProcessError> for ApplicationWorkerBootstrapError {
    fn from(error: crate::extension::floor::EngineProcessError) -> Self {
        match error {
            crate::extension::floor::EngineProcessError::Engine(error) => {
                Self::EngineStartup(error)
            }
            error => Self::EngineProcess(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::path::Path;

    use ripht_app::{App, RuntimeIdentity};

    use super::*;

    #[test]
    fn the_development_log_time_is_php_s_ctime_stamp() {
        let time = DevelopmentServer::log_time();
        let shape: String = time
            .chars()
            .map(|c| match c {
                'A'..='Z' => 'A',
                'a'..='z' => 'a',
                '0'..='9' => '0',
                other => other,
            })
            .collect();
        // `ctime` pads a one-digit day with a space.
        assert!(
            ["Aaa Aaa 00 00:00:00 0000", "Aaa Aaa  0 00:00:00 0000"].contains(&shape.as_str()),
            "{time:?}"
        );
    }

    #[test]
    fn an_engine_configuration_failure_names_its_cause() {
        let error = ApplicationWorkerBootstrapError::EngineConfig(
            crate::command::CommandConfigError::EmptyIniKey,
        );
        assert_eq!(
            error.to_string(),
            format!(
                "configuring the PHP engine: {}",
                crate::command::CommandConfigError::EmptyIniKey
            )
        );
        assert!(Error::source(&error).is_some());
    }

    #[test]
    fn a_bootstrap_failure_keeps_its_configure_or_startup_kind() {
        let worker = |error| {
            ApplicationWorkerError::worker(ripht_php_worker::WorkerError::Bootstrap(Box::new(
                error,
            )))
        };
        let sapi = worker(ApplicationWorkerBootstrapError::Configure(
            ripht_php_sapi::SapiError::AlreadyConfigured,
        ));
        let command = worker(ApplicationWorkerBootstrapError::EngineConfig(
            crate::command::CommandConfigError::NonUtf8ExtensionDir,
        ));
        let startup = worker(ApplicationWorkerBootstrapError::EngineStartup(
            ripht_php_sapi::SapiError::AlreadyConfigured,
        ));

        assert_eq!(sapi.kind(), ApplicationWorkerErrorKind::Configure);
        assert_eq!(
            sapi.to_string(),
            format!(
                "configuring the PHP worker: {}",
                ripht_php_sapi::SapiError::AlreadyConfigured
            )
        );
        assert!(
            Error::source(&sapi).is_some_and(|source| source.is::<ripht_php_sapi::SapiError>())
        );
        assert_eq!(command.kind(), ApplicationWorkerErrorKind::Configure);
        assert_eq!(
            command.to_string(),
            "configuring the PHP worker: PHP extension directory path is not UTF-8"
        );
        assert!(
            Error::source(&command)
                .is_some_and(|source| source.is::<crate::command::CommandConfigError>())
        );
        assert_eq!(startup.kind(), ApplicationWorkerErrorKind::Worker);
        assert!(startup.to_string().contains("starting the PHP engine"));
    }

    fn application_plan() -> ApplicationPlan {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project");
        let app = App::discover(fixture).expect("application fixture");
        let env_vars = crate::EnvVars::builder().values(
            "test",
            [
                ("APP_ENV", "test"),
                (ripht_php_worker::WORKER_ENV, "untrusted-override"),
            ],
        );
        let runtime = RuntimeIdentity::new(
            "8.5.0",
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )
        .expect("runtime identity");

        app.into_plan(env_vars.build().expect("env vars"), runtime)
    }

    #[test]
    fn missing_bind_address_is_typed() {
        assert!(matches!(
            required_listener::<SocketAddr>(None).map_err(|error| error.kind()),
            Err(ServeErrorKind::MissingBindAddress)
        ));
        let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        assert_eq!(required_listener(Some(address)).unwrap(), address);
    }

    #[test]
    fn only_runtime_bundle_kinds_are_worker_command_failures() {
        let kinds = [
            (ServeErrorKind::MissingBindAddress, false),
            (ServeErrorKind::Application, false),
            (ServeErrorKind::RuntimeIdentityMismatch, false),
            (ServeErrorKind::PhpVersionMismatch, false),
            (ServeErrorKind::RuntimePathNotUtf8, true),
            (ServeErrorKind::Resolver, false),
            (ServeErrorKind::PhpBuild, true),
            (ServeErrorKind::AvailableParallelism, false),
            (ServeErrorKind::Host, false),
            (ServeErrorKind::Extensions, false),
        ];

        for (kind, expected) in kinds {
            assert_eq!(kind.is_worker_command_failure(), expected, "{kind:?}");
        }
    }

    /// The refusal comes from a real `ServerBuilder::start`: `RouteMountError`
    /// variants are `#[non_exhaustive]`, so no code outside `ripht-host` builds
    /// one, and overlapping mounts are refused before the listener binds and
    /// before any worker starts.
    #[tokio::test]
    async fn a_host_route_mount_refusal_is_an_extensions_error_with_its_source() {
        let application = application_plan();
        let resolver = ServeResolver::new(
            application.root(),
            &resolver_config(&application).expect("derived resolver"),
        )
        .expect("resolver");
        let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .build()
            .expect("pool policy");
        let executable = std::env::current_exe().expect("test executable");
        let commands = worker_commands_with(
            &ServeApplication::Plan(Box::new(application)),
            &pool,
            "",
            true,
            || ripht_host::WorkerCommand::new(executable.clone()).map_err(ServeError::host_runtime),
        )
        .expect("derived commands");
        let mount = |prefix: &str| {
            RouteMount::new(
                ripht_host::MountPrefix::new(prefix).expect("prefix"),
                axum::Router::new(),
            )
        };
        let refusal = ripht_host::ServerBuilder::new(
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            pool,
            commands,
            ApplicationWorkerInit::new(Path::new("runtime"), Vec::new()).expect("worker init"),
            resolver,
            StandardPhpAdapter::default,
            HostRouterConfig::new(NonZeroUsize::MIN),
        )
        .mount(mount("/api"))
        .mount(mount("/api/v1"))
        .start()
        .await
        .err()
        .expect("overlapping mounts are refused");

        assert!(matches!(refusal, ripht_host::ServeError::RouteMount(_)));

        let error = ServeError::host(refusal);

        assert_eq!(error.kind(), ServeErrorKind::Extensions);
        assert!(error.to_string().contains("/api/v1"));
        assert!(error.source().is_some());
        assert_eq!(
            ServeError::host(ripht_host::ServeError::ListenerStopped).kind(),
            ServeErrorKind::Host
        );
    }

    #[test]
    fn runtime_identity_mismatch_names_the_exact_field() {
        validate_runtime_identity_values(
            "8.5.0",
            "sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "8.5.0",
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .expect("fingerprint comparison is case insensitive");

        let mismatch =
            validate_runtime_identity_values("8.5.0", "sha256:one", "8.6.0", "sha256:two")
                .unwrap_err();
        assert_eq!(mismatch.kind(), ServeErrorKind::RuntimeIdentityMismatch);
        assert!(mismatch.to_string().contains("PHP version"));

        let mismatch =
            validate_runtime_identity_values("8.5.0", "sha256:one", "8.5.0", "sha256:two")
                .unwrap_err();
        assert_eq!(mismatch.kind(), ServeErrorKind::RuntimeIdentityMismatch);
        assert!(mismatch.to_string().contains("runtime fingerprint"));
    }

    #[test]
    fn a_bundle_passes_only_with_the_linked_php_release() {
        let linked = ripht_php_sapi::PHP_VERSION;

        PhpVersionMismatch::check(linked).expect("the linked release passes");

        for recorded in [
            format!("{linked}RC1"),
            linked[..linked.len() - 1].to_string(),
        ] {
            let error =
                ServeError::php_version_mismatch(PhpVersionMismatch::check(&recorded).unwrap_err());

            assert_eq!(error.kind(), ServeErrorKind::PhpVersionMismatch);
            assert_eq!(
                error.to_string(),
                format!(
                    "runtime bundle records PHP {recorded}, but this binary links PHP {linked}"
                )
            );
            assert!(Error::source(&error).is_some_and(|source| source.is::<PhpVersionMismatch>()));
        }
    }

    #[test]
    fn a_directory_worker_command_carries_only_the_standard_environment() {
        let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .build()
            .expect("pool policy");
        let executable = std::env::current_exe().expect("test executable");
        let application = ServeApplication::Directory(PathBuf::from("application"));
        let commands = worker_commands_with(&application, &pool, "hello@1.0.0", true, || {
            ripht_host::WorkerCommand::new(executable.clone()).map_err(ServeError::host_runtime)
        })
        .expect("derived commands");

        assert_eq!(application.root(), Path::new("application"));
        assert_eq!(commands.len(), 1);
        for command in commands {
            assert_eq!(command.expected_extension_fingerprint(), "hello@1.0.0");
            assert_eq!(command.environment().get(OsStr::new("APP_ENV")), None);
            assert_eq!(
                command
                    .environment()
                    .get(OsStr::new(ripht_php_worker::WORKER_ENV)),
                Some(&ripht_php_worker::WORKER_TOKEN.into())
            );
        }
    }

    /// `ServeBuilder` and `AppServer` resolve through this configuration.
    #[test]
    fn an_application_plan_is_never_a_development_server_plan() {
        let application = application_plan();
        let resolver = ServeResolver::new(
            application.root(),
            &resolver_config(&application).expect("derived resolver"),
        )
        .expect("resolver");
        let ripht_host::ServePlan::PhpFrontController(plan) =
            resolver.resolve(&ripht_host::ServeRequest::get("/missing"))
        else {
            panic!("expected the front controller");
        };
        assert_eq!(plan.development, None);
    }

    #[test]
    fn application_plan_derives_resolver_and_worker_commands() {
        let application = application_plan();
        let resolver = resolver_config(&application).expect("derived resolver");
        assert_eq!(resolver.public_root, Path::new("public"));
        assert_eq!(resolver.entry, Path::new("public/index.php"));

        let pool = PoolConfig::builder(WorkerCount::Fixed(
            NonZeroU32::new(2).expect("worker count"),
        ))
        .build()
        .expect("pool policy");
        let executable = std::env::current_exe().expect("test executable");
        let mut built = 0;
        let commands = worker_commands_with(
            &ServeApplication::Plan(Box::new(application)),
            &pool,
            "hello@1.0.0",
            true,
            || {
                built += 1;
                ripht_host::WorkerCommand::new(executable.clone()).map_err(ServeError::host_runtime)
            },
        )
        .expect("derived commands");

        assert_eq!(built, 1, "one worker command is built for all slots");
        assert_eq!(commands.len(), 2);
        for command in commands {
            assert_eq!(command.expected_extension_fingerprint(), "hello@1.0.0");
            assert_eq!(
                command.environment().get(OsStr::new("APP_ENV")),
                Some(&"test".into())
            );
            assert!(
                command
                    .environment()
                    .contains_key(OsStr::new(ripht_php_worker::WORKER_TRACE_ENV))
            );
            assert_eq!(
                command
                    .environment()
                    .get(OsStr::new(ripht_php_worker::WORKER_ENV)),
                Some(&ripht_php_worker::WORKER_TOKEN.into())
            );
        }
    }
}
