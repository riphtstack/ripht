//! Building and running a complete HTTP + PHP server or an embedded worker pool.
//!
//! [`ServerBuilder`] wires together:
//!
//! - a TCP listener or custom TLS [`Acceptor`](crate::Acceptor) (or no listener
//!   via [`ServerBuilder::unbound`] + [`ServerBuilder::start_pool`]),
//! - a PHP worker pool ([`PoolConfig`](crate::PoolConfig) + [`WorkerCommand`]s),
//! - static/PHP URL resolution ([`ServeResolver`]) and HTTP router settings
//!   ([`HostRouterConfig`]),
//! - optional Rust routes mounted beside PHP ([`RouteMount`]), custom axum
//!   layers ([`ServerBuilder::router_transform`]), shared-state [`HostCalls`],
//!   function tracing ([`TracePatterns`], [`TraceSample`]), and the limits of
//!   client connections ([`ServerBuilder::connection_idle_timeout`],
//!   [`ServerBuilder::write_timeout`]).
//!
//! Calling [`ServerBuilder::start`] returns a [`RunningServer`] that exposes
//! the bound address, [`HostControl`], [`StreamHub`](crate::StreamHub), and
//! graceful shutdown.

use std::convert::Infallible;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::{
    Router,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any_service,
};
use serde::Serialize;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinError, JoinHandle};
use tower::Service;

use crate::FrameBytes;
use crate::host::{ListenerStopReason, startup_canceled};
use crate::mount::{ensure_valid_mounts, panic_message};
use crate::php_service::{PhpPool, drop_shutdown};
use crate::runtime::{ConnectionLimits, serve_connections};
use crate::{
    DynamicRequest, FactSubscriber, HostCalls, HostControl, HostRouterConfig, HostRuntime,
    RouteMount, RouteMountError, RuntimeAdapter, RuntimeError, ServeResolver, ShutdownOutcome,
    ShutdownRequest, TracePatterns, TraceSample, WorkerCommand, host_router,
};
use crate::{ListenerSource, MAX_BODY_BYTES, TransportAcceptor};

/// How long a stopped server waits for the access records of the requests it
/// ended.
const LAST_RECORDS: Duration = Duration::from_secs(1);

type RouterTransform = Box<dyn FnOnce(Router) -> Router + Send + 'static>;

#[derive(Clone, Default)]
struct LatePhp(Arc<OnceLock<Router>>);

impl Service<Request> for LatePhp {
    type Response = Response;
    type Error = Infallible;
    type Future = <Router as Service<Request>>::Future;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request) -> Self::Future {
        match self.0.get() {
            Some(router) => router.clone().call(request),
            None => Router::new()
                .fallback(|| async { StatusCode::SERVICE_UNAVAILABLE.into_response() })
                .call(request),
        }
    }
}

struct StartedRouter<I, P> {
    runtime: Arc<HostRuntime<I, P>>,
    router: Router,
    startup_facts: FactSubscriber,
}

fn nest_mounts(router: Router, mounts: Vec<RouteMount>) -> Router {
    mounts.into_iter().fold(router, |router, mount| {
        let (prefix, mounted) = mount.into_parts();
        router.nest(prefix.as_str(), mounted)
    })
}

#[derive(Clone)]
struct ListenerAuthority {
    abort: AbortHandle,
    finished: watch::Receiver<bool>,
}

impl ListenerAuthority {
    fn abort(&self) {
        self.abort.abort();
    }

    async fn abort_and_wait(&mut self) {
        self.abort();
        self.finished().await;
    }

    async fn finished(&mut self) {
        let _ = self.finished.wait_for(|finished| *finished).await;
    }
}

struct ListenerCompletion(watch::Sender<bool>);

impl Drop for ListenerCompletion {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

fn spawn_listener<F>(future: F) -> (JoinHandle<()>, ListenerAuthority)
where
    F: Future<Output = ()> + Send + 'static,
{
    let (finished, finished_receiver) = watch::channel(false);
    let task = tokio::spawn(async move {
        let _completion = ListenerCompletion(finished);
        future.await
    });
    let authority = ListenerAuthority {
        abort: task.abort_handle(),
        finished: finished_receiver,
    };

    (task, authority)
}

/// Builder for a complete HTTP + PHP server ([`Self::start`]) or a standalone
/// PHP worker pool for your own axum server ([`Self::start_pool`]).
///
/// Validates route mounts, router transforms, and connection limits *before*
/// binding any socket or spawning any PHP worker process.
#[must_use]
pub struct ServerBuilder<I, F, A, L = ()> {
    listener: L,
    php: PhpSetup<I, F, A>,
}

/// What a server and a pool have in common.
struct PhpSetup<I, F, A> {
    pool: crate::PoolConfig,
    commands: Vec<WorkerCommand>,
    init: I,
    resolver: ServeResolver,
    adapter_factory: F,
    router: HostRouterConfig,
    trace_selection: Option<TracePatterns>,
    trace_sample: TraceSample,
    mounts: Vec<RouteMount>,
    host_calls: HostCalls,
    router_transform: Option<RouterTransform>,
    _adapter: PhantomData<fn() -> A>,
}

/// The listener of a [`ServerBuilder`] and what its client connections may do.
///
/// A builder without one starts a pool, which has no connections of its own.
pub struct ServerListener {
    source: ListenerSource,
    acceptor: Option<TransportAcceptor>,
    limits: ConnectionLimits,
    max_connections: Option<NonZeroUsize>,
}

impl<I, F, A> ServerBuilder<I, F, A>
where
    I: Clone + Serialize + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Payload: Serialize + FrameBytes + Send + Sync + 'static,
    A::Response: Send + 'static,
{
    /// Starts building a server that binds `address` and serves static files
    /// and PHP through `pool`, `commands`, `resolver`, `adapter_factory`, and
    /// `router`.
    pub fn new(
        address: SocketAddr,
        pool: crate::PoolConfig,
        commands: Vec<WorkerCommand>,
        init: I,
        resolver: ServeResolver,
        adapter_factory: F,
        router: HostRouterConfig,
    ) -> ServerBuilder<I, F, A, ServerListener> {
        Self::unbound(pool, commands, init, resolver, adapter_factory, router).bind(address)
    }

    /// Starts building an unbound PHP worker pool without a TCP listener.
    ///
    /// Finish with [`Self::start_pool`] to embed [`PhpService`](crate::PhpService)
    /// inside an existing axum or Tower server, or attach a listener with
    /// [`Self::bind`] / [`Self::listener`] and call [`ServerBuilder::start`].
    pub fn unbound(
        pool: crate::PoolConfig,
        commands: Vec<WorkerCommand>,
        init: I,
        resolver: ServeResolver,
        adapter_factory: F,
        router: HostRouterConfig,
    ) -> Self {
        Self {
            listener: (),
            php: PhpSetup {
                pool,
                commands,
                init,
                resolver,
                adapter_factory,
                router,
                trace_selection: None,
                trace_sample: TraceSample::default(),
                mounts: Vec::new(),
                host_calls: HostCalls::default(),
                router_transform: None,
                _adapter: PhantomData,
            },
        }
    }

    /// Sets the TCP address to bind when [`ServerBuilder::start`] runs.
    pub fn bind(self, address: SocketAddr) -> ServerBuilder<I, F, A, ServerListener> {
        self.listener(address)
    }

    /// Supplies either a TCP address to bind or a listener socket you already
    /// bound (such as port `0` or a systemd-inherited socket).
    pub fn listener(
        self,
        listener: impl Into<ListenerSource>,
    ) -> ServerBuilder<I, F, A, ServerListener> {
        ServerBuilder {
            listener: ServerListener {
                source: listener.into(),
                acceptor: None,
                limits: ConnectionLimits::default(),
                max_connections: None,
            },
            php: self.php,
        }
    }

    /// Starts a PHP worker pool without binding an HTTP listener.
    ///
    /// The caller owns HTTP acceptance and requests pool shutdown when it
    /// stops accepting requests. A pool has no connections of its own, so their
    /// settings do not compile here:
    ///
    /// ```compile_fail
    /// # use std::num::NonZeroUsize;
    /// # use ripht_host::{DynamicRequest, RuntimeAdapter, ServerBuilder};
    /// # async fn start<A>(pool: ServerBuilder<(), fn() -> A, A>)
    /// # where A: RuntimeAdapter<DynamicRequest, Payload = ()> + Send + 'static, A::Response: Send + 'static {
    /// pool.max_connections(NonZeroUsize::MIN).start_pool().await;
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns a typed route, worker startup, or trace-delivery failure.
    pub async fn start_pool(mut self) -> Result<PhpPool, ServeError> {
        let prepared = self.php.prepare_router()?;
        let StartedRouter {
            runtime,
            router,
            startup_facts,
        } = self.php.start_router(prepared, None).await?;
        Ok(PhpPool::new(runtime.control(), router, startup_facts))
    }
}

impl<I, F, A> ServerBuilder<I, F, A, ServerListener>
where
    I: Clone + Serialize + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Payload: Serialize + Send + Sync + 'static,
    A::Response: Send + 'static,
{
    /// Wraps every accepted TCP connection with an [`Acceptor`](crate::Acceptor)
    /// (for example TLS termination with `tokio-rustls`) before serving HTTP.
    pub fn acceptor(mut self, acceptor: impl Into<TransportAcceptor>) -> Self {
        self.listener.acceptor = Some(acceptor.into());
        self
    }

    /// Closes a client connection that reads no response bytes for `timeout`
    /// (default: 60 seconds).
    ///
    /// Frees the sockets and [`HeldStreams`](crate::HeldStreams) slots of
    /// clients that stop reading without closing TCP. Every completed write
    /// starts the time anew, and a request that waits for PHP, such as a quiet
    /// event stream, is never closed.
    ///
    /// - A write only waits once the client's and the kernel's socket buffers
    ///   are full; a client that reads less than roughly one socket buffer per
    ///   `timeout` is closed too.
    /// - With a TLS [`Self::acceptor`], a write counts as done when the TLS
    ///   stream accepts the bytes, and a TLS flush still sending after
    ///   `timeout` is closed too.
    /// - An HTTP/2 connection closes with all of its streams, once every open
    ///   one waits for the client to make room. A client that reads one stream
    ///   keeps the others, and so does an open WebSocket.
    /// - Each close logs once at `info` with `event = "connection.write_timeout"`.
    ///
    /// [`Self::start`] rejects a zero duration or clock overflow with
    /// [`ServeError::WriteTimeout`] before binding the listener.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.listener.limits.write_timeout = timeout;
        self
    }

    /// Closes a client connection that has had no open request for `timeout`
    /// (default: 75 seconds).
    ///
    /// Covers a client that sends nothing, one that never completes a request's
    /// headers, and a kept-alive connection between requests. An open request
    /// or event stream is never idle, however long it takes. An HTTP/2
    /// connection whose only open streams are WebSockets takes no more requests
    /// and closes with the last of them.
    ///
    /// [`Self::start`] rejects a zero duration or clock overflow with
    /// [`ServeError::ConnectionIdleTimeout`] before binding the listener.
    pub fn connection_idle_timeout(mut self, timeout: Duration) -> Self {
        self.listener.limits.idle_timeout = timeout;
        self
    }

    /// Sets the maximum number of concurrent client connections, including held
    /// streams. Defaults to `1024`, plus one slot for each held stream the
    /// server allows ([`HeldStreams::max_streams`](crate::HeldStreams::max_streams)).
    ///
    /// Counts connections still in their TLS handshake and ones upgraded to
    /// another protocol. When all places are taken, the connection idle longest
    /// is closed for the next client; while none is idle, new clients wait in
    /// the operating system's queue.
    ///
    /// Logs once at `warn` with `event = "connection.limit_reached"` when the
    /// places run out.
    ///
    /// On Unix, [`Self::start`] raises the process's soft limit of open files to
    /// three for each connection plus 256, within its hard limit. If that is too
    /// low, fewer connections are open at once, and one `warn` with
    /// `event = "connection.limit_lowered"` says how many. PHP workers and other
    /// programs the server starts get the limit from before.
    pub fn max_connections(mut self, connections: NonZeroUsize) -> Self {
        self.listener.max_connections = Some(connections);
        self
    }

    /// Validates mounts, binds the listener, starts workers, applies tracing,
    /// and accepts traffic.
    ///
    /// Every [`mount`](Self::mount) is validated first, before the listener
    /// binds and before any worker starts. Validation nests each mounted router
    /// into a scratch router and converts an axum panic into
    /// [`RouteMountError::Nesting`]. Under `panic = "abort"` that panic cannot
    /// be caught and the process aborts; the default panic hook also prints the
    /// panic message to standard error before the typed error returns.
    ///
    /// Listener binding completes before any worker starts. A trace-selection
    /// failure waits for exact worker cleanup before returning.
    ///
    /// # Errors
    ///
    /// Returns a typed mount, bind, runtime, trace-delivery, or cleanup failure.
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
    /// [`RuntimeError::StartupInterrupted`] when canceled.
    #[doc(hidden)]
    pub async fn start_with_cancellation(
        self,
        cancellation: watch::Receiver<bool>,
    ) -> Result<RunningServer, ServeError> {
        self.start_inner(Some(cancellation)).await
    }

    async fn start_inner(
        self,
        cancellation: Option<watch::Receiver<bool>>,
    ) -> Result<RunningServer, ServeError> {
        let Self { listener, mut php } = self;
        let prepared = php.prepare_router()?;
        let mut limits = listener.limits;

        limits.ensure_valid()?;
        limits.max_connections = listener
            .max_connections
            .map_or_else(
                || limits.max_connections + php.router.stream_limit(),
                NonZeroUsize::get,
            )
            .min(Semaphore::MAX_PERMITS);

        let limits = limits.fit_open_files();
        let grace = php.pool.shutdown_grace();
        let acceptor = listener.acceptor;
        let (listener, local_address) = listener.source.open().await?;
        let StartedRouter {
            runtime,
            router,
            startup_facts,
        } = php.start_router(prepared, cancellation).await?;
        let control = runtime.control();
        let (listener_stop, listener_stopped) = oneshot::channel();
        let (supervisor_stop, supervisor_stopped) = oneshot::channel();
        control.attach_listener_stop(listener_stop, supervisor_stop);
        let task_control = control.clone();
        let (listener_task, listener_authority) = spawn_listener(async move {
            let shutdown = async move {
                let _ = listener_stopped.await;
            };

            serve_connections(listener, router, acceptor, limits, shutdown).await;
        });
        let drop_cleanup = drop_shutdown(
            &control,
            "running server dropped after lifecycle task failure",
        );
        let mut listener = listener_authority.clone();
        let task = tokio::spawn(async move {
            let workers = task_control.wait_stopped();
            let stopped = match first_exit(supervisor_stopped, workers, listener.finished()).await {
                ServerExit::Asked(ListenerStopReason::Control) => {
                    Some(task_control.wait_stopped().await)
                }
                ServerExit::Asked(ListenerStopReason::Drop) => {
                    let request =
                        ShutdownRequest::forced(Some("running server dropped".to_string()));

                    Some(task_control.shutdown(request).await)
                }
                ServerExit::Workers(stopped) => {
                    task_control.stop_listener(ListenerStopReason::Control);

                    Some(stopped)
                }
                ServerExit::Listener => None,
            };
            let result = match stopped {
                Some(stopped) => {
                    let deadline = task_control.drain().deadline(grace);

                    finish_stopped_host(stopped, listener_task, deadline).await
                }
                None => finish_listener(listener_task.await, &task_control).await,
            };
            let recorded = task_control.drain().all_recorded();
            let _ = tokio::time::timeout(LAST_RECORDS, recorded).await;

            drop(runtime);

            result
        });

        Ok(RunningServer {
            local_address,
            control,
            startup_facts: Some(startup_facts),
            listener_authority,
            drop_cleanup: Some(drop_cleanup),
            task: Some(task),
        })
    }
}

impl<I, F, A, L> ServerBuilder<I, F, A, L>
where
    I: Clone + Serialize + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Payload: Serialize + Send + Sync + 'static,
    A::Response: Send + 'static,
{
    /// Sets initial PHP function trace patterns before the server accepts its
    /// first request.
    ///
    /// Patterns can later be changed live via
    /// [`HostControl::set_trace_patterns`].
    pub fn trace_patterns(mut self, patterns: TracePatterns) -> Self {
        self.php.trace_selection = Some(patterns);

        self
    }

    /// Chooses which requests traced workers record (every request by default).
    ///
    /// Unsampled requests run untraced on any available worker without waiting.
    pub fn trace_sample(mut self, sample: TraceSample) -> Self {
        self.php.trace_sample = sample;

        self
    }

    /// Mounts a Rust axum [`RouteMount`] under its URL prefix beside PHP.
    ///
    /// May be called multiple times. [`ServerBuilder::start`] and
    /// [`ServerBuilder::start_pool`] validate every mount before binding or
    /// starting workers, returning [`ServeError::RouteMount`] if two prefixes
    /// overlap, if a prefix overlaps [`HostRouterConfig::status_path`], or if
    /// axum rejects nesting. Mounts are attached before
    /// [`Self::router_transform`] runs.
    pub fn mount(mut self, mount: RouteMount) -> Self {
        self.php.mounts.push(mount);

        self
    }

    /// Registers async Rust [`HostCalls`] handlers callable from PHP scripts
    /// running in any worker.
    ///
    /// May be called multiple times; later handlers with the same name replace
    /// earlier ones. Unregistered names fail in PHP with `unknown_call`.
    pub fn host_calls(mut self, calls: HostCalls) -> Self {
        self.php.host_calls.extend(calls);

        self
    }

    /// Customizes the axum `Router` (adding routes or Tower middleware layers)
    /// before the listener binds or PHP workers start.
    ///
    /// Only the last transformation is kept. The closure receives the router
    /// with PHP as its fallback, the optional status route, and all
    /// [`Self::mount`] routes already attached; middleware layers added here
    /// wrap PHP responses too. If the closure panics (with unwinding enabled),
    /// startup returns [`ServeError::RouterTransform`] before anything binds.
    pub fn router_transform<R>(mut self, transform: R) -> Self
    where
        R: FnOnce(Router) -> Router + Send + 'static,
    {
        self.php.router_transform = Some(Box::new(transform));

        self
    }
}

impl<I, F, A> PhpSetup<I, F, A>
where
    I: Clone + Serialize + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Payload: Serialize + Send + Sync + 'static,
    A::Response: Send + 'static,
{
    fn prepare_router(&mut self) -> Result<Option<(Router, LatePhp)>, ServeError> {
        if self.router.request_body_timeout.is_zero() {
            return Err(ServeError::RequestBodyTimeout);
        }
        if self.router.request_body_limit > MAX_BODY_BYTES {
            return Err(ServeError::RequestBodyLimit(self.router.request_body_limit));
        }
        if self.router.response_buffer_limit > MAX_BODY_BYTES {
            return Err(ServeError::ResponseBufferLimit(
                self.router.response_buffer_limit,
            ));
        }
        ensure_valid_mounts(&self.mounts, self.router.status_path())
            .map_err(ServeError::RouteMount)?;

        let Some(transform) = self.router_transform.take() else {
            return Ok(None);
        };
        let late = LatePhp::default();
        let mut router = Router::new().fallback_service(late.clone());
        if let Some(path) = self.router.status_path() {
            router = router.route(path, any_service(late.clone()));
        }
        let router = nest_mounts(router, std::mem::take(&mut self.mounts));
        let transformed =
            catch_unwind(AssertUnwindSafe(|| transform(router))).map_err(|panic| {
                ServeError::RouterTransform {
                    message: panic_message(panic),
                }
            })?;
        Ok(Some((transformed, late)))
    }

    async fn start_router(
        self,
        prepared: Option<(Router, LatePhp)>,
        mut cancellation: Option<watch::Receiver<bool>>,
    ) -> Result<StartedRouter<I, A::Payload>, ServeError> {
        let (mut runtime, startup_facts) = HostRuntime::start_with_facts_inner(
            self.pool,
            self.commands,
            self.init,
            self.resolver,
            self.host_calls,
            cancellation.clone(),
        )
        .await
        .map_err(ServeError::Runtime)?;
        runtime.set_trace_sample(self.trace_sample);
        let runtime = Arc::new(runtime);
        let control = runtime.control();

        let configured = tokio::select! {
            biased;
            () = startup_canceled(cancellation.as_mut()) => Err(RuntimeError::StartupInterrupted),
            result = async {
                if let Some(selection) = self.trace_selection {
                    control.set_trace_patterns(selection).await?;
                }
                Ok(())
            } => result,
        };
        if let Err(operation) = configured {
            let reason = match operation {
                RuntimeError::StartupInterrupted => "server startup interrupted",
                _ => "trace selection failed during startup",
            };
            let cleanup = control
                .shutdown(ShutdownRequest::forced(Some(reason.to_owned())))
                .await;

            return match cleanup {
                Ok(_) => Err(ServeError::Runtime(operation)),
                Err(cleanup) => Err(ServeError::Cleanup {
                    operation: Box::new(ServeError::Runtime(operation)),
                    cleanup,
                }),
            };
        }

        let router = host_router(Arc::clone(&runtime), self.adapter_factory, self.router);
        let router = match prepared {
            Some((outer, late)) => {
                let initialized = late.0.set(router);
                debug_assert!(initialized.is_ok(), "PHP fallback initialized twice");
                outer
            }
            None => nest_mounts(router, self.mounts),
        };
        Ok(StartedRouter {
            runtime,
            router,
            startup_facts,
        })
    }
}

/// Handle to a running HTTP + PHP server returned by [`ServerBuilder::start`].
///
/// Call [`Self::shutdown`] (or trigger shutdown through [`Self::control`] and
/// await [`Self::wait`]) before exiting so in-flight PHP requests drain and
/// every worker process is cleanly reaped. Dropping `RunningServer` without
/// shutting down first immediately stops accepting connections and force-stops
/// workers in the background.
pub struct RunningServer {
    local_address: SocketAddr,
    control: HostControl,
    startup_facts: Option<FactSubscriber>,
    listener_authority: ListenerAuthority,
    drop_cleanup: Option<mpsc::UnboundedSender<()>>,
    task: Option<JoinHandle<Result<ShutdownOutcome, ServeError>>>,
}

impl RunningServer {
    /// Returns the address selected by the bound listener.
    #[must_use]
    pub fn local_address(&self) -> SocketAddr {
        self.local_address
    }

    /// Returns payload-independent observation and lifecycle authority.
    #[must_use]
    pub fn control(&self) -> HostControl {
        self.control.clone()
    }

    /// Returns the hub that publishes to this server's held streams.
    ///
    /// Streams are held only when the router configuration enables them with
    /// [`HostRouterConfig::held_streams`]; until then every publish returns `0`.
    #[must_use]
    pub fn streams(&self) -> crate::StreamHub {
        self.control.streams()
    }

    /// Takes the subscriber that observed worker startup facts.
    ///
    /// Later subscriptions begin at their subscription point and cannot replay
    /// these facts.
    pub fn take_startup_facts(&mut self) -> Option<FactSubscriber> {
        self.startup_facts.take()
    }

    /// Stops accepting traffic, requests shutdown, and waits for exact reaping.
    ///
    /// # Errors
    ///
    /// Returns a typed shutdown, listener, cleanup, or listener-task failure.
    pub async fn shutdown(
        mut self,
        request: ShutdownRequest,
    ) -> Result<ShutdownOutcome, ServeError> {
        self.control
            .request_shutdown(request)
            .await
            .map_err(ServeError::Runtime)?;
        self.join().await
    }

    /// Waits for shutdown requested through any control handle.
    ///
    /// # Errors
    ///
    /// Returns a typed listener, cleanup, or listener-task failure.
    pub async fn wait(mut self) -> Result<ShutdownOutcome, ServeError> {
        self.join().await
    }

    async fn join(&mut self) -> Result<ShutdownOutcome, ServeError> {
        let result = self
            .task
            .as_mut()
            .expect("running server completion task")
            .await;

        match result {
            Ok(result) => {
                self.task.take();
                self.drop_cleanup.take();
                result
            }
            Err(operation) => {
                let operation = ServeError::ListenerTask(operation);
                self.listener_authority.abort_and_wait().await;
                let result = match self
                    .control
                    .shutdown(ShutdownRequest::forced(Some(
                        "server lifecycle task failed".to_string(),
                    )))
                    .await
                {
                    Ok(_) => Err(operation),
                    Err(cleanup) => Err(ServeError::Cleanup {
                        operation: Box::new(operation),
                        cleanup,
                    }),
                };
                self.task.take();
                self.drop_cleanup.take();
                result
            }
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if let Some(drop_cleanup) = self.drop_cleanup.take() {
            self.control.stop_listener(ListenerStopReason::Drop);
            self.listener_authority.abort();
            let _ = drop_cleanup.send(());
        }
    }
}

/// What a running server exits with.
enum ServerExit {
    /// A stop that was asked for.
    Asked(ListenerStopReason),
    Workers(Result<ShutdownOutcome, RuntimeError>),
    Listener,
}

async fn first_exit(
    mut asked: oneshot::Receiver<ListenerStopReason>,
    workers: impl Future<Output = Result<ShutdownOutcome, RuntimeError>>,
    listener: impl Future<Output = ()>,
) -> ServerExit {
    tokio::select! {
        biased;
        reason = &mut asked => ServerExit::Asked(reason.unwrap_or(ListenerStopReason::Drop)),
        stopped = workers => ServerExit::Workers(stopped),
        // The stop may have been asked for since the look above.
        () = listener => asked.try_recv().map_or(ServerExit::Listener, ServerExit::Asked),
    }
}

async fn finish_listener(
    listener: Result<(), JoinError>,
    control: &HostControl,
) -> Result<ShutdownOutcome, ServeError> {
    let operation = match listener {
        Ok(()) => ServeError::ListenerStopped,
        Err(error) => ServeError::ListenerTask(error),
    };
    let cleanup = control
        .shutdown(ShutdownRequest::forced(Some(
            "HTTP listener stopped before host shutdown".to_string(),
        )))
        .await;

    match cleanup {
        Ok(_) => Err(operation),
        Err(cleanup) => Err(ServeError::Cleanup {
            operation: Box::new(operation),
            cleanup,
        }),
    }
}

/// Lets the listener send the responses still under way until `deadline`
/// completes.
async fn finish_stopped_host(
    stopped: Result<ShutdownOutcome, RuntimeError>,
    mut listener: JoinHandle<()>,
    deadline: impl Future<Output = ()>,
) -> Result<ShutdownOutcome, ServeError> {
    let finished = tokio::select! {
        biased;
        finished = &mut listener => finished,
        () = deadline => {
            listener.abort();
            listener.await
        }
    };
    let listener = match finished {
        Ok(()) => None,
        Err(error) if error.is_cancelled() => None,
        Err(error) => Some(ServeError::ListenerTask(error)),
    };

    match (listener, stopped) {
        (None, Ok(stopped)) => Ok(stopped),
        (Some(operation), Ok(_)) => Err(operation),
        (None, Err(error)) => Err(ServeError::Runtime(error)),
        (Some(operation), Err(cleanup)) => Err(ServeError::Cleanup {
            operation: Box::new(operation),
            cleanup,
        }),
    }
}

/// Failure to bind, start, serve, or stop one server.
#[derive(Debug)]
#[non_exhaustive]
pub enum ServeError {
    /// The route mounts were refused before anything was bound or started.
    RouteMount(RouteMountError),
    /// The axum router transformation panicked before the listener bound.
    RouterTransform {
        /// Panic text.
        message: String,
    },
    /// The listener address could not be bound or inspected.
    Bind {
        /// Requested listener address.
        address: SocketAddr,
        /// Operating-system socket failure.
        source: std::io::Error,
    },
    /// A caller-provided socket could not be adopted.
    ProvidedListener(std::io::Error),
    /// Worker startup, control, or shutdown failed.
    Runtime(RuntimeError),
    /// The operation and its required cleanup both failed.
    Cleanup {
        /// Original operation failure.
        operation: Box<ServeError>,
        /// Exact-reaping failure.
        cleanup: RuntimeError,
    },
    /// The listener task stopped without returning its typed result.
    ListenerTask(JoinError),
    /// The listener ended before host shutdown was requested.
    ListenerStopped,
    /// The write timeout is zero or too long for the timer.
    WriteTimeout(Duration),
    /// The connection idle timeout is zero or too long for the timer.
    ConnectionIdleTimeout(Duration),
    /// The request body timeout is zero.
    RequestBodyTimeout,
    /// The request body limit is over [`MAX_BODY_BYTES`].
    RequestBodyLimit(NonZeroUsize),
    /// The response buffer limit is over [`MAX_BODY_BYTES`].
    ResponseBufferLimit(NonZeroUsize),
}

impl fmt::Display for ServeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RouteMount(error) => write!(formatter, "route mounts refused: {error}"),
            Self::RouterTransform { message } => {
                write!(formatter, "router transform failed: {message}")
            }
            Self::Bind { address, source } => {
                write!(formatter, "binding listener {address}: {source}")
            }
            Self::ProvidedListener(error) => write!(formatter, "adopting caller listener: {error}"),
            Self::Runtime(error) => write!(formatter, "PHP host runtime failed: {error}"),
            Self::Cleanup { operation, cleanup } => {
                write!(formatter, "{operation}; host cleanup failed: {cleanup}")
            }
            Self::ListenerTask(error) => write!(formatter, "HTTP listener task stopped: {error}"),
            Self::ListenerStopped => formatter.write_str("HTTP listener stopped unexpectedly"),
            Self::WriteTimeout(timeout) => write!(
                formatter,
                "write timeout {timeout:?} must be greater than zero and short enough for the timer"
            ),
            Self::ConnectionIdleTimeout(timeout) => write!(
                formatter,
                "connection idle timeout {timeout:?} must be greater than zero and short enough for the timer"
            ),
            Self::RequestBodyTimeout => {
                formatter.write_str("request body timeout must be greater than zero")
            }
            Self::RequestBodyLimit(limit) => {
                write!(
                    formatter,
                    "request body limit must be {}M or less, not {limit}",
                    MAX_BODY_BYTES.get() >> 20
                )
            }
            Self::ResponseBufferLimit(limit) => {
                write!(
                    formatter,
                    "response buffer limit must be {}M or less, not {limit}",
                    MAX_BODY_BYTES.get() >> 20
                )
            }
        }
    }
}

impl Error for ServeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::RouteMount(error) => error.source(),
            Self::Bind { source, .. } | Self::ProvidedListener(source) => source.source(),
            Self::Runtime(error) => error.source(),
            Self::Cleanup { operation, .. } => operation.source(),
            Self::ListenerTask(error) => error.source(),
            Self::RouterTransform { .. }
            | Self::ListenerStopped
            | Self::WriteTimeout(_)
            | Self::ConnectionIdleTimeout(_)
            | Self::RequestBodyTimeout
            | Self::RequestBodyLimit(_)
            | Self::ResponseBufferLimit(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::time::Instant;

    use super::*;
    use crate::host::{Drain, MaintenanceWake};

    #[tokio::test]
    async fn a_serve_error_prints_its_cause_once() {
        let full = || std::io::Error::other("the disk is full");
        let bind = || ServeError::Bind {
            address: ([127, 0, 0, 1], 80).into(),
            source: full(),
        };
        let nesting = RouteMountError::Nesting {
            prefix: crate::MountPrefix::new("/api").expect("a prefix"),
            message: "the disk is full".to_owned(),
        };
        let task = tokio::spawn(async { panic!("the disk is full") });

        for error in [
            ServeError::RouteMount(nesting),
            bind(),
            ServeError::ProvidedListener(full()),
            ServeError::Runtime(RuntimeError::Io(full())),
            ServeError::Cleanup {
                operation: Box::new(bind()),
                cleanup: RuntimeError::UnexpectedEof,
            },
            ServeError::ListenerTask(task.await.expect_err("the task panicked")),
        ] {
            assert!(error.to_string().contains("the disk is full"), "{error}");
            assert!(error.source().is_none(), "{error}");
        }
    }

    #[tokio::test]
    async fn listener_authority_aborts_and_observes_completion() {
        let (listener, mut authority) = spawn_listener(pending());

        authority.abort_and_wait().await;
        let failure = listener.await.expect_err("listener task must be canceled");

        assert!(failure.is_cancelled());
    }

    #[tokio::test]
    async fn a_listener_ends_by_itself_only_if_nobody_asked_for_a_stop() {
        for reason in [
            None,
            Some(ListenerStopReason::Control),
            Some(ListenerStopReason::Drop),
        ] {
            let (ask, asked) = oneshot::channel();
            let workers = async {
                match reason {
                    Some(reason) => ask.send(reason).expect("a server that listens"),
                    None => drop(ask),
                }
                pending().await
            };
            let exit = first_exit(asked, workers, async {}).await;

            assert_eq!(
                match exit {
                    ServerExit::Asked(reason) => Some(reason),
                    ServerExit::Listener => None,
                    ServerExit::Workers(_) => panic!("the workers still run"),
                },
                reason
            );
        }
    }

    #[tokio::test]
    async fn completed_listener_failure_is_paired_with_cleanup_failure() {
        let (listener, _) = spawn_listener(async { panic!("a connection's task") });

        let failure = finish_stopped_host(Err(RuntimeError::SupervisorClosed), listener, pending())
            .await
            .expect_err("listener and cleanup failures must be reported");

        assert!(matches!(
            failure,
            ServeError::Cleanup {
                operation,
                cleanup: RuntimeError::SupervisorClosed,
            } if matches!(*operation, ServeError::ListenerTask(_))
        ));
    }

    const SECOND: Duration = Duration::from_secs(1);

    /// How long a stop waits for a listener that needs `response_time` for its
    /// last responses, and whether the listener ended by itself.
    async fn stop_listener(drain: &Drain, response_time: Duration) -> (Duration, bool) {
        let (ended, ends_itself) = oneshot::channel();
        let (listener, _) = spawn_listener(async move {
            tokio::time::sleep(response_time).await;
            let _ = ended.send(());
        });
        let started = Instant::now();
        let stopped = Err(RuntimeError::SupervisorClosed);

        finish_stopped_host(stopped, listener, drain.deadline(SECOND * 30))
            .await
            .expect_err("the host's own failure");

        (started.elapsed(), ends_itself.await.is_ok())
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_waits_for_the_last_answers_until_its_deadline() {
        let drain = Drain::new(MaintenanceWake::channel().0);

        assert_eq!(
            stop_listener(&drain, SECOND * 60).await,
            (SECOND * 30, false),
            "no deadline"
        );

        drain.end_by(Some(Instant::now() + SECOND * 10));

        assert_eq!(stop_listener(&drain, SECOND * 2).await, (SECOND * 2, true));
        assert_eq!(
            stop_listener(&drain, SECOND * 60).await,
            (SECOND * 8, false)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_stop_moves_the_deadline() {
        let drain = Drain::new(MaintenanceWake::channel().0);

        drain.end_by(Some(Instant::now() + SECOND * 10));

        let (waited, ()) = tokio::join!(stop_listener(&drain, SECOND * 60), async {
            tokio::time::sleep(SECOND).await;
            drain.end_by(Some(Instant::now()));
        });

        assert_eq!(waited, (SECOND, false));
    }
}
