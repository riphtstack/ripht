use std::ffi::OsString;
use std::io;
use std::net::{AddrParseError, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use ripht_host::{
    Acceptor, HeldStreams, HostRouterConfig, ListenerSource, PhpBuild, PhpPool, ProcessModel,
    ServeResolver, TraceSample, TransportAcceptor, WorkerCommand,
};
use ripht_php_worker::{PhpWorker, WorkerEngine, WorkerRuntimeIdentity};
use serde::{Deserialize, Serialize};

use crate::app::RuntimeIdentity;
use crate::app::php_ini::{self, PhpIniEntry};
use crate::{App, Result};
use crate::{RollRequest, ShutdownRequest};

use super::{
    APP_SERVER_WORKER_ENV, ApplicationWorkerBootstrapError, ApplicationWorkerError,
    DRAIN_WORKER_ON_SIGNAL_ENV, PoolConfig, RouterTransform, RunningServer, ServeError,
    ServeErrorKind, StandardPhpAdapter, TraceSelection, WorkerCount, observed_protocol_failure,
    project_resolver_config, take_worker_markers,
};

#[cfg(not(feature = "native-functions"))]
use super::configure_worker_engine;
use super::stop_signals::{RollSignal, StopSignals};

const LINKED_WORKER_ENV: &str = "RIPHT_LINKED_WORKER";

/// Marks a linked worker whose server holds streams, so it registers
/// `Ripht\Stream\Native\publish`.
const HELD_STREAMS_WORKER_ENV: &str = "RIPHT_WORKER_HELD_STREAMS";

/// A numeric IP address or a TCP socket the caller has bound.
pub struct ListenAddress(std::result::Result<ListenerSource, AddrParseError>);

impl From<SocketAddr> for ListenAddress {
    fn from(address: SocketAddr) -> Self {
        Self(Ok(address.into()))
    }
}

impl From<&str> for ListenAddress {
    fn from(address: &str) -> Self {
        Self(address.parse::<SocketAddr>().map(ListenerSource::from))
    }
}

impl From<String> for ListenAddress {
    fn from(address: String) -> Self {
        Self::from(address.as_str())
    }
}

impl From<std::net::TcpListener> for ListenAddress {
    fn from(listener: std::net::TcpListener) -> Self {
        Self(Ok(listener.into()))
    }
}

impl From<tokio::net::TcpListener> for ListenAddress {
    fn from(listener: tokio::net::TcpListener) -> Self {
        Self(Ok(listener.into()))
    }
}

/// The executable that serves PHP requests.
#[derive(Default)]
pub enum WorkerSource {
    /// Re-execute the current program and use its linked PHP.
    #[default]
    Linked,
    /// Use the verified worker executable included in this build.
    Build(Box<PhpBuild>),
}

impl From<PhpBuild> for WorkerSource {
    fn from(build: PhpBuild) -> Self {
        Self::Build(Box::new(build))
    }
}

/// Settings for an application's HTTP server.
pub struct AppServer {
    app: App,
    address: ListenAddress,
    source: WorkerSource,
    settings: PoolSettings,
    router_transform: Option<RouterTransform>,
    acceptor: Option<TransportAcceptor>,
    write_timeout: Option<Duration>,
    #[cfg(feature = "watch")]
    reload_paths: Vec<PathBuf>,
}

/// Settings for an application's worker pool on a caller-owned server.
#[must_use]
pub struct AppPool {
    app: App,
    settings: PoolSettings,
}

#[derive(Default)]
struct PoolSettings {
    workers: Option<u32>,
    queue: Option<u32>,
    max_requests: Option<u32>,
    request_timeout: Option<Duration>,
    process_model: ProcessModel,
    traced_workers: Option<u32>,
    trace_sample: Option<TraceSample>,
    held_streams: Option<HeldStreams>,
}

impl App {
    /// Serves this application on a numeric IP address or a caller-provided listener.
    pub fn serve(self, address: impl Into<ListenAddress>) -> AppServer {
        AppServer {
            app: self,
            address: address.into(),
            source: WorkerSource::Linked,
            settings: PoolSettings::default(),
            router_transform: None,
            acceptor: None,
            write_timeout: None,
            #[cfg(feature = "watch")]
            reload_paths: Vec::new(),
        }
    }

    /// Configures linked PHP workers for a caller-owned HTTP server.
    ///
    /// In synchronous `main`, dispatch linked workers before starting Tokio
    /// with [`crate::worker::dispatch_with`].
    pub fn pool(self) -> AppPool {
        AppPool {
            app: self,
            settings: PoolSettings::default(),
        }
    }
}

impl AppServer {
    /// Chooses the worker executable.
    pub fn worker_source(mut self, source: impl Into<WorkerSource>) -> Self {
        self.source = source.into();
        self
    }

    /// Sets how many PHP workers the server runs.
    pub fn workers(mut self, workers: u32) -> Self {
        self.settings.workers = Some(workers);
        self
    }

    /// Sets how many requests can wait for a PHP worker.
    pub fn queue(mut self, queue: u32) -> Self {
        self.settings.queue = Some(queue);
        self
    }

    /// Sets how many requests each worker serves before it is replaced.
    pub fn max_requests(mut self, max_requests: u32) -> Self {
        self.settings.max_requests = Some(max_requests);
        self
    }

    /// Sets the deadline for a PHP request.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.settings.request_timeout = Some(timeout);
        self
    }

    /// Sets how worker processes start: forked from one process that started
    /// PHP once, the default on macOS and Linux, or each started on its own.
    pub fn process_model(mut self, process_model: ProcessModel) -> Self {
        self.settings.process_model = process_model;
        self
    }

    /// Starts only `count` of the workers with the function tracer, so the
    /// rest pay nothing for it. Sampled requests prefer a traced worker and
    /// the others an untraced one; neither waits for its kind. Needs a trace
    /// selection ([`App::trace`] or `[serve.trace]` in `ripht.toml`) and a
    /// count from one to the number of workers.
    pub fn traced_workers(mut self, count: u32) -> Self {
        self.settings.traced_workers = Some(count);
        self
    }

    /// Chooses which requests traced workers record; every request unless
    /// set. A sampled request that finds every traced worker busy runs
    /// untraced rather than wait, and the server's snapshot counts it as
    /// `trace_demoted`.
    pub fn trace_sample(mut self, sample: TraceSample) -> Self {
        self.settings.trace_sample = Some(sample);
        self
    }

    /// Holds the server-sent event streams PHP grants, within `limits`.
    ///
    /// A `200` `text/event-stream` response with one `Ripht-Stream: <channel>`
    /// header frees its worker when the script ends and keeps the client
    /// connected; the host writes what is published on the channel, from Rust
    /// through `streams()` or from PHP through
    /// `Ripht\Stream\Native\publish(string $channel, string $data, ?string $event = null, ?string $id = null): int`,
    /// which returns how many streams the message reached and throws
    /// `RuntimeException` as a host call does. With the `native-functions`
    /// feature, linked workers register that function; a runtime bundle's
    /// workers hold streams without it. See
    /// [`HostRouterConfig::held_streams`] for which responses hold.
    pub fn held_streams(mut self, limits: HeldStreams) -> Self {
        self.settings.held_streams = Some(limits);
        self
    }

    /// Adds Rust routes or layers around the PHP router before binding.
    ///
    /// Only the last transformation is used.
    pub fn router(mut self, transform: impl FnOnce(Router) -> Router + Send + 'static) -> Self {
        self.router_transform = Some(Box::new(transform));
        self
    }

    /// Runs a transport handshake on each accepted TCP connection.
    pub fn acceptor(mut self, acceptor: impl Acceptor) -> Self {
        self.acceptor = Some(TransportAcceptor::new(acceptor));
        self
    }

    /// Closes a connection once a write, flush or shutdown on it stays
    /// pending for `timeout` with none completing; off unless set here or,
    /// after [`App::load_config`], as `write_timeout` under `[serve]` in
    /// `ripht.toml`. This setting wins over the file.
    ///
    /// Any completed write restarts the timeout, and no timer runs while
    /// nothing is pending, so an idle connection or a quiet held stream is
    /// never closed by it. Behind an [`acceptor`](Self::acceptor), a write
    /// completes when the acceptor's stream takes the bytes. An HTTP/2
    /// connection closes with all of its streams; a stream or connection held
    /// up by HTTP/2 flow control has no write pending, so it is not detected.
    /// `start` refuses a zero timeout before it binds.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    /// Replaces every PHP worker when a file under one of `paths` changes;
    /// a relative path is taken from the application root.
    ///
    /// Changes are gathered until 150 ms pass without one, or for at most 1 s,
    /// then every worker is replaced at once, except that one old worker keeps
    /// serving until a replacement is ready. A failed roll is logged through
    /// `tracing`, and watching continues until the server stops. Which files
    /// warrant a roll is the caller's choice: every change under `paths`
    /// counts.
    #[cfg(feature = "watch")]
    pub fn reload_on_change<P: Into<PathBuf>>(
        mut self,
        paths: impl IntoIterator<Item = P>,
    ) -> Self {
        self.reload_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Runs the worker or serves until shutdown, draining on SIGINT and
    /// SIGTERM, or on Windows Ctrl-C and Ctrl-Break, and replacing every
    /// worker on SIGHUP. A second signal during the drain stops at once, and
    /// so does closing the console on Windows.
    ///
    /// SIGHUP rolls one worker at a time, as
    /// [`ServerControl::roll_workers`](crate::ServerControl::roll_workers)
    /// with the default [`RollRequest`] does, and logs the outcome through
    /// `tracing`; a SIGINT or SIGTERM during the roll still drains.
    ///
    /// Call from ordinary `main`, before starting a Tokio runtime.
    pub fn run(self) -> Result<()> {
        if is_linked_worker() || is_child() {
            return dispatch_with(&self.app).map(|_| ());
        }
        require_parent()?;
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(ServeError::without_source(
                ServeErrorKind::NestedRuntime,
                "AppServer::run needs a synchronous main. Use AppServer::start inside Tokio.",
            )
            .into());
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(ServeError::io)?;
        runtime.block_on(async move {
            let mut signals = StopSignals::new().map_err(ServeError::io)?;
            let mut roll = RollSignal::new().map_err(ServeError::io)?;
            let server = self.start().await?;
            let control = server.control();
            let finished = server.wait();
            tokio::pin!(finished);

            let first = loop {
                tokio::select! {
                    outcome = &mut finished => return check_shutdown(outcome?),
                    signal = signals.recv() => break signal,
                    () = roll.recv() => roll_in_background(&control),
                }
            };
            tracing::info!(
                target: "ripht::server",
                event = "server.stopping",
                signal = ?first,
                drains = first.drains(),
                "stopping on {first:?}"
            );
            let reason = if first.drains() {
                let shutdown = ShutdownRequest::graceful()
                    .reason("server signal")
                    .drain(Duration::from_secs(5))
                    .deadline(Duration::from_secs(10))
                    .build()
                    .map_err(|error| {
                        ServeError::with_source(ServeErrorKind::Host, error.to_string(), error)
                    })?;
                control.request_shutdown(shutdown).await?;
                tokio::select! {
                    outcome = &mut finished => return check_shutdown(outcome?),
                    _ = signals.recv() => "second server signal",
                }
            } else {
                "console closed"
            };
            control
                .request_shutdown(ShutdownRequest::forced(Some(reason.to_owned())))
                .await?;
            check_shutdown(finished.await?)
        })
    }

    /// Starts the listener and the PHP worker pool in the parent process.
    ///
    /// Call [`crate::worker::dispatch`] in synchronous `main` before creating
    /// the runtime when the current program supplies the worker. When the app
    /// registers native functions, classes, transforms or extensions, use
    /// `ripht::worker::dispatch_with(&app)`.
    pub async fn start(mut self) -> Result<RunningServer> {
        require_linked_parent()?;
        let pool = self.settings.pool(&self.app)?;
        #[cfg(feature = "watch")]
        let reload = reload::Watch::start(
            std::mem::take(&mut self.reload_paths),
            self.app.root(),
            pool.workers(),
        )?;
        let listener = self.address.0.map_err(|error| {
            ServeError::with_source(
                ServeErrorKind::Address,
                "Use an IP address and port for the Ripht listener.",
                error,
            )
        })?;
        let trace_selection = trace_selection(&self.app)?;
        let write_timeout = self.write_timeout.or_else(|| {
            self.app
                .config
                .as_ref()
                .and_then(ripht_app::RiphtConfig::write_timeout)
        });

        match self.source {
            WorkerSource::Linked => {
                let mut server = linked_builder(&self.app, pool, trace_selection, &self.settings)?
                    .listener(listener);
                if let Some(timeout) = write_timeout {
                    server = server.write_timeout(timeout);
                }
                if let Some(transform) = self.router_transform {
                    server = server.router_transform(transform);
                }
                if let Some(acceptor) = self.acceptor {
                    server = server.acceptor(acceptor);
                }
                let server = RunningServer::new(server.start().await.map_err(linked_start_error)?);
                #[cfg(feature = "watch")]
                reload.roll_on_change(server.control());
                Ok(server)
            }
            WorkerSource::Build(build) => {
                if self.settings.traced_workers.is_some() || self.settings.trace_sample.is_some() {
                    return Err(ServeError::without_source(
                        ServeErrorKind::Pool,
                        "traced_workers and trace_sample apply to linked workers; a runtime bundle's workers all start traced.",
                    )
                    .into());
                }
                let runtime = RuntimeIdentity::new(
                    build.metadata().php_version(),
                    build.metadata().runtime_fingerprint(),
                )?;
                let env_vars = self.app.env_vars.take().unwrap_or_default();
                let php_ini = php_ini::entries(self.app.config.as_ref(), &self.app.php_ini);
                self.app.php_ini.clear();
                let plan = self.app.into_plan(env_vars, runtime)?;
                let mut server = super::serve(plan, *build).pool(pool).listener(listener);
                server.acceptor = self.acceptor;
                server.router_transform = self.router_transform;
                server.app_server = true;
                server.php_ini = php_ini;
                if let Some(selection) = trace_selection {
                    server = server.function_tracing(true).trace_selection(selection);
                }
                if let Some(limits) = self.settings.held_streams {
                    server = server.held_streams(limits);
                }
                if let Some(timeout) = write_timeout {
                    server = server.write_timeout(timeout);
                }
                let server = server.start().await?;
                #[cfg(feature = "watch")]
                reload.roll_on_change(server.control());
                Ok(server)
            }
        }
    }
}

impl AppPool {
    /// Sets the number of PHP workers.
    pub fn workers(mut self, workers: u32) -> Self {
        self.settings.workers = Some(workers);
        self
    }

    /// Sets how many requests can wait for PHP.
    pub fn queue(mut self, queue: u32) -> Self {
        self.settings.queue = Some(queue);
        self
    }

    /// Sets how many requests each worker serves before replacement.
    pub fn max_requests(mut self, max_requests: u32) -> Self {
        self.settings.max_requests = Some(max_requests);
        self
    }

    /// Sets the deadline for a PHP request.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.settings.request_timeout = Some(timeout);
        self
    }

    /// Chooses how PHP workers start.
    pub fn process_model(mut self, process_model: ProcessModel) -> Self {
        self.settings.process_model = process_model;
        self
    }

    /// Starts only `count` of the workers with the function tracer, so the
    /// rest pay nothing for it. Sampled requests prefer a traced worker and
    /// the others an untraced one; neither waits for its kind. Needs a trace
    /// selection ([`App::trace`] or `[serve.trace]` in `ripht.toml`) and a
    /// count from one to the number of workers.
    pub fn traced_workers(mut self, count: u32) -> Self {
        self.settings.traced_workers = Some(count);
        self
    }

    /// Chooses which requests traced workers record; every request unless
    /// set. A sampled request that finds every traced worker busy runs
    /// untraced rather than wait, and the server's snapshot counts it as
    /// `trace_demoted`.
    pub fn trace_sample(mut self, sample: TraceSample) -> Self {
        self.settings.trace_sample = Some(sample);
        self
    }

    /// Holds the server-sent event streams PHP grants, within `limits`.
    ///
    /// A `200` `text/event-stream` response with one `Ripht-Stream: <channel>`
    /// header frees its worker when the script ends and keeps the client
    /// connected; the host writes what is published on the channel, from Rust
    /// through `streams()` or from PHP through
    /// `Ripht\Stream\Native\publish(string $channel, string $data, ?string $event = null, ?string $id = null): int`,
    /// which returns how many streams the message reached and throws
    /// `RuntimeException` as a host call does. With the `native-functions`
    /// feature, linked workers register that function; a runtime bundle's
    /// workers hold streams without it. See
    /// [`HostRouterConfig::held_streams`] for which responses hold.
    pub fn held_streams(mut self, limits: HeldStreams) -> Self {
        self.settings.held_streams = Some(limits);
        self
    }

    /// Starts PHP workers without binding a socket.
    pub async fn start(self) -> Result<PhpPool> {
        require_linked_parent()?;
        let pool = self.settings.pool(&self.app)?;
        let trace_selection = trace_selection(&self.app)?;
        Ok(
            linked_builder(&self.app, pool, trace_selection, &self.settings)?
                .start_pool()
                .await
                .map_err(linked_start_error)?,
        )
    }
}

/// Replaces every worker one at a time in a task of its own, so the caller
/// keeps answering signals, and logs how the roll ended.
fn roll_in_background(control: &super::ServerControl) {
    let control = control.clone();
    tokio::spawn(async move {
        match control.roll_workers(RollRequest::default()).await {
            Ok(outcome) => tracing::info!(
                target: "ripht::server",
                event = "server.workers_rolled",
                replaced = outcome.replaced(),
                retired = outcome.retired(),
                stopped_by_policy = outcome.stopped_by_policy(),
                elapsed_ms = u64::try_from(outcome.elapsed().as_millis()).unwrap_or(u64::MAX),
                "replaced {} PHP workers",
                outcome.replaced()
            ),
            Err(error) => tracing::warn!(
                target: "ripht::server",
                event = "server.roll_failed",
                error = %error,
                "PHP workers were not replaced: {error}"
            ),
        }
    });
}

fn require_linked_parent() -> Result<()> {
    if is_linked_worker() || is_child() {
        let message = "Call ripht::worker::dispatch_with(&app) (or dispatch() for an app \
            without functions, classes, transforms or extensions) in main before starting Tokio.";
        return Err(ServeError::without_source(ServeErrorKind::WorkerNotReady, message).into());
    }
    require_parent()
}

fn trace_selection(app: &App) -> Result<Option<TraceSelection>> {
    Ok(match &app.trace {
        Some(patterns) => {
            patterns.validate()?;
            Some(
                TraceSelection::new(patterns.includes().to_vec(), patterns.excludes().to_vec())
                    .capture_types(patterns.captures_types()),
            )
        }
        None => app.config.as_ref().and_then(|config| {
            if config.trace_includes().is_empty() && config.trace_excludes().is_empty() {
                None
            } else {
                Some(TraceSelection::new(
                    config.trace_includes().to_vec(),
                    config.trace_excludes().to_vec(),
                ))
            }
        }),
    })
}

type LinkedBuilder =
    ripht_host::ServerBuilder<LinkedWorkerInit, fn() -> StandardPhpAdapter, StandardPhpAdapter>;

fn linked_builder(
    app: &App,
    pool: PoolConfig,
    trace_selection: Option<TraceSelection>,
    settings: &PoolSettings,
) -> Result<LinkedBuilder> {
    let config = project_resolver_config(app.config.as_ref(), app.web())?;
    let resolver = ServeResolver::new(app.root(), &config).map_err(ServeError::resolver)?;
    let env_vars = app.env_vars.as_ref().map(|env_vars| {
        env_vars
            .entries()
            .map(|entry| {
                (
                    entry.key().as_os_str().to_owned(),
                    entry.value().as_os_str().to_owned(),
                )
            })
            .collect()
    });
    let init = LinkedWorkerInit {
        root: app.root().to_owned(),
        environment: env_vars,
        php_ini: php_ini::entries(app.config.as_ref(), &app.php_ini),
    };
    let registered = match &app.extensions {
        Some(extensions) => Some(extensions.build().map_err(ServeError::extension_build)?),
        None => None,
    };
    #[cfg(feature = "native-functions")]
    let registered = match settings.held_streams {
        Some(_) => Some(with_held_streams(registered).map_err(ServeError::extension_build)?),
        None => registered,
    };
    #[cfg(feature = "native-functions")]
    if let Some(registered) = &registered
        && let Some((function, extension)) = app.functions.iter().find_map(|function| {
            registered
                .php_function_owner(function.name())
                .map(|extension| (function, extension))
        })
    {
        return Err(crate::PhpFunctionError::ExtensionDuplicate {
            function: function.name().to_owned(),
            extension: extension.to_string(),
        }
        .into());
    }
    let fingerprint = linked_registration(Some(app), registered.as_ref())?.fingerprint;
    let count = super::worker_count(pool.workers())?;
    let commands = match settings.traced_workers {
        None => vec![linked_command(trace_selection.is_some(), &fingerprint)?; count],
        Some(traced) => {
            let traced = traced_worker_count(traced, count, trace_selection.is_some())?;
            let mut commands = vec![linked_command(false, &fingerprint)?; count - traced];
            commands.extend(vec![linked_command(true, &fingerprint)?; traced]);
            commands
        }
    };
    #[cfg(windows)]
    let commands = super::one_server(commands);
    #[cfg(feature = "native-functions")]
    let commands = match settings.held_streams {
        Some(_) => commands
            .into_iter()
            .map(|command| command.env(HELD_STREAMS_WORKER_ENV, "1"))
            .collect(),
        None => commands,
    };
    let mut router = HostRouterConfig::new(
        super::NonZeroUsize::new(super::DEFAULT_BODY_LIMIT).expect("default body limit is nonzero"),
    );
    if let Some(limits) = settings.held_streams {
        router = router.held_streams(limits);
    }
    let mut server: LinkedBuilder = ripht_host::ServerBuilder::unbound(
        pool,
        commands,
        init,
        resolver,
        StandardPhpAdapter::default,
        router,
    );
    if let Some(sample) = settings.trace_sample.clone() {
        if trace_selection.is_none() {
            return Err(no_trace_selection("trace_sample"));
        }
        server = server.trace_sample(sample);
    }
    if let Some(selection) = trace_selection {
        server = server.trace_selection(selection);
    }
    if let Some(registered) = &registered {
        for mount in registered.host_mounts() {
            server = server.mount(mount);
        }
        server = server.host_calls(crate::extension::host_call::host_calls(registered));
    }
    Ok(server)
}

impl PoolSettings {
    fn pool(&self, app: &App) -> Result<PoolConfig> {
        let workers = self
            .workers
            .or_else(|| app.config.as_ref().map(|config| config.workers().get()))
            .unwrap_or(1);
        let mut builder = PoolConfig::builder(WorkerCount::Fixed(nonzero("workers", workers)?))
            .process_model(self.process_model);
        if let Some(queue) = self.queue {
            builder = builder.queue(nonzero("queue", queue)?);
        }
        if let Some(max_requests) = self.max_requests {
            builder = builder.max_requests(nonzero("max_requests", max_requests)?);
        }
        if let Some(timeout) = self.request_timeout {
            builder = builder.request_timeout(timeout);
        }
        builder.build().map_err(|error| {
            ServeError::with_source(ServeErrorKind::Pool, error.to_string(), error).into()
        })
    }
}

/// How many of `workers` start traced, checked against the pool and the
/// app's trace selection.
fn traced_worker_count(traced: u32, workers: usize, selected: bool) -> Result<usize> {
    if !selected {
        return Err(no_trace_selection("traced_workers"));
    }
    match usize::try_from(traced) {
        Ok(traced) if (1..=workers).contains(&traced) => Ok(traced),
        _ => Err(ServeError::without_source(
            ServeErrorKind::Pool,
            format!("traced_workers must be from 1 to the worker count ({workers}), not {traced}"),
        )
        .into()),
    }
}

fn no_trace_selection(setting: &str) -> crate::Error {
    ServeError::without_source(
        ServeErrorKind::Pool,
        format!(
            "{setting} needs a trace selection: call App::trace, or set [serve.trace] in ripht.toml"
        ),
    )
    .into()
}

fn nonzero(name: &str, value: u32) -> Result<super::NonZeroU32> {
    super::NonZeroU32::new(value).ok_or_else(|| {
        ServeError::without_source(ServeErrorKind::Pool, format!("{name} must be at least one"))
            .into()
    })
}

fn require_parent() -> Result<()> {
    if super::is_worker_process() {
        return Err(ServeError::without_source(
            ServeErrorKind::WorkerDispatch,
            "Call ripht::advanced::serve::run_application_worker for this PHP build's worker.",
        )
        .into());
    }
    Ok(())
}

fn check_shutdown(outcome: crate::ShutdownOutcome) -> Result<()> {
    if outcome.abandoned_request_ids.is_empty() {
        return Ok(());
    }
    Err(ServeError::without_source(
        ServeErrorKind::RequestsAbandoned,
        format!(
            "{} PHP requests could not finish during shutdown.",
            outcome.abandoned_request_ids.len()
        ),
    )
    .into())
}

#[derive(Clone, Serialize, Deserialize)]
struct LinkedWorkerInit {
    root: PathBuf,
    environment: Option<Vec<(OsString, OsString)>>,
    php_ini: Vec<PhpIniEntry>,
}

/// The engine configuration a linked worker of `app` starts with.
fn linked_worker_config(
    app: Option<&App>,
    settings: &super::WorkerSettings,
    php_ini: &[PhpIniEntry],
) -> ripht_php_sapi::SapiConfig {
    let config = super::worker_closing_entries(
        php_ini::apply(
            super::serving_sapi_config()
                .sapi_name("embed")
                .function_tracing(settings.function_tracing)
                .server_environment(true),
            php_ini,
        ),
        settings,
    );
    match app {
        Some(app) => app.with_transforms(config),
        None => config,
    }
}

impl LinkedWorkerInit {
    fn apply(self) -> std::result::Result<(), ApplicationWorkerBootstrapError> {
        std::env::set_current_dir(&self.root)?;
        let Some(environment) = self.environment else {
            return Ok(());
        };
        if environment.iter().any(|(key, value)| {
            let key = key.as_encoded_bytes();
            key.is_empty()
                || key.contains(&b'=')
                || key.contains(&0)
                || value.as_encoded_bytes().contains(&0)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PHP worker environment",
            )
            .into());
        }
        crate::process_env::while_single_threaded(|| {
            let previous: Vec<_> = std::env::vars_os().map(|(key, _)| key).collect();
            for key in previous {
                // PHP's curl extension fails to start without `SystemRoot`.
                #[cfg(windows)]
                if key.eq_ignore_ascii_case("SystemRoot") {
                    continue;
                }
                // SAFETY: the worker bootstrap is single-threaded.
                unsafe { std::env::remove_var(key) };
            }
            for (key, value) in environment {
                if [
                    ripht_php_worker::WORKER_ENV,
                    ripht_php_worker::WORKER_TRACE_ENV,
                    APP_SERVER_WORKER_ENV,
                    DRAIN_WORKER_ON_SIGNAL_ENV,
                    LINKED_WORKER_ENV,
                    HELD_STREAMS_WORKER_ENV,
                ]
                .iter()
                .any(|reserved| key == *reserved)
                {
                    continue;
                }
                // SAFETY: the worker bootstrap is single-threaded.
                unsafe { std::env::set_var(key, value) };
            }
        })
        .map_err(ApplicationWorkerBootstrapError::WorkerEnvironment)
    }
}

fn linked_runtime()
-> std::result::Result<WorkerRuntimeIdentity, ripht_host::WorkerRuntimeIdentityError> {
    let version = ripht_php_sapi::PHP_VERSION;
    WorkerRuntimeIdentity::try_new(format!("linked-php:{version}"), version, Vec::new())
}

fn linked_command(function_tracing: bool, fingerprint: &str) -> Result<WorkerCommand> {
    #[cfg(target_os = "linux")]
    let executable = PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let executable = std::env::current_exe().map_err(ServeError::io)?;
    let runtime = linked_runtime()
        .map_err(|error| ServeError::with_source(ServeErrorKind::Host, error.to_string(), error))?;
    let command = WorkerCommand::new(executable).map_err(ServeError::host_runtime)?;
    #[cfg(target_os = "macos")]
    let command = command.pin_executable().map_err(ServeError::host_runtime)?;
    let mut command = command
        .current_dir(std::env::current_dir().map_err(ServeError::io)?)
        .replace_envs(std::env::vars_os().filter(|(key, _)| key != HELD_STREAMS_WORKER_ENV))
        .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN)
        .env(LINKED_WORKER_ENV, "1")
        .env(APP_SERVER_WORKER_ENV, "1")
        .function_tracing(function_tracing)
        .runtime_identity(runtime)
        .extension_fingerprint(fingerprint);
    let mut args = std::env::args_os();
    #[cfg(unix)]
    if let Some(arg0) = args.next() {
        command = command.arg0(arg0);
    }
    // A Windows process's program name is its executable path.
    #[cfg(windows)]
    args.next();
    for arg in args {
        command = command.arg(arg);
    }
    Ok(command)
}

fn is_child() -> bool {
    #[cfg(feature = "native-functions")]
    {
        crate::extension::floor::is_fork_child()
    }
    #[cfg(not(feature = "native-functions"))]
    {
        false
    }
}

fn is_linked_worker() -> bool {
    super::is_worker_process()
        && std::env::var_os(LINKED_WORKER_ENV).is_some_and(|value| value == "1")
}

/// Runs this process as a linked worker when the host spawned it as one.
///
/// Call before creating any threads or a Tokio runtime. Returns `true` when
/// this process has served its worker requests and `main` should return.
pub fn dispatch() -> Result<bool> {
    dispatch_linked(None)
}

/// Dispatches a linked worker with the functions, classes, transforms and
/// extensions registered on `app`.
///
/// Call in synchronous `main` before creating any threads or a Tokio runtime.
pub fn dispatch_with(app: &App) -> Result<bool> {
    dispatch_linked(Some(app))
}

fn dispatch_linked(app: Option<&App>) -> Result<bool> {
    #[cfg(feature = "native-functions")]
    if is_child() {
        let app = app.filter(|app| app.children.is_some()).ok_or_else(|| {
            ServeError::without_source(
                ServeErrorKind::WorkerDispatch,
                "linked children require dispatch_with and App::children",
            )
        })?;
        let registered = app
            .extensions
            .as_ref()
            .ok_or_else(|| {
                ServeError::without_source(
                    ServeErrorKind::Application,
                    "App::children requires RuntimeFloorExtension",
                )
            })?
            .build()
            .map_err(ApplicationWorkerError::configure)?;
        let functions = crate::php_function::register_all(&app.functions)
            .map_err(ApplicationWorkerError::configure)?;
        let classes = crate::php_function::register_classes(&app.classes)
            .map_err(ApplicationWorkerError::configure)?;
        crate::extension::floor::EngineProcess::enter_child(
            registered,
            app.with_transforms(ripht_php_sapi::SapiConfig::new()),
            functions,
            classes,
        );
    }
    if !is_linked_worker() {
        return Ok(false);
    }
    let settings = take_worker_markers()?;
    #[cfg(feature = "native-functions")]
    let held_streams = std::env::var_os(HELD_STREAMS_WORKER_ENV).is_some_and(|value| value == "1");
    crate::process_env::remove_while_single_threaded(&[LINKED_WORKER_ENV, HELD_STREAMS_WORKER_ENV])
        .map_err(ApplicationWorkerError::environment)?;
    let registered = match app.and_then(|app| app.extensions.as_ref()) {
        Some(extensions) => Some(
            extensions
                .build()
                .map_err(ApplicationWorkerError::configure)?,
        ),
        None => None,
    };
    #[cfg(feature = "native-functions")]
    let registered = match held_streams {
        true => Some(with_held_streams(registered).map_err(ApplicationWorkerError::configure)?),
        false => registered,
    };

    let registration = linked_registration(app, registered.as_ref())?;
    if let Some(registered) = registered
        && !registered.linked_natives().is_empty()
    {
        #[cfg(feature = "native-functions")]
        return extension_worker(app, registered, settings, registration).map(|()| true);
        #[cfg(not(feature = "native-functions"))]
        return Err(ApplicationWorkerError::configure(io::Error::other(
            "extensions that run in the worker need the native-functions feature",
        ))
        .into());
    }
    #[cfg(feature = "native-functions")]
    let functions = app.map_or(&[][..], |app| &app.functions);
    #[cfg(feature = "native-functions")]
    let classes = app.map_or(&[][..], |app| &app.classes);
    let worker = PhpWorker::new(move |mut init: LinkedWorkerInit| {
        let php_ini = std::mem::take(&mut init.php_ini);
        init.apply()?;
        let config = linked_worker_config(app, &settings, &php_ini);
        #[cfg(feature = "native-functions")]
        crate::php_function::configure(functions, classes, Some(config))
            .map_err(ApplicationWorkerBootstrapError::TypedRegistration)?;
        #[cfg(not(feature = "native-functions"))]
        configure_worker_engine(config, &Default::default())
            .map_err(ApplicationWorkerBootstrapError::Configure)?;
        ripht_php_sapi::Engine::start()?;
        php_ini::check_known(&php_ini)?;
        Ok::<_, ApplicationWorkerBootstrapError>(WorkerEngine::new(linked_runtime()?))
    });
    let worker = worker
        .drain_on_signal(true)
        .extension_fingerprint(registration.fingerprint);
    worker.serve().map_err(ApplicationWorkerError::worker)?;
    Ok(true)
}

/// A linked worker whose extensions run in it: the runtime floor, duplex
/// endpoints, offload jobs or extension native functions.
#[cfg(feature = "native-functions")]
fn extension_worker(
    app: Option<&App>,
    registered: crate::extension::RegisteredExtensions,
    settings: super::WorkerSettings,
    registration: LinkedRegistration,
) -> Result<()> {
    let process = crate::extension::floor::EngineProcess::enter_linked_worker(registered)
        .map_err(ApplicationWorkerError::configure)?;
    let functions = app.map_or(&[][..], |app| &app.functions);
    let typed =
        crate::php_function::register_all(functions).map_err(ApplicationWorkerError::configure)?;
    let classes = crate::php_function::register_classes(app.map_or(&[][..], |app| &app.classes))
        .map_err(ApplicationWorkerError::configure)?;
    if let Some(boot) = registration.children {
        process
            .fork_boot(boot)
            .map_err(ApplicationWorkerError::configure)?;
    }
    let engine = &process;
    let worker = PhpWorker::new(move |mut init: LinkedWorkerInit| {
        let php_ini = std::mem::take(&mut init.php_ini);
        init.apply()?;
        engine.start_with(
            linked_worker_config(app, &settings, &php_ini),
            typed,
            classes,
        )?;
        php_ini::check_known(&php_ini)?;
        Ok::<_, ApplicationWorkerBootstrapError>(WorkerEngine::new(linked_runtime()?))
    })
    .drain_on_signal(true)
    .extension_fingerprint(registration.fingerprint);
    // Windows has no capability runtime.
    #[cfg(unix)]
    let worker = worker.request_scope(process.capability_scopes());
    let worker = match process.floor() {
        Some(floor) => worker
            .on_ready(floor.worker_ready())
            .after_request(floor.request_reset()),
        None => worker,
    };
    worker.serve().map_err(ApplicationWorkerError::worker)?;
    Ok(())
}

/// The app's extensions with the built-in one that registers
/// `Ripht\Stream\Native\publish`.
#[cfg(feature = "native-functions")]
fn with_held_streams(
    registered: Option<crate::extension::RegisteredExtensions>,
) -> std::result::Result<crate::extension::RegisteredExtensions, crate::extension::ExtensionError> {
    registered
        .unwrap_or_default()
        .with_builtin(crate::extension::held_streams::HeldStreamsExtension)
}

/// The caller-facing error for a linked server that failed to start.
fn linked_start_error(error: ripht_host::ServeError) -> ServeError {
    if let ripht_host::ServeError::Runtime(ripht_host::RuntimeError::ExtensionMismatch { .. }) =
        &error
    {
        return ServeError::with_source(
            ServeErrorKind::Host,
            format!(
                "{error}. Register the same App::function, App::class, App::extensions and App::children, and the same App::transform calls in the same order, in every process before run() or dispatch_with(&app)."
            ),
            error,
        );
    }
    if let ripht_host::ServeError::Runtime(ripht_host::RuntimeError::WorkerStartupFailed(_)) =
        &error
    {
        return ServeError::with_source(ServeErrorKind::WorkerNotReady, error.to_string(), error);
    }
    let cleanup_failed = matches!(
        &error,
        ripht_host::ServeError::Cleanup { .. }
            | ripht_host::ServeError::Runtime(
                ripht_host::RuntimeError::StartupCleanup { .. }
                    | ripht_host::RuntimeError::Cleanup { .. }
            )
    );
    if !cleanup_failed && observed_protocol_failure(&error) {
        return ServeError::with_source(
            ServeErrorKind::WorkerNotReady,
            "PHP worker was not ready: it exited, timed out or wrote to stdout before its handshake. Check the worker's stderr for details.",
            error,
        );
    }
    ServeError::host(error)
}

/// A linked worker boots the child program it announces to the host.
struct LinkedRegistration {
    fingerprint: String,
    #[cfg(feature = "native-functions")]
    children: Option<crate::extension::floor::ForkBoot>,
}

fn linked_registration(
    app: Option<&App>,
    registered: Option<&crate::extension::RegisteredExtensions>,
) -> Result<LinkedRegistration> {
    let mut parts = Vec::new();
    #[cfg(feature = "native-functions")]
    let children = if let Some(app) = app {
        parts.push(crate::php_function::fingerprint(
            &app.functions,
            &app.classes,
        ));
        if let Some(boot) = &app.children {
            if !registered.is_some_and(|set| set.has_floor()) {
                return Err(ServeError::without_source(
                    ServeErrorKind::Application,
                    "App::children requires RuntimeFloorExtension",
                )
                .into());
            }
            let boot = boot.clone().resolve(app.root(), true).map_err(|error| {
                ServeError::without_source(ServeErrorKind::Application, error.to_string())
            })?;
            parts.push(boot.fingerprint());
            Some(boot)
        } else {
            None
        }
    } else {
        None
    };
    #[cfg(feature = "transform")]
    if let Some(app) = app {
        parts.push(crate::transform::fingerprint(&app.transforms));
    }
    #[cfg(not(any(feature = "native-functions", feature = "transform")))]
    let _ = app;
    if let Some(registered) = registered {
        parts.push(crate::extension::fingerprint::worker_fingerprint(
            registered,
        ));
    }
    parts.retain(|part| !part.is_empty());
    Ok(LinkedRegistration {
        fingerprint: parts.join("|"),
        #[cfg(feature = "native-functions")]
        children,
    })
}

#[cfg(test)]
mod start_error_tests {
    use ripht_host::RuntimeError;

    use super::{ServeErrorKind, linked_start_error};

    fn mismatch() -> RuntimeError {
        RuntimeError::ExtensionMismatch {
            expected: "echo@1.0.0;jobs@1.0.0".to_owned(),
            actual: "echo@1.0.0".to_owned(),
        }
    }

    #[test]
    fn a_mismatch_names_both_registrations_and_the_fix() {
        let error = linked_start_error(ripht_host::ServeError::Runtime(mismatch()));
        let text = error.to_string();
        assert_eq!(error.kind(), ServeErrorKind::Host);
        assert!(text.contains("echo@1.0.0;jobs@1.0.0"), "{text}");
        assert!(text.contains("reported \"echo@1.0.0\""), "{text}");
        assert!(
            text.contains(
                "Register the same App::function, App::class, App::extensions and App::children"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_mismatch_with_failed_cleanup_stays_a_cleanup_error() {
        let error = linked_start_error(ripht_host::ServeError::Runtime(
            RuntimeError::StartupCleanup {
                startup: Box::new(mismatch()),
                cleanup: Box::new(RuntimeError::UnexpectedEof),
            },
        ));
        assert_eq!(error.kind(), ServeErrorKind::WorkerCleanup);
    }

    #[test]
    fn a_worker_gone_before_its_init_frame_is_not_ready() {
        let error = linked_start_error(ripht_host::ServeError::Runtime(RuntimeError::Io(
            std::io::Error::from(std::io::ErrorKind::BrokenPipe),
        )));
        assert_eq!(error.kind(), ServeErrorKind::WorkerNotReady);
    }

    #[test]
    fn a_worker_exit_with_failed_cleanup_stays_a_cleanup_error() {
        let error = linked_start_error(ripht_host::ServeError::Runtime(
            RuntimeError::StartupCleanup {
                startup: Box::new(RuntimeError::UnexpectedEof),
                cleanup: Box::new(RuntimeError::UnexpectedEof),
            },
        ));
        assert_eq!(error.kind(), ServeErrorKind::WorkerCleanup);
        assert!(error.to_string().contains("cleanup"), "{error}");
    }
}

/// Rolling workers when watched files change.
#[cfg(feature = "watch")]
mod reload {
    use std::path::{Path, PathBuf};
    use std::sync::mpsc as std_mpsc;
    use std::time::{Duration, Instant};

    use ripht_host::watch::{
        FilesystemEvent, FilesystemKind, FilesystemWatcher, WatchBatcher, WatchChangeKind,
        WatchError, WatchMode,
    };
    use tokio::sync::mpsc;

    use super::super::{ServeError, ServeErrorKind, ServerControl, WorkerCount};
    use crate::{Result, RollRequest};

    const QUIET_WINDOW: Duration = Duration::from_millis(150);
    const LONGEST_BATCH: Duration = Duration::from_secs(1);

    type Event = std::result::Result<FilesystemEvent, WatchError>;

    /// A watcher registered on every path, waiting for the server it rolls.
    pub(super) struct Watch {
        running: Option<Running>,
    }

    struct Running {
        events: mpsc::UnboundedReceiver<Event>,
        /// Dropping it ends the thread that owns the watcher.
        watcher: std_mpsc::Sender<()>,
        request: RollRequest,
    }

    impl Watch {
        /// Registers `paths` before any worker starts, so a missing directory
        /// fails startup.
        pub(super) fn start(
            paths: Vec<PathBuf>,
            root: &Path,
            workers: WorkerCount,
        ) -> Result<Self> {
            if paths.is_empty() {
                return Ok(Self { running: None });
            }
            let paths = paths.into_iter().map(|path| root.join(path)).collect();
            let (events_tx, events) = mpsc::unbounded_channel();
            let (watcher, stop) = std_mpsc::channel();
            let (registered_tx, registered) = std_mpsc::channel();
            std::thread::Builder::new()
                .name("ripht-reload-watch".to_owned())
                .spawn(move || own_watcher(paths, events_tx, &registered_tx, &stop))
                .map_err(ServeError::io)?;
            registered
                .recv()
                .map_err(|_| watch_error("the file watcher stopped before it started"))?
                .map_err(|error| watch_error(error.to_string()))?;
            let request = match workers {
                WorkerCount::Fixed(workers) => RollRequest::default().max_unavailable(workers),
                _ => RollRequest::default(),
            };

            Ok(Self {
                running: Some(Running {
                    events,
                    watcher,
                    request,
                }),
            })
        }

        /// Rolls the server's workers after each batch of changes until it
        /// stops.
        pub(super) fn roll_on_change(self, control: ServerControl) {
            if let Some(running) = self.running {
                tokio::spawn(running.roll_on_change(control));
            }
        }
    }

    impl Running {
        async fn roll_on_change(mut self, control: ServerControl) {
            let mut batcher = WatchBatcher::with_windows(QUIET_WINDOW, LONGEST_BATCH);
            let stopped = control.wait_stopped();
            tokio::pin!(stopped);

            loop {
                let due = batcher.next_deadline();
                tokio::select! {
                    _ = &mut stopped => break,
                    event = self.events.recv() => match event {
                        Some(Ok(event)) => record(&mut batcher, event),
                        Some(Err(error)) => tracing::warn!(
                            target: "ripht::server",
                            event = "server.reload_watch_failed",
                            error = %error,
                            "the file watcher reported an error: {error}"
                        ),
                        None => break,
                    },
                    () = sleep_until(due), if due.is_some() => {
                        batcher.finish();
                        if let Err(error) = control.roll_workers(self.request).await {
                            tracing::warn!(
                                target: "ripht::server",
                                event = "server.roll_failed",
                                error = %error,
                                "PHP workers were not replaced: {error}"
                            );
                        }
                    }
                }
            }
            drop(self.watcher);
        }
    }

    fn record(batcher: &mut WatchBatcher, event: FilesystemEvent) {
        let now = Instant::now();
        if event.rescan {
            batcher.request_rescan(now);
        }
        // Linux reports every open, including a request reading a watched file.
        if event.kind == FilesystemKind::Accessed {
            return;
        }
        for path in event.paths {
            batcher.record(path, WatchChangeKind::Changed, now);
        }
    }

    async fn sleep_until(deadline: Option<Instant>) {
        if let Some(deadline) = deadline {
            tokio::time::sleep_until(deadline.into()).await;
        }
    }

    /// Owns the watcher, which may not leave its thread, until `stop` closes.
    fn own_watcher(
        paths: Vec<PathBuf>,
        events: mpsc::UnboundedSender<Event>,
        registered: &std_mpsc::Sender<std::result::Result<(), WatchError>>,
        stop: &std_mpsc::Receiver<()>,
    ) {
        let watcher = FilesystemWatcher::recommended(move |event| {
            let _ = events.send(event);
        })
        .and_then(|mut watcher| {
            for path in &paths {
                watcher.watch(path, WatchMode::Recursive)?;
            }
            Ok(watcher)
        });
        match watcher {
            Ok(watcher) => {
                let _ = registered.send(Ok(()));
                let _ = stop.recv();
                drop(watcher);
            }
            Err(error) => {
                let _ = registered.send(Err(error));
            }
        }
    }

    fn watch_error(message: impl Into<String>) -> crate::Error {
        ServeError::without_source(ServeErrorKind::Watch, message).into()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_read_is_not_a_change_and_a_write_is() {
            let mut batcher = WatchBatcher::with_windows(QUIET_WINDOW, LONGEST_BATCH);

            record(
                &mut batcher,
                FilesystemEvent::new(
                    FilesystemKind::Accessed,
                    vec![PathBuf::from("routes/web.php")],
                ),
            );
            assert!(batcher.is_empty());

            record(
                &mut batcher,
                FilesystemEvent::new(
                    FilesystemKind::WriteClosed,
                    vec![PathBuf::from("routes/web.php")],
                ),
            );
            assert!(!batcher.is_empty());
        }
    }
}
