//! HTTP serving for PHP applications, worker pools, rolling reloads, and
//! php-build hosting.
//!
//! Most applications serve through [`App::serve`](crate::App::serve)
//! ([`AppServer`]) or embed PHP in an existing Axum/Tower server through
//! [`App::pool`](crate::App::pool) ([`AppPool`]). Hosts that ship a PHP build
//! separately from the server executable use [`serve`], [`serve_directory`],
//! and [`PhpBuildServer`].

use std::error::Error;
use std::fmt;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ripht_app::{
    ApplicationPlan, Config, ConfigKey, ConfigSource, PlanError, ServeLimits, WebEntrypoint,
};
use ripht_host::{
    DynamicRequest, ForwardedHeader, HeldStreams, HostCalls, HostRouterConfig, MAX_BODY_BYTES,
    PhpBuild, PhpBuildError, PhpRequestPayload, PhpResponseEvent, PoolConfig, ProxyNetwork,
    ResolverConfig, RouteMount, RuntimeAdapter, RuntimeError, ServeResolver, ServerListener,
    TracePatterns, TrustedProxies, WorkerCount, project_request,
};
use serde::{Deserialize, Serialize};

use crate::app::php_ini::{self, PhpIniEntry};
use crate::command::extension_dir;
use crate::extension::fingerprint::{self, LinkedNatives};
use crate::extension::{Capability, ExtensionName, RegisteredExtensions};

mod app_server;
mod server_signals;

#[doc(hidden)]
pub use server_signals::{ServerSignal, ServerSignals, StopSignal};

pub(crate) use app_server::undispatched_worker_config;
pub use app_server::{
    AppPool, AppServer, ListenAddress, WorkerSource, dispatch, dispatch_with, is_worker_or_child,
};

use ripht_host::{Acceptor, ListenerSource, TransportAcceptor};

type RouterTransform = Box<dyn FnOnce(axum::Router) -> axum::Router + Send + 'static>;

// A size the configuration takes is one the host takes.
const _: () = assert!(ripht_app::MAX_BODY_BYTES.get() == MAX_BODY_BYTES.get());

/// Starts configuring an HTTP server for a validated [`ApplicationPlan`] using
/// a standalone [`PhpBuild`].
///
/// Most applications use [`App::serve`](crate::App::serve) instead, which runs
/// workers from the same binary. Use `serve` when your server binary ships PHP
/// workers as a separate build.
///
/// The server follows `[php.ini]` and `[serve]` of the plan's `ripht.toml`, all
/// but `[serve] address`, unless a [`PhpBuildServer`] method overrides a setting.
/// It performs no I/O until [`PhpBuildServer::start`]
/// is called. Set a bind address or listener via [`PhpBuildServer::bind`] or
/// [`PhpBuildServer::listener`] first.
#[must_use]
pub fn serve(application: ApplicationPlan, runtime: PhpBuild) -> PhpBuildServer {
    PhpBuildServer::new(application, runtime)
}

/// The function calls `[serve.trace]` in `config` selects.
fn configured_trace_patterns(config: &Config) -> Option<TracePatterns> {
    let (includes, excludes) = (config.trace_includes(), config.trace_excludes());

    (!includes.is_empty() || !excludes.is_empty())
        .then(|| TracePatterns::from_lists(includes.to_vec(), excludes.to_vec()))
}

/// Trusts the reverse proxies of `[serve.trusted_proxies]` in `config`, if it has
/// that section.
fn trust_proxies(router: HostRouterConfig, config: &Config) -> HostRouterConfig {
    let is_default = |key| config.origin(key).winner().source == ConfigSource::Default;
    if is_default(ConfigKey::TrustedProxyNetworks) && is_default(ConfigKey::TrustedProxyHeaders) {
        return router;
    }
    let networks = config
        .trusted_proxy_networks()
        .iter()
        .map(|&(address, prefix)| {
            ProxyNetwork::new(address, prefix).expect("the configuration checked the prefix")
        });
    let headers = [
        ForwardedHeader::For,
        ForwardedHeader::Host,
        ForwardedHeader::Proto,
        ForwardedHeader::Port,
    ]
    .into_iter()
    .filter(|header| config.trusted_proxy_headers().contains(&header.name()));

    router.trusted_proxies(TrustedProxies::new(networks, headers))
}

/// The router settings of a server that follows `config`.
fn configured_router(config: Option<&Config>) -> HostRouterConfig {
    let router = HostRouterConfig::new(MAX_BODY_BYTES);

    match config {
        Some(config) => trust_proxies(limit_bodies(router, config.limits()), config),
        None => router,
    }
}

/// Sets each limit on request bodies and buffered responses that `limits` holds.
fn limit_bodies(mut router: HostRouterConfig, limits: &ServeLimits) -> HostRouterConfig {
    if let Some(limit) = limits.request_body_limit {
        router = router.request_body_limit(limit);
    }
    if let Some(budget) = limits.request_body_budget {
        router = router.request_body_budget(budget);
    }
    if let Some(timeout) = limits.request_body_timeout {
        router = router.request_body_timeout(timeout);
    }
    if let Some(limit) = limits.response_buffer_limit {
        router = router.response_buffer_limit(limit);
    }
    if let Some(budget) = limits.response_buffer_budget {
        router = router.response_buffer_budget(budget);
    }

    router
}

/// Sets the limit on requests that `limits` holds.
fn limit_requests(pool: PoolConfig, limits: &ServeLimits) -> PoolConfig {
    match limits.request_timeout {
        Some(timeout) => pool
            .with_request_timeout(timeout)
            .expect("a timeout of zero was refused before"),
        None => pool,
    }
}

type BoundServer<I> =
    ripht_host::ServerBuilder<I, fn() -> StandardPhpAdapter, StandardPhpAdapter, ServerListener>;

/// Sets each limit on client connections that `limits` holds.
fn limit_connections<I>(mut server: BoundServer<I>, limits: &ServeLimits) -> BoundServer<I>
where
    I: Clone + Serialize + Send + Sync + 'static,
{
    if let Some(timeout) = limits.connection_idle_timeout {
        server = server.connection_idle_timeout(timeout);
    }
    if let Some(timeout) = limits.write_timeout {
        server = server.write_timeout(timeout);
    }
    if let Some(connections) = limits.max_connections {
        server = server.max_connections(connections);
    }

    server
}

/// Starts configuring an HTTP server for a PHP application directory using a
/// standalone [`PhpBuild`], without Composer discovery.
///
/// Workers start in `root`, run each script in the script's own directory, and
/// receive no application environment variables. Requests resolve using
/// [`ResolverConfig::default`] (relative to `root`) unless overridden with
/// [`PhpBuildServer::resolver`]. Worker validation checks against `runtime`'s own
/// identity. Everything else matches [`serve`].
#[must_use]
pub fn serve_directory(root: impl Into<PathBuf>, runtime: PhpBuild) -> PhpBuildServer {
    PhpBuildServer::directory(root, runtime)
}

/// What one server serves: a discovered application plan, or a directory.
enum ServeApplication {
    Plan(Box<ApplicationPlan>),
    Directory(PathBuf),
}

impl ServeApplication {
    /// The configured root, whose links each reload follows anew.
    fn root(&self) -> &Path {
        match self {
            Self::Plan(plan) => plan.project().root().declared(),
            Self::Directory(root) => root,
        }
    }
}

/// Builder for an HTTP server backed by a standalone [`PhpBuild`].
///
/// Created by [`serve`] or [`serve_directory`]. Provides full access to
/// [`PoolConfig`] (including memory ceilings),
/// [`ResolverConfig`], [`HostRouterConfig`], custom worker initialization via
/// [`worker`](Self::worker), and extension mounts via
/// [`extensions`](Self::extensions).
///
/// For single-binary apps where your own executable runs the PHP workers, use
/// [`App::serve`](crate::App::serve) ([`AppServer`]) instead.
pub struct PhpBuildServer {
    application: ServeApplication,
    runtime: PhpBuild,
    listener: Option<ListenerSource>,
    acceptor: Option<TransportAcceptor>,
    pool: PoolConfig,
    resolver: Option<ResolverConfig>,
    router: HostRouterConfig,
    router_transform: Option<RouterTransform>,
    trace_patterns: Option<TracePatterns>,
    function_tracing: bool,
    mounts: Vec<RouteMount>,
    host_calls: HostCalls,
    linked_natives: LinkedNatives,
    php_ini: Vec<PhpIniEntry>,
    app_server: bool,
    drain_workers_on_signal: bool,
    /// The limits on client connections. `pool` and `router` have the other ones.
    connections: ServeLimits,
    child_entry: Option<String>,
}

impl PhpBuildServer {
    /// Starts configuring an HTTP server for a validated [`ApplicationPlan`] using
    /// a standalone [`PhpBuild`].
    #[must_use]
    pub fn new(application: ApplicationPlan, build: PhpBuild) -> Self {
        Self::from_application(ServeApplication::Plan(Box::new(application)), build)
    }

    /// Starts configuring an HTTP server for a PHP application directory using a
    /// standalone [`PhpBuild`], without Composer discovery.
    #[must_use]
    pub fn directory(root: impl Into<PathBuf>, build: PhpBuild) -> Self {
        Self::from_application(ServeApplication::Directory(root.into()), build)
    }

    fn from_application(application: ServeApplication, runtime: PhpBuild) -> Self {
        let config = match &application {
            ServeApplication::Plan(plan) => plan.config(),
            ServeApplication::Directory(_) => None,
        };
        let workers = config.map_or(NonZeroU32::MIN, Config::workers);
        let limits = config.map(Config::limits).cloned().unwrap_or_default();
        let pool = PoolConfig::builder(WorkerCount::Fixed(workers))
            .build()
            .expect("the documented default pool policy is valid");
        Self {
            pool: limit_requests(pool, &limits),
            trace_patterns: config.and_then(configured_trace_patterns),
            php_ini: php_ini::entries(config, &[]),
            connections: limits,
            router: configured_router(config),
            application,
            runtime,
            listener: None,
            acceptor: None,
            resolver: None,
            router_transform: None,
            function_tracing: true,
            mounts: Vec::new(),
            host_calls: HostCalls::default(),
            linked_natives: LinkedNatives::new(),
            app_server: false,
            drain_workers_on_signal: false,
            child_entry: None,
        }
    }

    /// Applies `config`'s PHP INI entries ([`Config::php_ini`]) to every
    /// worker at startup, replacing any entries from the application plan.
    ///
    /// If PHP does not recognize a directive name, worker startup fails with an
    /// error naming both the directive and its source.
    #[must_use]
    pub fn php_ini(mut self, config: &Config) -> Self {
        self.php_ini = php_ini::entries(Some(config), &[]);
        self
    }

    /// Applies the limits ([`Config::limits`]) and the trusted reverse proxies of
    /// `[serve]` in `config`, but not its workers or address. A setting that
    /// `config` lacks keeps its value. A later [`pool`](Self::pool) call replaces
    /// the request timeout.
    ///
    /// [`new`](Self::new) does this with the configuration of its application plan.
    #[must_use]
    pub fn http_settings(mut self, config: &Config) -> Self {
        self.router = trust_proxies(self.router, config);
        self.set_limits(config.limits())
    }

    /// Sets each limit that `limits` holds.
    fn set_limits(mut self, limits: &ServeLimits) -> Self {
        let connections = &mut self.connections;
        connections.connection_idle_timeout = limits
            .connection_idle_timeout
            .or(connections.connection_idle_timeout);
        connections.write_timeout = limits.write_timeout.or(connections.write_timeout);
        connections.max_connections = limits.max_connections.or(connections.max_connections);
        self.pool = limit_requests(self.pool, limits);
        self.router = limit_bodies(self.router, limits);
        self
    }

    /// Checks whether the worker's PHP INI entries and identity strings (with
    /// optional `php_binary` as `PHP_BINARY`) fit within the 2,048-byte limit
    /// passed to PHP children via `ripht_process_run`. A worker over the
    /// limit refuses to start.
    ///
    /// # Errors
    ///
    /// Returns [`ServeErrorKind::PhpBuildPathNotUtf8`] if the PHP build's
    /// `lib/php/extensions` path or `php_binary` is not valid UTF-8.
    #[cfg(feature = "native")]
    pub fn fits_child_ini(&self, php_binary: Option<&Path>) -> Result<bool, ServeError> {
        let settings = WorkerSettings {
            function_tracing: false,
            app_server: false,
            drain_on_signal: false,
            // Every worker's id has this length.
            #[cfg(windows)]
            opcache_cache_id: "0".repeat(16),
        };
        let config =
            php_build_worker_config(self.runtime.root(), &settings, php_binary, &self.php_ini)
                .map_err(|_| ServeError::runtime_path_not_utf8())?;
        Ok(crate::extension::floor::child_ini_fits(&config))
    }

    /// Configures workers to finish their in-flight request when `SIGINT`,
    /// `SIGTERM` or `SIGHUP` arrives instead of exiting immediately.
    ///
    /// The host process must handle those signals itself and trigger shutdown
    /// through [`RunningServer::shutdown`] or [`HostControl::request_shutdown`].
    #[must_use]
    pub fn drain_workers_on_signal(mut self) -> Self {
        self.drain_workers_on_signal = true;
        self
    }

    /// Overrides the static-file and PHP entrypoint resolution rules.
    #[must_use]
    pub fn resolver(mut self, resolver: ResolverConfig) -> Self {
        self.resolver = Some(resolver);
        self
    }

    /// Replaces the HTTP router configuration (body and buffer limits, trusted
    /// proxies, held streams), whatever set it before.
    #[must_use]
    pub fn router_config(mut self, router: HostRouterConfig) -> Self {
        self.router = router;
        self
    }

    /// Enables persistent, non-blocking Server-Sent Events (SSE) held by the
    /// server after PHP exits, within `limits` (see
    /// [`HostRouterConfig::held_streams`]).
    ///
    /// A later [`router_config`](Self::router_config) call replaces this setting. Workers
    /// launched from a standalone PHP build hold streams without
    /// registering `Ripht\Stream\Native\publish`; publish to them from Rust
    /// through [`RunningServer::streams`].
    #[must_use]
    pub fn held_streams(mut self, limits: HeldStreams) -> Self {
        self.router = self.router.held_streams(limits);
        self
    }

    /// Wraps or extends the Axum HTTP router with custom Rust routes or
    /// middleware before the listener binds.
    ///
    /// Calling this more than once replaces the previous transform.
    #[must_use]
    pub fn router_transform(
        mut self,
        transform: impl FnOnce(axum::Router) -> axum::Router + Send + 'static,
    ) -> Self {
        self.router_transform = Some(Box::new(transform));
        self
    }

    /// Supplies a custom worker initialization payload instead of the default
    /// [`ApplicationWorkerInit`].
    ///
    /// Because this replaces [`ApplicationWorkerInit`], INI entries from the
    /// application plan or [`php_ini`](Self::php_ini) are not sent to workers
    /// automatically.
    #[must_use]
    pub fn worker<I>(self, init: I) -> ConfiguredPhpBuildServer<I>
    where
        I: Clone + Serialize + Send + Sync + 'static,
    {
        ConfiguredPhpBuildServer {
            builder: self,
            init,
        }
    }

    /// Sets the TCP address to bind before workers start.
    #[must_use]
    pub fn bind(self, address: SocketAddr) -> Self {
        self.listener(address)
    }

    /// Uses a caller-bound standard or Tokio TCP listener (or a [`SocketAddr`]).
    #[must_use]
    pub fn listener(mut self, listener: impl Into<ListenerSource>) -> Self {
        self.listener = Some(listener.into());
        self
    }

    /// Runs a transport handshake (such as TLS) on each accepted TCP connection
    /// before HTTP parsing.
    #[must_use]
    pub fn acceptor(mut self, acceptor: impl Acceptor) -> Self {
        self.acceptor = Some(TransportAcceptor::new(acceptor));
        self
    }

    /// Closes a client connection that reads no response bytes for `timeout`,
    /// overriding `[serve] write_timeout` from the application plan (default: 60
    /// seconds).
    ///
    /// See [`AppServer::write_timeout`] for completion semantics and HTTP/2
    /// behavior.
    #[must_use]
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.connections.write_timeout = Some(timeout);
        self
    }

    /// Closes a client connection that has no active request for `timeout`
    /// (default: 75 seconds). See [`AppServer::connection_idle_timeout`].
    #[must_use]
    pub fn connection_idle_timeout(mut self, timeout: Duration) -> Self {
        self.connections.connection_idle_timeout = Some(timeout);
        self
    }

    /// Sets the maximum number of client connections open at once (default:
    /// 1,024, plus one for each held stream the server allows). See
    /// [`AppServer::max_connections`].
    #[must_use]
    pub fn max_connections(mut self, connections: NonZeroUsize) -> Self {
        self.connections.max_connections = Some(connections);
        self
    }

    /// Sets the largest request body in bytes, at most 128 MiB (the default). See
    /// [`AppServer::request_body_limit`].
    #[must_use]
    pub fn request_body_limit(mut self, limit: NonZeroUsize) -> Self {
        self.router = self.router.request_body_limit(limit);
        self
    }

    /// Sets the bytes all request bodies share (default: four times the limit).
    /// See [`HostRouterConfig::request_body_budget`].
    #[must_use]
    pub fn request_body_budget(mut self, budget: NonZeroUsize) -> Self {
        self.router = self.router.request_body_budget(budget);
        self
    }

    /// Sets how long the server waits for the next bytes of a request body
    /// (default: 60 seconds). See [`HostRouterConfig::request_body_timeout`].
    #[must_use]
    pub fn request_body_timeout(mut self, timeout: Duration) -> Self {
        self.router = self.router.request_body_timeout(timeout);
        self
    }

    /// Sets the largest buffered response in bytes, at most 128 MiB (the default). See
    /// [`HostRouterConfig::response_buffer_limit`].
    #[must_use]
    pub fn response_buffer_limit(mut self, limit: NonZeroUsize) -> Self {
        self.router = self.router.response_buffer_limit(limit);
        self
    }

    /// Sets the bytes all buffered responses share (default: four times the
    /// limit). See [`HostRouterConfig::response_buffer_budget`].
    #[must_use]
    pub fn response_buffer_budget(mut self, budget: NonZeroUsize) -> Self {
        self.router = self.router.response_buffer_budget(budget);
        self
    }

    /// Sets the reverse proxies whose `X-Forwarded-*` headers are trusted
    /// (default: none). See [`AppServer::trusted_proxies`].
    #[must_use]
    pub fn trusted_proxies(mut self, proxies: TrustedProxies) -> Self {
        self.router = self.router.trusted_proxies(proxies);
        self
    }

    /// Hands workers the static PHP method (`Class::method` or
    /// `Namespace\Class::method`) that `ripht_process_run` children call.
    ///
    /// The worker program reads it with [`take_worker_child_entry`] and passes it
    /// to `EngineProcess::child_boot` (feature `native`).
    /// A worker program that does not pass it on starts no children. When omitted, workers get
    /// no entry, whatever `RIPHT_WORKER_CHILD_ENTRY` this process has.
    #[must_use]
    pub fn child_entry(mut self, entry: impl Into<String>) -> Self {
        self.child_entry = Some(entry.into());
        self
    }

    /// Replaces the worker pool configuration (worker count, queue size,
    /// timeouts, memory ceilings, and process model), overriding `[serve]
    /// workers` and `[serve] request_timeout` from the application plan.
    #[must_use]
    pub fn pool(mut self, pool: PoolConfig) -> Self {
        self.pool = pool;
        self
    }

    /// Sets the initial PHP function-trace selection before the listener begins
    /// accepting traffic, overriding `[serve.trace]` from the application plan.
    #[must_use]
    pub fn trace_patterns(mut self, patterns: TracePatterns) -> Self {
        self.trace_patterns = Some(patterns);
        self
    }

    /// Controls whether workers install the PHP function-trace observer at
    /// startup (default: `true`).
    ///
    /// Turning this off removes the ~2 ns per-call observer overhead; any
    /// trace selection set here or via [`HostControl::set_trace_patterns`]
    /// then records nothing.
    #[must_use]
    pub fn function_tracing(mut self, enabled: bool) -> Self {
        self.function_tracing = enabled;
        self
    }

    /// Mounts HTTP routes and registers host-call handlers from `registered`,
    /// and requires workers to link the matching worker-side extensions.
    ///
    /// - [`Capability::Host`](crate::extension::Capability::Host) mounts Rust
    ///   routes beside PHP.
    /// - [`Capability::HostCall`](crate::extension::Capability::HostCall)
    ///   registers async host-side handlers callable from PHP.
    /// - Worker-side capabilities (`PhpNative`, `Duplex`, `Offload`,
    ///   `HostCall`) are verified via handshake fingerprint; pass the same
    ///   `RegisteredExtensions` to [`run_application_worker_with`] in the
    ///   worker binary. A mismatch causes startup to fail with
    ///   [`ServeErrorKind::Host`] (wrapping `RuntimeError::ExtensionMismatch`).
    ///
    /// Calling `extensions` multiple times merges mounts, host calls, and
    /// expected worker fingerprints. Overlapping route prefixes fail
    /// [`start`](Self::start) with [`ServeErrorKind::Extensions`] before
    /// binding or spawning workers.
    #[must_use]
    pub fn extensions(mut self, registered: &RegisteredExtensions) -> Self {
        self.mounts.extend(registered.host_mounts());
        self.host_calls
            .extend(crate::extension::host_call::host_calls(registered));
        self.linked_natives.extend(registered.linked_natives());

        self
    }

    /// Binds the listener, starts the worker pool using [`ApplicationWorkerInit`],
    /// and returns a [`RunningServer`] handle.
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if the listener address is missing, the PHP
    /// build mismatches the application or linked PHP version, extension
    /// routes conflict, or worker startup fails.
    pub async fn start(self) -> Result<RunningServer, ServeError> {
        self.start_inner(None).await
    }

    /// Starts the server with a cancellation watch channel that can abort
    /// startup and reap any workers already spawned.
    ///
    /// If cancellation races with startup completion, this may still return
    /// `Ok(RunningServer)` which the caller must shut down.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::start`], or
    /// [`ServeErrorKind::StartupInterrupted`] if canceled before ready.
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

/// Initialization payload sent from [`PhpBuildServer::start`] to a standalone
/// php-build worker during the startup handshake.
///
/// Carries the PHP build root path and the startup PHP INI entries.
/// Decoded automatically by [`run_application_worker`],
/// [`run_application_worker_with`], and `run_application_worker_in`.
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

    /// Returns the PHP build directory the worker validates and loads
    /// PHP extensions from.
    #[must_use]
    pub fn runtime_root(&self) -> &Path {
        Path::new(&self.runtime_root)
    }
}

/// Runs a standalone php-build worker with no custom extensions.
///
/// Call this at the top of `main` (before argument parsing or spawning any
/// threads) when [`ripht_php_worker::is_worker_process`] returns `true`. It strips Ripht's
/// worker environment markers so child processes spawned by PHP are not
/// mistaken for workers, verifies the PHP build layout and PHP version via
/// [`PhpBuild::open_in_worker`], starts the embedded PHP engine, and serves
/// requests until the host closes the connection.
///
/// # Errors
///
/// Returns [`ApplicationWorkerErrorKind::Environment`] if another thread was
/// already spawned before clearing the environment markers,
/// [`ApplicationWorkerErrorKind::Configure`] on configuration errors, or
/// [`ApplicationWorkerErrorKind::Worker`] on engine or protocol errors.
pub fn run_application_worker() -> Result<(), ApplicationWorkerError> {
    run_application_worker_with(&RegisteredExtensions::default())
}

/// Runs a standalone php-build worker with the given `extensions` linked.
///
/// Call this at the top of `main` before spawning any threads when
/// [`ripht_php_worker::is_worker_process`] is `true`. Registers native PHP functions from
/// `extensions`, defaults `extension_dir` to the PHP build's `lib/php/extensions`,
/// and announces the worker-side extension fingerprint during the handshake.
/// Build `extensions` with the same code the server uses in
/// [`PhpBuildServer::extensions`] so both sides agree.
///
/// # Errors
///
/// Returns [`ApplicationWorkerErrorKind::Environment`] if another thread is
/// already running, [`ApplicationWorkerErrorKind::Configure`] for invalid
/// engine/extension configuration (such as a non-UTF-8 extension directory), or
/// [`ApplicationWorkerErrorKind::Worker`] for engine startup (for example
/// [`SapiError::NativeFunctionCollision`](ripht_php_sapi::SapiError::NativeFunctionCollision))
/// or worker protocol failures.
pub fn run_application_worker_with(
    extensions: &RegisteredExtensions,
) -> Result<(), ApplicationWorkerError> {
    let settings = take_worker_markers()?;

    let worker = ripht_php_worker::PhpWorker::new(|init: ApplicationWorkerInit| {
        let build = PhpBuild::open_in_worker(init.runtime_root())?;
        PhpVersionMismatch::ensure_match(build.metadata().php_version())?;
        let current = std::env::current_exe()?.canonicalize()?;
        let expected = build
            .root()
            .join(build.metadata().artifacts().worker().as_str())
            .canonicalize()?;
        if current != expected {
            return Err(ApplicationWorkerBootstrapError::ExecutableMismatch {
                expected,
                actual: current,
            });
        }
        let metadata = build.metadata();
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
            php_build_worker_config(build.root(), &settings, None, &init.php_ini)?,
            extensions,
        )
        .map_err(ApplicationWorkerBootstrapError::Configure)?;
        let started = ripht_php_sapi::Engine::start();
        php_ini::check(&init.php_ini, &started)?;
        started?;

        Ok(ripht_php_worker::WorkerEngine::new(runtime))
    });
    worker
        .drain_on_signal(settings.app_server || settings.drain_on_signal)
        .extension_fingerprint(fingerprint::worker_fingerprint(extensions))
        .serve()
        .map_err(ApplicationWorkerError::worker)
}

/// Runs a standalone php-build worker inside an entered
/// [`EngineProcess`](crate::advanced::extension::EngineProcess) with runtime
/// floor support (offload jobs, duplex channels, and PHP children).
///
/// Enter `EngineProcess::enter` at the very start of `main`—before checking
/// [`ripht_php_worker::is_worker_process`] and before spawning any threads—so PHP children
/// are dispatched before worker mode is entered. Configure any child boot and
/// fingerprint secret on `process` before calling this.
///
/// After every HTTP request, all runtime-floor handles opened during that
/// request are automatically closed so handle IDs never leak across requests.
///
/// # Errors
///
/// Returns [`ApplicationWorkerErrorKind::Environment`] if another thread is
/// already running, [`ApplicationWorkerErrorKind::Configure`] for a non-UTF-8
/// extension directory, or [`ApplicationWorkerErrorKind::Worker`] for engine
/// startup or protocol errors.
#[cfg(feature = "native")]
pub fn run_application_worker_in(
    process: &crate::extension::floor::EngineProcess,
) -> Result<(), ApplicationWorkerError> {
    run_application_worker_in_with_php_binary(process, None)
}

/// Runs a standalone php-build worker inside an entered
/// [`EngineProcess`](crate::advanced::extension::EngineProcess), optionally
/// setting `PHP_BINARY` to `php_binary`.
///
/// # Errors
///
/// Returns the same errors as [`run_application_worker_in`].
#[cfg(feature = "native")]
pub fn run_application_worker_in_with_php_binary(
    process: &crate::extension::floor::EngineProcess,
    php_binary: Option<&Path>,
) -> Result<(), ApplicationWorkerError> {
    let settings = take_worker_markers()?;
    let drain_on_signal = settings.app_server || settings.drain_on_signal;

    let worker = ripht_php_worker::PhpWorker::new(move |init: ApplicationWorkerInit| {
        let build = PhpBuild::open_in_worker(init.runtime_root())?;
        PhpVersionMismatch::ensure_match(build.metadata().php_version())?;
        let current = std::env::current_exe()?.canonicalize()?;
        let expected = build
            .root()
            .join(build.metadata().artifacts().worker().as_str())
            .canonicalize()?;
        if current != expected {
            return Err(ApplicationWorkerBootstrapError::ExecutableMismatch {
                expected,
                actual: current,
            });
        }
        let metadata = build.metadata();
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

        let started = process.start(php_build_worker_config(
            build.root(),
            &settings,
            php_binary,
            &init.php_ini,
        )?);
        php_ini::check(&init.php_ini, &started)?;
        started?;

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

/// The engine configuration a PHP build's worker starts with, its INI entries last.
fn php_build_worker_config(
    root: &Path,
    settings: &WorkerSettings,
    php_binary: Option<&Path>,
    php_ini: &[PhpIniEntry],
) -> Result<ripht_php_sapi::SapiConfig, ApplicationWorkerBootstrapError> {
    let mut config = serving_sapi_config()
        .function_tracing(settings.function_tracing)
        .server_environment(settings.app_server)
        .ini_default("extension_dir", extension_dir(root)?);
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

/// Initialization payload sent to [`DevelopmentServer`] workers containing the
/// CLI startup flags and `PHP_BINARY` path.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DevelopmentWorkerInit {
    startup: crate::command::CommandStartup,
    php_binary: PathBuf,
}

/// Built-in PHP development server (`php -S` / `ripht run -S`) running on the
/// Ripht HTTP host.
///
/// Resolves files and an optional PHP router script the same way `php -S` does,
/// allows symlinks, inherits the server's environment, sets `SERVER_SOFTWARE`
/// to `PHP/<version> (Development Server)`, and writes PHP request messages to
/// stderr in `php -S` log format.
#[derive(Clone, Debug)]
pub struct DevelopmentServer {
    address: SocketAddr,
    document_root: PathBuf,
    router: Option<PathBuf>,
    server_name: Option<String>,
    workers: NonZeroU32,
    linked_natives: LinkedNatives,
    /// The first extension that needs routes or host calls.
    unserved_extension: Option<ExtensionName>,
    child_entry: Option<String>,
    child_autoload: Option<PathBuf>,
    init: DevelopmentWorkerInit,
}

impl DevelopmentServer {
    /// Creates a single-worker development server listening on `address` for
    /// `document_root` with no router script.
    ///
    /// Each worker configures PHP using `startup` and `php_binary`, matching
    /// [`CommandStartup::sapi_config`](crate::command::CommandStartup::sapi_config).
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
            unserved_extension: None,
            child_entry: None,
            child_autoload: None,
            init: DevelopmentWorkerInit {
                startup: crate::command::CommandStartup {
                    trace: None,
                    ..startup
                },
                php_binary: php_binary.into(),
            },
        }
    }

    /// Sets a PHP router script (absolute or relative to `document_root`) that
    /// runs first for every request, matching `php -S host:port router.php`.
    #[must_use]
    pub fn router_script(mut self, router: impl Into<PathBuf>) -> Self {
        self.router = Some(router.into());
        self
    }

    /// Requires workers to link the worker-side extensions in `registered`.
    ///
    /// The development server runs no routes and responds to no host calls, so an
    /// extension that declares [`Capability::Host`] or [`Capability::HostCall`]
    /// fails [`start`](Self::start).
    #[must_use]
    pub fn extensions(mut self, registered: &RegisteredExtensions) -> Self {
        self.linked_natives.extend(registered.linked_natives());
        let unserved = registered.descriptors().iter().find(|extension| {
            extension.capabilities().contains(Capability::Host)
                || extension.capabilities().contains(Capability::HostCall)
        });
        self.unserved_extension = self
            .unserved_extension
            .or_else(|| unserved.map(|extension| extension.name().clone()));
        self
    }

    /// Formats the current local time in `php -S`'s log format (for example,
    /// `Tue Nov  3 08:23:01 2026`).
    #[must_use]
    pub fn log_time() -> String {
        ripht_host::php_log_time()
    }

    /// Sets `$_SERVER['SERVER_NAME']` to `host` for every request (matching the
    /// host given to `-S`); when unset, it comes from the incoming request.
    #[must_use]
    pub fn server_name(mut self, host: impl Into<String>) -> Self {
        self.server_name = Some(host.into());
        self
    }

    /// Hands workers the static PHP method (`Class::method` or
    /// `Namespace\Class::method`) that `ripht_process_run` children call.
    ///
    /// The worker program reads it with [`take_worker_child_entry`] and passes it
    /// to `EngineProcess::child_boot` (feature `native`).
    /// A worker program that does not pass it on starts no children.
    #[must_use]
    pub fn child_entry(mut self, entry: impl Into<String>) -> Self {
        self.child_entry = Some(entry.into());
        self
    }

    /// Hands workers the absolute path of the Composer autoload file that
    /// `ripht_process_run` children load, since `document_root` need not be
    /// below the directory the workers start in.
    ///
    /// The worker program reads it with [`take_worker_child_autoload`].
    #[must_use]
    pub fn child_autoload(mut self, file: impl Into<PathBuf>) -> Self {
        self.child_autoload = Some(file.into());
        self
    }

    /// Sets the number of PHP workers (analogous to `PHP_CLI_SERVER_WORKERS`).
    #[must_use]
    pub fn workers(mut self, workers: NonZeroU32) -> Self {
        self.workers = workers;
        self
    }

    /// Binds `address` and starts the development server workers.
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if `document_root` or `router` is invalid, if
    /// an extension needs routes or host calls, or if binding or worker startup
    /// fails.
    pub async fn start(self) -> Result<RunningServer, ServeError> {
        if let Some(extension) = self.unserved_extension {
            return Err(ServeError::without_source(
                ServeErrorKind::Extensions,
                format!(
                    "extension {extension} registers routes or host calls, which the development server does not run: serve the app with App::serve"
                ),
            ));
        }
        let mut resolver_config = ResolverConfig::default();
        resolver_config.public_root = PathBuf::from(".");
        resolver_config.mode = ripht_host::ServeMode::DevelopmentServer;
        // php -S follows links wherever they lead.
        resolver_config.symlinks = ripht_host::SymlinkPolicy::Allow;
        resolver_config.router_script = self.router;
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
                if !is_reserved_env(&name) {
                    command = command.env(name, value);
                }
            }
            commands.push(
                command
                    .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN)
                    .env(DEVELOPMENT_WORKER_ENV, "1")
                    .env(
                        WORKER_CHILD_ENTRY_ENV,
                        self.child_entry.as_deref().unwrap_or(""),
                    )
                    .env(
                        WORKER_CHILD_AUTOLOAD_ENV,
                        self.child_autoload.as_deref().unwrap_or(Path::new("")),
                    )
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
            configured_router(None),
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

    fn reports_messages(&self) -> bool {
        true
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
            if report.messages_left_out > 0 {
                let _ = std::io::Write::write_fmt(
                    &mut stderr,
                    format_args!(
                        "[{time}] {} messages between the first and last were left out\n",
                        report.messages_left_out
                    ),
                );
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

/// Returns `true` when this process was launched as a [`DevelopmentServer`]
/// worker.
///
/// Check this after [`ripht_php_worker::is_worker_process`] and before dispatching standard
/// application workers.
#[must_use]
pub fn is_development_worker() -> bool {
    is_worker_process() && std::env::var_os(DEVELOPMENT_WORKER_ENV).is_some()
}

/// Runs a [`DevelopmentServer`] worker inside an entered
/// [`EngineProcess`](crate::advanced::extension::EngineProcess).
///
/// Mirrors [`run_application_worker_in`], applying the `ripht run -S` startup
/// options received from the development server instead of a PHP build.
///
/// # Errors
///
/// Returns the same errors as [`run_application_worker_in`].
#[cfg(feature = "native")]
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
            // php -S starts even if PHP cannot read an entry.
            .ignore_ini_errors(false)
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
const WORKER_CHILD_ENTRY_ENV: &str = "RIPHT_WORKER_CHILD_ENTRY";
const WORKER_CHILD_AUTOLOAD_ENV: &str = "RIPHT_WORKER_CHILD_AUTOLOAD";
const SERVER_INSTANCE_ENV: &str = "RIPHT_SERVER_INSTANCE";

/// Marks a worker of [`AppServer`] or [`AppPool`], which run this executable.
const LINKED_WORKER_ENV: &str = "RIPHT_LINKED_WORKER";

/// Marks a linked worker whose server holds streams, so it registers
/// `Ripht\Stream\Native\publish`.
const HELD_STREAMS_WORKER_ENV: &str = "RIPHT_WORKER_HELD_STREAMS";

/// Every variable that tells a worker how to start.
const WORKER_STARTUP_ENV: [&str; 13] = [
    ripht_php_worker::WORKER_ENV,
    ripht_php_worker::WORKER_TRACE_ENV,
    ripht_php_worker::WORKER_CHANNEL_ENV,
    ripht_php_worker::WORKER_ROLL_ENV,
    ripht_php_worker::WORKER_TEMPLATE_ENV,
    DEVELOPMENT_WORKER_ENV,
    APP_SERVER_WORKER_ENV,
    DRAIN_WORKER_ON_SIGNAL_ENV,
    WORKER_CHILD_ENTRY_ENV,
    WORKER_CHILD_AUTOLOAD_ENV,
    SERVER_INSTANCE_ENV,
    LINKED_WORKER_ENV,
    HELD_STREAMS_WORKER_ENV,
];

/// Whether only Ripht sets `name`: it tells a worker or a PHP child how to start. An
/// application's own value for it never reaches a worker.
fn is_reserved_env(name: &std::ffi::OsStr) -> bool {
    #[cfg(feature = "native")]
    if crate::process_env::is_one_of(name, &crate::extension::floor::CHILD_ENV) {
        return true;
    }
    crate::process_env::is_one_of(name, &WORKER_STARTUP_ENV)
}

/// Reads and removes the host-supplied child entry method from the worker
/// process environment before PHP starts.
///
/// Returns `Ok(None)` when unset or empty.
///
/// # Errors
///
/// Returns [`ApplicationWorkerError`] if another thread is already running.
pub fn take_worker_child_entry() -> Result<Option<String>, ApplicationWorkerError> {
    let entry = std::env::var(WORKER_CHILD_ENTRY_ENV)
        .ok()
        .filter(|value| !value.is_empty());
    crate::process_env::remove_while_single_threaded(&[WORKER_CHILD_ENTRY_ENV])
        .map_err(ApplicationWorkerError::environment)?;
    Ok(entry)
}

/// Reads and removes the autoload file that
/// [`DevelopmentServer::child_autoload`] handed this worker process.
///
/// Returns `Ok(None)` when unset or empty.
///
/// # Errors
///
/// Returns [`ApplicationWorkerError`] if another thread is already running.
pub fn take_worker_child_autoload() -> Result<Option<PathBuf>, ApplicationWorkerError> {
    let file = std::env::var_os(WORKER_CHILD_AUTOLOAD_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    crate::process_env::remove_while_single_threaded(&[WORKER_CHILD_AUTOLOAD_ENV])
        .map_err(ApplicationWorkerError::environment)?;
    Ok(file)
}

pub(super) struct WorkerSettings {
    function_tracing: bool,
    app_server: bool,
    drain_on_signal: bool,
    #[cfg(windows)]
    opcache_cache_id: String,
}

impl WorkerSettings {
    /// What this worker's server set in its environment.
    fn from_env() -> Result<Self, ApplicationWorkerError> {
        Ok(Self {
            function_tracing: ripht_php_worker::is_trace_observer_requested(),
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
        })
    }
}

fn take_worker_markers() -> Result<WorkerSettings, ApplicationWorkerError> {
    let settings = WorkerSettings::from_env()?;
    crate::process_env::remove_while_single_threaded(&[
        ripht_php_worker::WORKER_ENV,
        ripht_php_worker::WORKER_TRACE_ENV,
        APP_SERVER_WORKER_ENV,
        DRAIN_WORKER_ON_SIGNAL_ENV,
        WORKER_CHILD_ENTRY_ENV,
        WORKER_CHILD_AUTOLOAD_ENV,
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

#[cfg(feature = "native")]
fn configure_worker_engine(
    config: ripht_php_sapi::SapiConfig,
    extensions: &RegisteredExtensions,
) -> Result<(), ripht_php_sapi::SapiError> {
    let functions = extensions.native_functions();
    let owned = extensions.owned_native_functions();

    if functions.is_empty() && owned.is_empty() {
        return ripht_php_sapi::Engine::configure(config);
    }

    ripht_php_sapi::native::Registrations::new()
        .functions(functions)
        .owned_functions(owned.to_vec())
        .configure(config)
}

#[cfg(not(feature = "native"))]
fn configure_worker_engine(
    config: ripht_php_sapi::SapiConfig,
    _extensions: &RegisteredExtensions,
) -> Result<(), ripht_php_sapi::SapiError> {
    ripht_php_sapi::Engine::configure(config)
}

/// Returns `true` when this process was launched by a Ripht host as a PHP
/// worker.
#[must_use]
pub(crate) fn is_worker_process() -> bool {
    ripht_php_worker::is_worker_process()
}

/// A [`PhpBuildServer`] configured with a custom worker initialization type `I`.
pub struct ConfiguredPhpBuildServer<I> {
    builder: PhpBuildServer,
    init: I,
}

impl<I> ConfiguredPhpBuildServer<I>
where
    I: Clone + Serialize + Send + Sync + 'static,
{
    /// Binds the listener, starts all PHP workers, applies any trace selection,
    /// and begins serving HTTP requests.
    ///
    /// Extension routes are validated before any worker starts. If startup
    /// fails after workers were spawned, all spawned workers are reaped before
    /// the error is returned.
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if validation, binding, or worker startup fails.
    pub async fn start(self) -> Result<RunningServer, ServeError> {
        self.start_inner(None).await
    }

    async fn start_inner(
        self,
        cancellation: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RunningServer, ServeError> {
        let PhpBuildServer {
            application,
            runtime,
            listener,
            acceptor,
            pool,
            resolver,
            router,
            router_transform,
            trace_patterns,
            function_tracing,
            mounts,
            host_calls,
            linked_natives,
            php_ini: _,
            app_server,
            drain_workers_on_signal,
            connections,
            child_entry,
        } = self.builder;

        PhpVersionMismatch::ensure_match(runtime.metadata().php_version())
            .map_err(ServeError::php_version_mismatch)?;
        if let ServeApplication::Plan(plan) = &application {
            ensure_runtime_identity(plan, &runtime)?;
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
        let startup_timeout = pool.startup_timeout();
        let checking = std::time::Instant::now();
        let mut commands = worker_commands(
            &application,
            &runtime,
            &pool,
            &fingerprint,
            function_tracing,
            child_entry.as_deref(),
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
        let server: BoundServer<I> = ripht_host::ServerBuilder::unbound(
            pool,
            commands,
            self.init,
            resolver,
            StandardPhpAdapter::default as fn() -> StandardPhpAdapter,
            router,
        )
        .listener(listener);
        let mut server = limit_connections(server, &connections);
        if let Some(selection) = trace_patterns {
            server = server.trace_patterns(selection);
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

        match cancellation {
            Some(cancellation) => server.start_with_cancellation(cancellation).await,
            None => server.start().await,
        }
        .map(RunningServer::new)
        .map_err(|error| ServeError::php_build_host(error, startup_timeout))
    }
}

/// Handle to a running Ripht HTTP server, returned by [`AppServer::start`] or
/// [`PhpBuildServer::start`].
///
/// Use it to inspect the bound socket address ([`local_address`](Self::local_address)),
/// publish to held SSE channels ([`streams`](Self::streams)), obtain a
/// cloneable [`HostControl`] handle for rolling reloads, metrics snapshots,
/// and live event subscriptions ([`control`](Self::control)), and gracefully
/// shut down the server ([`shutdown`](Self::shutdown)).
///
/// ```rust,no_run
/// use std::error::Error;
///
/// use ripht::{App, HeldStreams, ShutdownRequest, StreamMessage};
///
/// fn main() -> Result<(), Box<dyn Error>> {
///     let app = App::discover("hello")?;
///     if ripht::worker::dispatch_with(&app)? {
///         return Ok(());
///     }
///     tokio::runtime::Runtime::new()?.block_on(async {
///         let server = app
///             .serve("127.0.0.1:8747")
///             .workers(2)
///             .held_streams(HeldStreams::default())
///             .start()
///             .await?;
///         println!("listening on {}", server.local_address());
///         let _ = server
///             .streams()
///             .publish("updates", StreamMessage::new("ready").event("status"));
///         tokio::signal::ctrl_c().await?;
///         server.shutdown(ShutdownRequest::graceful().build()?).await?;
///         Ok(())
///     })
/// }
/// ```
pub struct RunningServer {
    inner: ripht_host::RunningServer,
}

impl RunningServer {
    fn new(inner: ripht_host::RunningServer) -> Self {
        Self { inner }
    }

    /// Returns the actual local address bound by the listener (especially
    /// useful when binding port `0` in tests).
    #[must_use]
    pub fn local_address(&self) -> SocketAddr {
        self.inner.local_address()
    }

    /// Returns a cloneable [`HostControl`] handle for inspecting snapshots,
    /// subscribing to live request/worker facts, updating trace patterns,
    /// rolling workers, and requesting shutdown.
    #[must_use]
    pub fn control(&self) -> HostControl {
        HostControl {
            inner: self.inner.control(),
        }
    }

    /// Returns the [`StreamHub`](crate::StreamHub) used to publish SSE messages
    /// to held streams from Rust.
    ///
    /// Clones share the same hub and may publish from any task. If held streams
    /// were not enabled via [`AppServer::held_streams`] (or
    /// [`PhpBuildServer::held_streams`]), publishing reaches no listeners and
    /// returns `Ok(0)`.
    #[must_use]
    pub fn streams(&self) -> crate::StreamHub {
        self.inner.streams()
    }

    /// Takes the fact subscriber created before workers booted so you can
    /// inspect startup events. Returns `None` if already taken.
    pub fn take_startup_facts(&mut self) -> Option<crate::host::FactSubscriber> {
        self.inner.take_startup_facts()
    }

    /// Stops accepting new connections, drains or stops workers according to
    /// `request`, and waits until every worker process has been reaped.
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if shutdown or worker cleanup fails.
    pub async fn shutdown(
        self,
        request: crate::ShutdownRequest,
    ) -> Result<crate::ShutdownOutcome, ServeError> {
        self.inner.shutdown(request).await.map_err(ServeError::host)
    }

    /// Waits until shutdown is requested through a [`HostControl`] handle and
    /// all workers have exited cleanly.
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if waiting or worker cleanup fails.
    pub async fn wait(self) -> Result<crate::ShutdownOutcome, ServeError> {
        self.inner.wait().await.map_err(ServeError::host)
    }
}

/// Cloneable control handle for a running Ripht HTTP server.
///
/// Obtained from [`RunningServer::control`]. Safe to clone and share across
/// background Tokio tasks for live observability, rolling worker reloads,
/// dynamic PHP trace filtering, and remote shutdown.
#[derive(Clone)]
pub struct HostControl {
    inner: ripht_host::HostControl,
}

impl HostControl {
    /// Subscribes to live server facts ([`HostFact`](crate::host::HostFact)):
    /// request completions, PHP call traces, worker lifecycle changes, and
    /// shutdown steps published after this call.
    ///
    /// The subscriber channel has bounded capacity; a slow consumer receives
    /// [`FactReceiveError::Lagged`](crate::host::FactReceiveError::Lagged)
    /// reporting how many events it missed and can keep reading.
    #[must_use]
    pub fn subscribe_facts(&self) -> crate::host::FactSubscriber {
        self.inner.subscribe_facts()
    }

    /// Returns a point-in-time snapshot of worker states, queue depth, held
    /// stream counts, and `trace_demoted` counts.
    ///
    /// # Errors
    ///
    /// Returns [`HostSnapshotUnavailable`](crate::host::HostSnapshotUnavailable)
    /// if no complete snapshot is ready yet.
    pub fn snapshot(
        &self,
    ) -> Result<Arc<crate::host::HostSnapshot>, crate::host::HostSnapshotUnavailable> {
        self.inner.snapshot()
    }

    /// Checks whether a snapshot newer than `cursor` has been published,
    /// avoiding redundant work when polling status endpoints.
    ///
    /// # Errors
    ///
    /// Returns [`HostSnapshotUnavailable`](crate::host::HostSnapshotUnavailable)
    /// if the snapshot is unavailable or `cursor` is stale or from another server.
    pub fn snapshot_after(
        &self,
        cursor: &crate::host::HostSnapshotCursor,
    ) -> Result<crate::host::HostSnapshotChange, crate::host::HostSnapshotUnavailable> {
        self.inner.snapshot_after(cursor)
    }

    /// Replaces every PHP worker with a fresh process without dropping
    /// connections or stopping the HTTP listener.
    ///
    /// ```rust
    /// use std::num::NonZeroU32;
    ///
    /// use ripht::{RollError, RollRequest, RunningServer};
    ///
    /// async fn deploy(server: &RunningServer) -> Result<(), RollError> {
    ///     let two = NonZeroU32::new(2).expect("two is not zero");
    ///     let outcome = server
    ///         .control()
    ///         .roll_workers(RollRequest::default().max_unavailable(two))
    ///         .await?;
    ///     println!("replaced {} workers in {:?}", outcome.replaced(), outcome.elapsed());
    ///     Ok(())
    /// }
    /// ```
    ///
    /// Busy workers finish their active request before exiting. Under
    /// [`ProcessModel::Fork`](crate::ProcessModel::Fork), a fresh template
    /// process boots PHP first; if that fails, no existing worker is stopped.
    ///
    /// A roll picks up fresh `PHPRC` / `php.ini` files, a fresh OPcache
    /// (including preloading on macOS/Linux), a fresh realpath cache, and the
    /// release that a link in the application's path names now. It also starts,
    /// without a pause, workers whose earlier starts failed. It does **not**
    /// reload `App::php_ini`, `[php.ini]` from `ripht.toml`, or a newly compiled
    /// Rust executable—those require restarting the server.
    ///
    /// # Errors
    ///
    /// Returns [`RollError`](crate::RollError) if the server is already
    /// shutting down or replacement workers fail to start (existing workers
    /// continue serving).
    pub async fn roll_workers(
        &self,
        request: crate::RollRequest,
    ) -> Result<crate::RollOutcome, crate::RollError> {
        self.inner.roll_workers(request).await
    }

    /// Updates the PHP function-trace include/exclude patterns for future
    /// requests without restarting workers.
    ///
    /// Only affects workers that started with the function-trace observer
    /// enabled (see [`App::trace`](crate::App::trace) and
    /// [`AppServer::traced_workers`]).
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if pattern validation or delivery to workers fails.
    pub async fn set_trace_patterns(&self, selection: TracePatterns) -> Result<u64, ServeError> {
        self.inner
            .set_trace_patterns(selection)
            .await
            .map_err(ServeError::host_runtime)
    }

    /// Stops accepting new connections and starts (or tightens) shutdown
    /// without waiting for workers to exit.
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if the host supervisor cannot accept the request.
    pub async fn request_shutdown(
        &self,
        request: crate::ShutdownRequest,
    ) -> Result<crate::host::ShutdownSnapshot, ServeError> {
        self.inner
            .request_shutdown(request)
            .await
            .map_err(ServeError::host_runtime)
    }

    /// Waits until every worker process spawned by this server has exited and
    /// been reaped.
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if cleanup fails.
    pub async fn wait(&self) -> Result<crate::ShutdownOutcome, ServeError> {
        self.inner.wait().await.map_err(ServeError::host_runtime)
    }

    /// Stops accepting new connections, initiates shutdown according to
    /// `request`, and waits until every worker has exited cleanly.
    ///
    /// # Errors
    ///
    /// Returns a [`ServeError`] if shutdown or cleanup fails.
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
        application.project().entrypoints().web(),
    )
}

fn project_resolver_config(
    config: Option<&Config>,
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
    config.front_controller = entry;
    config.index = vec![entry_name, "index.html".to_string()];

    Ok(config)
}

/// A PHP build recording a PHP release other than the one this binary
/// links. Releases compare as whole `PHP_VERSION` strings, so `8.6.0RC6` is
/// not `8.6.0`.
#[derive(Debug)]
pub(crate) struct PhpVersionMismatch {
    recorded: String,
}

impl PhpVersionMismatch {
    fn ensure_match(recorded: &str) -> Result<(), Self> {
        if recorded == ripht_php_sapi::PHP_VERSION {
            return Ok(());
        }

        Err(Self {
            recorded: recorded.to_string(),
        })
    }
}

impl fmt::Display for PhpVersionMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "PHP build records PHP {}, but this binary links PHP {}",
            self.recorded,
            ripht_php_sapi::PHP_VERSION
        )
    }
}

impl Error for PhpVersionMismatch {}

fn ensure_runtime_identity(
    application: &ApplicationPlan,
    runtime: &PhpBuild,
) -> Result<(), ServeError> {
    let expected = application.runtime();
    let actual = runtime.metadata();
    ensure_runtime_identity_values(
        expected.php_version(),
        expected.fingerprint(),
        actual.php_version(),
        actual.runtime_fingerprint(),
    )
}

fn ensure_runtime_identity_values(
    expected_version: &str,
    expected_fingerprint: &str,
    actual_version: &str,
    actual_fingerprint: &str,
) -> Result<(), ServeError> {
    if expected_version != actual_version {
        return Err(ServeError::runtime_identity_mismatch(format!(
            "application PHP version {expected_version} does not match PHP build version {actual_version}"
        )));
    }
    if !expected_fingerprint.eq_ignore_ascii_case(actual_fingerprint) {
        return Err(ServeError::runtime_identity_mismatch(format!(
            "application runtime fingerprint {expected_fingerprint} does not match PHP build fingerprint {actual_fingerprint}"
        )));
    }

    Ok(())
}

fn worker_commands(
    application: &ServeApplication,
    runtime: &PhpBuild,
    pool: &PoolConfig,
    extension_fingerprint: &str,
    function_tracing: bool,
    child_entry: Option<&str>,
) -> Result<Vec<ripht_host::WorkerCommand>, ServeError> {
    worker_commands_with(
        application,
        pool,
        extension_fingerprint,
        function_tracing,
        child_entry,
        || {
            runtime
                .worker_command(ripht_php_sapi::php_path(application.root()))
                .map_err(ServeError::php_build)
        },
    )
}

fn worker_commands_with(
    application: &ServeApplication,
    pool: &PoolConfig,
    extension_fingerprint: &str,
    function_tracing: bool,
    child_entry: Option<&str>,
    command: impl FnOnce() -> Result<ripht_host::WorkerCommand, ServeError>,
) -> Result<Vec<ripht_host::WorkerCommand>, ServeError> {
    let command_count = worker_count(pool.workers())?;
    let mut command = command()?;
    if let ServeApplication::Plan(plan) = application {
        for entry in plan.env_vars().entries() {
            if !is_reserved_env(entry.key().as_os_str()) {
                command = command.env(entry.key().as_os_str(), entry.value().as_os_str());
            }
        }
    }
    let command = command
        .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN)
        .env(WORKER_CHILD_ENTRY_ENV, child_entry.unwrap_or(""))
        .env(WORKER_CHILD_AUTOLOAD_ENV, "")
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
        RuntimeError::Protocol(_)
        | RuntimeError::WorkerExitedBeforeReady(_)
        | RuntimeError::UnexpectedEof => true,
        // A worker that exits before its init frame breaks the pipe instead of
        // closing it, depending on which side moves first.
        RuntimeError::Io(error) => matches!(
            error.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe
        ),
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

/// Error returned when configuring, starting, running, or shutting down a PHP
/// HTTP server.
///
/// Match on [`ServeError::kind`] to handle specific failure categories without
/// parsing error messages.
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

    fn runtime_identity_mismatch(message: String) -> Self {
        Self::without_source(ServeErrorKind::RuntimeIdentityMismatch, message)
    }

    fn php_version_mismatch(error: PhpVersionMismatch) -> Self {
        Self::with_source(ServeErrorKind::PhpVersionMismatch, error.to_string(), error)
    }

    fn runtime_path_not_utf8() -> Self {
        Self::without_source(
            ServeErrorKind::PhpBuildPathNotUtf8,
            "PHP build path is not valid UTF-8",
        )
    }

    fn resolver(error: ripht_host::ResolverBuildError) -> Self {
        Self::with_source(
            ServeErrorKind::Resolver,
            format!("building the application resolver: {error}"),
            error,
        )
    }

    fn php_build(error: ripht_host::PhpBuildError) -> Self {
        Self::with_source(
            ServeErrorKind::PhpBuild,
            format!("preparing the PHP build worker: {error}"),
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

    /// `App::extensions` or `App::children` with the workers of a PHP build.
    pub(crate) fn extensions_need_linked_workers() -> Self {
        Self::without_source(
            ServeErrorKind::Extensions,
            "extensions and PHP children need linked workers: serve the app with its own binary as the worker",
        )
    }

    fn host(error: ripht_host::ServeError) -> Self {
        let kind = match error {
            ripht_host::ServeError::RouteMount(_) => ServeErrorKind::Extensions,
            ripht_host::ServeError::Runtime(RuntimeError::StartupInterrupted) => {
                ServeErrorKind::StartupInterrupted
            }
            ripht_host::ServeError::Cleanup { .. }
            | ripht_host::ServeError::Runtime(RuntimeError::Cleanup { .. }) => {
                ServeErrorKind::WorkerCleanup
            }
            ripht_host::ServeError::ConnectionIdleTimeout(_)
            | ripht_host::ServeError::WriteTimeout(_)
            | ripht_host::ServeError::RequestBodyTimeout
            | ripht_host::ServeError::RequestBodyLimit(_)
            | ripht_host::ServeError::ResponseBufferLimit(_) => ServeErrorKind::Pool,
            _ => ServeErrorKind::Host,
        };

        Self::with_source(kind, error.to_string(), error)
    }

    /// [`host`](Self::host) for a PHP build's workers: one that is never ready may
    /// be a worker made by another Ripht version. They had `startup_timeout` to be
    /// ready.
    fn php_build_host(error: ripht_host::ServeError, startup_timeout: Duration) -> Self {
        if let ripht_host::ServeError::Runtime(RuntimeError::WorkerStartupFailed(_)) = &error {
            return Self::with_source(ServeErrorKind::WorkerNotReady, error.to_string(), error);
        }
        if let ripht_host::ServeError::Runtime(RuntimeError::StartupTimeout) = &error {
            return Self::worker_startup_timeout(error, startup_timeout);
        }
        let ended_early = observed_protocol_failure(&error);
        let serve = Self::host(error);
        if serve.kind != ServeErrorKind::Host || !ended_early {
            return serve;
        }
        Self {
            kind: ServeErrorKind::WorkerNotReady,
            message: format!(
                "{}. If the PHP build came from another Ripht version, replace or rebuild it with this Ripht",
                serve.message
            ),
            source: serve.source,
        }
    }

    fn worker_startup_timeout(error: ripht_host::ServeError, limit: Duration) -> Self {
        Self::with_source(
            ServeErrorKind::WorkerNotReady,
            format!(
                "A PHP worker was not ready within {limit:?}. Start the server again: the first start of a new executable can be slow. If it fails again, check the worker's stderr."
            ),
            error,
        )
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

    /// Returns the failure category for programmatic matching.
    #[must_use]
    pub fn kind(&self) -> ServeErrorKind {
        self.kind
    }

    /// Returns the error this one was made from, whose text the message may
    /// already hold.
    #[must_use]
    pub fn get_ref(&self) -> Option<&(dyn Error + Send + Sync + 'static)> {
        self.source.as_deref()
    }
}

/// The first cause, from `made_from` on, whose text `message` leaves out.
fn unprinted_cause<'a>(
    message: &str,
    made_from: &'a (dyn Error + 'static),
) -> Option<&'a (dyn Error + 'static)> {
    std::iter::successors(Some(made_from), |&error| error.source())
        .find(|cause| !message.contains(&cause.to_string()))
}

/// Failure categories for [`ServeError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ServeErrorKind {
    /// No listen address or TCP listener was configured on [`PhpBuildServer`].
    MissingBindAddress,
    /// The listen address string could not be parsed as a numeric `ip:port` [`SocketAddr`].
    Address,
    /// A worker exited, timed out, wrote to stdout, or failed startup before
    /// completing its handshake.
    WorkerNotReady,
    /// Server startup was canceled and spawned workers were reaped.
    StartupInterrupted,
    /// A worker process reached server startup without calling worker dispatch first.
    WorkerDispatch,
    /// One or more in-flight PHP requests did not finish before shutdown forced exit.
    RequestsAbandoned,
    /// [`AppServer::run`] was called from inside an active Tokio runtime (use
    /// [`AppServer::start`] instead).
    NestedRuntime,
    /// A setting of the server or its worker pool is invalid, such as zero
    /// workers, `trace_sample` without trace patterns, a timeout of zero, or a body
    /// limit over 128 MiB.
    Pool,
    /// The application plan is missing a required serving input (such as a web entrypoint).
    Application,
    /// The PHP build's PHP version or fingerprint does not match the
    /// application plan.
    RuntimeIdentityMismatch,
    /// The PHP build's `PHP_VERSION` differs from the PHP version linked
    /// into this binary.
    PhpVersionMismatch,
    /// The PHP build directory path is not valid UTF-8 and cannot be sent
    /// to workers.
    PhpBuildPathNotUtf8,
    /// The static-file and PHP entrypoint resolver could not be constructed
    /// (for example, missing document root or router script).
    Resolver,
    /// The standalone [`PhpBuild`] could not construct a worker command.
    PhpBuild,
    /// The OS did not report CPU parallelism for an automatic worker count.
    AvailableParallelism,
    /// A server operation failed and cleaning up its worker processes also failed.
    WorkerCleanup,
    /// An HTTP host or worker pool lifecycle error (including extension
    /// fingerprint mismatches during worker handshake).
    Host,
    /// Extension setup failed: the `App::extensions` builder returned an error,
    /// mounted route prefixes overlap each other or the status path, Axum
    /// rejected a nested router, or extensions were paired with the
    /// workers of a PHP build.
    Extensions,
    /// A path passed to `AppServer::reload_on_change` could not be watched.
    Watch,
}

impl ServeErrorKind {
    /// Returns `true` when the failure happened while preparing the worker
    /// command from a PHP build (`PhpBuild` or `PhpBuildPathNotUtf8`).
    #[must_use]
    pub fn is_worker_command_failure(self) -> bool {
        match self {
            Self::PhpBuild | Self::PhpBuildPathNotUtf8 => true,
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
        unprinted_cause(&self.message, self.source.as_deref()?)
    }
}

/// Error returned when configuring or running a PHP worker process.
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

    /// Returns the failure category for programmatic matching.
    #[must_use]
    pub fn kind(&self) -> ApplicationWorkerErrorKind {
        self.kind
    }
}

/// Failure categories for [`ApplicationWorkerError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ApplicationWorkerErrorKind {
    /// Configuring the embedded PHP engine or extension set failed before startup.
    Configure,
    /// The worker handshake, bootstrap, request loop, or response write failed.
    Worker,
    /// Another thread was already running when worker startup tried to remove
    /// Ripht's worker environment markers. Call worker dispatch at the top of
    /// `main` before spawning any threads or starting Tokio.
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
        unprinted_cause(&self.to_string(), self.source.as_ref())
    }
}

#[derive(Debug)]
pub(crate) enum ApplicationWorkerBootstrapError {
    PhpBuild(PhpBuildError),
    PhpVersion(PhpVersionMismatch),
    Io(std::io::Error),
    WorkerEnvironment(crate::process_env::OtherThreads),
    RuntimeIdentity(ripht_php_worker::WorkerRuntimeIdentityError),
    Configure(ripht_php_sapi::SapiError),
    App(crate::Error),
    EngineStartup(ripht_php_sapi::SapiError),
    EngineConfig(crate::command::CommandConfigError),
    PhpIni(crate::app::RequestError),
    PhpStartedBeforeServing,
    #[cfg(feature = "native")]
    HeldStreamsAfterRequest,
    #[cfg(feature = "native")]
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
                write!(formatter, "validating the PHP build: {error}")
            }
            Self::PhpVersion(error) => error.fmt(formatter),
            Self::Io(error) => error.fmt(formatter),
            Self::WorkerEnvironment(error) => {
                write!(formatter, "setting the PHP worker environment: {error}")
            }
            Self::RuntimeIdentity(error) => {
                write!(formatter, "validating runtime identity: {error}")
            }
            Self::Configure(error) => write!(formatter, "configuring the PHP engine: {error}"),
            Self::App(error) => error.fmt(formatter),
            Self::EngineStartup(error) => write!(formatter, "starting the PHP engine: {error}"),
            Self::EngineConfig(error) => write!(formatter, "configuring the PHP engine: {error}"),
            Self::PhpIni(error) => error.fmt(formatter),
            Self::PhpStartedBeforeServing => formatter.write_str(
                "this program configured or started PHP before serving, so PHP cannot take the app's settings: call ripht::worker::dispatch_with(&app) first",
            ),
            #[cfg(feature = "native")]
            Self::HeldStreamsAfterRequest => formatter.write_str(
                "this app sent a request before serving, so PHP cannot hold streams: call ripht::worker::dispatch_with(&app) before the first send()",
            ),
            #[cfg(feature = "native")]
            Self::EngineProcess(error) => write!(formatter, "starting the engine process: {error}"),
            Self::ExecutableMismatch { expected, actual } => write!(
                formatter,
                "worker executable {} does not match PHP build file {}",
                ripht_php_sapi::php_path(actual).display(),
                ripht_php_sapi::php_path(expected).display()
            ),
        }
    }
}

impl Error for ApplicationWorkerBootstrapError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PhpBuild(error) => error.source(),
            Self::PhpVersion(error) => error.source(),
            Self::Io(error) => error.source(),
            Self::WorkerEnvironment(error) => error.source(),
            Self::RuntimeIdentity(error) => error.source(),
            Self::Configure(error) => error.source(),
            Self::App(error) => error.source(),
            Self::EngineStartup(error) => error.source(),
            Self::EngineConfig(error) => error.source(),
            Self::PhpIni(error) => error.source(),
            #[cfg(feature = "native")]
            Self::EngineProcess(error) => error.source(),
            #[cfg(feature = "native")]
            Self::HeldStreamsAfterRequest => None,
            Self::PhpStartedBeforeServing | Self::ExecutableMismatch { .. } => None,
        }
    }
}

impl From<crate::app::RequestError> for ApplicationWorkerBootstrapError {
    fn from(error: crate::app::RequestError) -> Self {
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
#[cfg(feature = "native")]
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

    use ripht_app::{Project, RuntimeIdentity};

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
    fn each_proxy_and_header_a_configuration_accepts_is_trusted() {
        let config = Config::builder(env!("CARGO_MANIFEST_DIR"))
            .environment([
                (
                    "RIPHT_SERVE_TRUSTED_PROXIES_NETWORKS",
                    r#"["0.0.0.0/0", "::/0", "::ffff:10.0.0.0/104", "192.0.2.7"]"#,
                ),
                (
                    "RIPHT_SERVE_TRUSTED_PROXIES_HEADERS",
                    r#"["X-Forwarded-For", "X-Forwarded-Host", "X-Forwarded-Proto", "X-Forwarded-Port"]"#,
                ),
            ].map(|(name, value)| (name.into(), value.into())))
            .build()
            .expect("configuration");
        let networks = [
            ([0, 0, 0, 0].into(), 0),
            (std::net::Ipv6Addr::UNSPECIFIED.into(), 0),
            ([10, 0, 0, 0].into(), 8),
            ([192, 0, 2, 7].into(), 32),
        ]
        .map(|(address, prefix)| ProxyNetwork::new(address, prefix).expect("network"));
        let headers = [
            ForwardedHeader::For,
            ForwardedHeader::Host,
            ForwardedHeader::Proto,
            ForwardedHeader::Port,
        ];

        assert_eq!(
            format!("{:?}", configured_router(Some(&config))),
            format!(
                "{:?}",
                configured_router(None).trusted_proxies(TrustedProxies::new(networks, headers))
            )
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
    }

    #[cfg(windows)]
    #[test]
    fn an_error_names_a_path_as_windows_shows_it() {
        let path = |name: &str| Path::new(r"\\?\C:\app").join(name);
        let mismatch = ApplicationWorkerBootstrapError::ExecutableMismatch {
            expected: path("worker.exe"),
            actual: path("other.exe"),
        };
        let entrypoint = crate::app::RequestError::Entrypoint {
            path: path("index.php"),
            source: std::io::Error::other("the disk is full"),
        };
        let console = crate::app::RequestError::MissingConsole(path("shop"));

        assert_eq!(
            [
                mismatch.to_string(),
                entrypoint.to_string(),
                console.to_string()
            ],
            [
                r"worker executable C:\app\other.exe does not match PHP build file C:\app\worker.exe",
                r"C:\app\index.php: the disk is full",
                r"no PHP console script found in C:\app\shop",
            ]
        );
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
        assert!(sapi.source.is::<ripht_php_sapi::SapiError>());
        assert_eq!(command.kind(), ApplicationWorkerErrorKind::Configure);
        assert_eq!(
            command.to_string(),
            "configuring the PHP worker: PHP extension directory path is not UTF-8"
        );
        assert!(command.source.is::<crate::command::CommandConfigError>());
        assert_eq!(startup.kind(), ApplicationWorkerErrorKind::Worker);
        assert!(startup.to_string().contains("starting the PHP engine"));
    }

    #[test]
    fn a_worker_error_returns_only_a_cause_its_text_leaves_out() {
        use ApplicationWorkerBootstrapError as Bootstrap;

        let full = || std::io::Error::other("the disk is full");
        let engine = || ripht_php_sapi::SapiError::NotInitialized;
        for error in [
            Bootstrap::Io(full()),
            Bootstrap::Configure(engine()),
            Bootstrap::EngineStartup(engine()),
            Bootstrap::App(engine().into()),
            Bootstrap::EngineConfig(crate::command::CommandConfigError::EmptyIniKey),
            Bootstrap::PhpIni(crate::app::RequestError::Entrypoint {
                path: "public/index.php".into(),
                source: full(),
            }),
            Bootstrap::PhpStartedBeforeServing,
        ] {
            assert!(error.source().is_none(), "{error}");
            let worker = ripht_php_worker::WorkerError::Bootstrap(Box::new(error));
            let error = ApplicationWorkerError::worker(worker);
            assert!(error.source().is_none(), "{error}");
        }

        #[derive(Debug, thiserror::Error)]
        #[error("the settings are not readable")]
        struct Unreadable(#[source] std::io::Error);

        let error = ApplicationWorkerError::configure(Unreadable(full()));
        let cause = error.source().expect("the disk");
        assert_eq!(cause.to_string(), full().to_string());
    }

    fn application_plan() -> ApplicationPlan {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project");
        let app = Project::discover(fixture).expect("application fixture");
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
    fn only_php_build_kinds_are_worker_command_failures() {
        let kinds = [
            (ServeErrorKind::MissingBindAddress, false),
            (ServeErrorKind::Application, false),
            (ServeErrorKind::RuntimeIdentityMismatch, false),
            (ServeErrorKind::PhpVersionMismatch, false),
            (ServeErrorKind::PhpBuildPathNotUtf8, true),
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
            None,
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
        assert!(
            error
                .get_ref()
                .is_some_and(|refusal| refusal.is::<ripht_host::ServeError>())
        );
        assert!(error.source().is_none(), "the text holds every cause");
        assert_eq!(
            ServeError::host(ripht_host::ServeError::ListenerStopped).kind(),
            ServeErrorKind::Host
        );
    }

    #[test]
    fn runtime_identity_mismatch_names_the_exact_field() {
        ensure_runtime_identity_values(
            "8.5.0",
            "sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "8.5.0",
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .expect("fingerprint comparison is case insensitive");

        let mismatch = ensure_runtime_identity_values("8.5.0", "sha256:one", "8.6.0", "sha256:two")
            .unwrap_err();
        assert_eq!(mismatch.kind(), ServeErrorKind::RuntimeIdentityMismatch);
        assert_eq!(
            mismatch.to_string(),
            "application PHP version 8.5.0 does not match PHP build version 8.6.0"
        );

        let mismatch = ensure_runtime_identity_values("8.5.0", "sha256:one", "8.5.0", "sha256:two")
            .unwrap_err();
        assert_eq!(mismatch.kind(), ServeErrorKind::RuntimeIdentityMismatch);
        assert_eq!(
            mismatch.to_string(),
            "application runtime fingerprint sha256:one does not match PHP build fingerprint sha256:two"
        );
    }

    #[test]
    fn a_php_build_passes_only_with_the_linked_php_release() {
        let linked = ripht_php_sapi::PHP_VERSION;

        PhpVersionMismatch::ensure_match(linked).expect("the linked release passes");

        for recorded in [
            format!("{linked}RC1"),
            linked[..linked.len() - 1].to_string(),
        ] {
            let error = ServeError::php_version_mismatch(
                PhpVersionMismatch::ensure_match(&recorded).unwrap_err(),
            );

            assert_eq!(error.kind(), ServeErrorKind::PhpVersionMismatch);
            assert_eq!(
                error.to_string(),
                format!("PHP build records PHP {recorded}, but this binary links PHP {linked}")
            );
            assert!(
                error
                    .get_ref()
                    .is_some_and(|source| source.is::<PhpVersionMismatch>())
            );
        }
    }

    /// A plan's own value for one of these would start its workers as something else.
    #[test]
    fn a_plan_cannot_set_the_variables_a_worker_starts_with() {
        let mut names = vec![
            "RIPHT_WORKER",
            "RIPHT_WORKER_TEMPLATE",
            "RIPHT_WORKER_CHILD_ENTRY",
            "RIPHT_WORKER_CHILD_AUTOLOAD",
            "RIPHT_LINKED_WORKER",
        ];
        if cfg!(feature = "native") {
            names.push("RIPHT_CHILD_PROCESS");
        }
        if cfg!(windows) {
            names.push("ripht_worker_drain_on_signal");
        }
        let project =
            Project::discover(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project"))
                .expect("application fixture");
        let env_vars = crate::EnvVars::builder()
            .values("test", names.iter().map(|name| (*name, "from the plan")))
            .build()
            .expect("env vars");
        let runtime = RuntimeIdentity::new("8.5.0", format!("sha256:{}", "0".repeat(64)))
            .expect("runtime identity");
        let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .build()
            .expect("pool policy");
        let executable = std::env::current_exe().expect("test executable");

        let commands = worker_commands_with(
            &ServeApplication::Plan(Box::new(project.into_plan(env_vars, runtime))),
            &pool,
            "",
            false,
            None,
            || ripht_host::WorkerCommand::new(executable).map_err(ServeError::host_runtime),
        )
        .expect("derived commands");

        let kept = commands[0]
            .environment()
            .iter()
            .filter(|(_, value)| *value == "from the plan")
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        assert!(kept.is_empty(), "{kept:?}");
    }

    #[test]
    fn a_directory_worker_command_carries_only_the_standard_environment() {
        let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
            .build()
            .expect("pool policy");
        let executable = std::env::current_exe().expect("test executable");
        let application = ServeApplication::Directory(PathBuf::from("application"));
        let commands = worker_commands_with(&application, &pool, "hello@1.0.0", true, None, || {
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

    /// `PhpBuildServer` and `AppServer` resolve through this configuration.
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
        assert_eq!(resolver.front_controller, Path::new("public/index.php"));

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
            None,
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
