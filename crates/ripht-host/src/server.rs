//! Generic HTTP listener and worker-pool composition.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinError, JoinHandle};

use crate::host::{ListenerStopReason, startup_cancelled};
use crate::mount::validate_mounts;
use crate::{
    DynamicRequest, FactSubscriber, HostRouterConfig, HostRuntime, RouteMount, RouteMountError,
    RuntimeAdapter, RuntimeError, ServeResolver, ServerControl, ShutdownOutcome, ShutdownRequest,
    TraceSelection, WorkerCommand, host_router, serve_router,
};

type RouterTransform = Box<dyn FnOnce(Router) -> Router + Send + 'static>;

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
        while !*self.finished.borrow_and_update() {
            if self.finished.changed().await.is_err() {
                break;
            }
        }
    }
}

struct ListenerCompletion(watch::Sender<bool>);

impl Drop for ListenerCompletion {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

fn spawn_listener<F>(future: F) -> (JoinHandle<Result<(), RuntimeError>>, ListenerAuthority)
where
    F: Future<Output = Result<(), RuntimeError>> + Send + 'static,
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

/// Complete generic configuration for one PHP HTTP server.
#[must_use]
pub struct ServerBuilder<I, F, A> {
    address: SocketAddr,
    pool: crate::PoolConfig,
    commands: Vec<WorkerCommand>,
    init: I,
    resolver: ServeResolver,
    adapter_factory: F,
    router: HostRouterConfig,
    trace_selection: Option<TraceSelection>,
    mounts: Vec<RouteMount>,
    router_transform: Option<RouterTransform>,
    _adapter: PhantomData<fn() -> A>,
}

impl<I, F, A> ServerBuilder<I, F, A>
where
    I: Clone + Serialize + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Payload: Serialize + Send + Sync + 'static,
    A::Response: Send + 'static,
{
    /// Creates a server from explicit host, worker, routing, and adapter inputs.
    pub fn new(
        address: SocketAddr,
        pool: crate::PoolConfig,
        commands: Vec<WorkerCommand>,
        init: I,
        resolver: ServeResolver,
        adapter_factory: F,
        router: HostRouterConfig,
    ) -> Self {
        Self {
            address,
            pool,
            commands,
            init,
            resolver,
            adapter_factory,
            router,
            trace_selection: None,
            mounts: Vec::new(),
            router_transform: None,
            _adapter: PhantomData,
        }
    }

    /// Selects function traces before the listener accepts traffic.
    pub fn trace_selection(mut self, selection: TraceSelection) -> Self {
        self.trace_selection = Some(selection);

        self
    }

    /// Serves `mount` beside the PHP application.
    ///
    /// May be called any number of times; mounts apply in call order. `start`
    /// refuses the whole set with [`ServeError::RouteMount`] before it binds the
    /// listener or spawns a worker when two mounts overlap by whole leading
    /// segments, when a mount overlaps the status path of the
    /// [`HostRouterConfig`], or when axum panics while nesting a mount's router.
    /// Mounts are applied to the router before any
    /// [`router_transform`](Self::router_transform) runs, so a transform sees
    /// every mounted route.
    pub fn mount(mut self, mount: RouteMount) -> Self {
        self.mounts.push(mount);

        self
    }

    /// Applies an advanced Axum router transformation before serving.
    ///
    /// Only one transformation is kept; a later call replaces an earlier one.
    /// It runs after the host router is built and every [`mount`](Self::mount)
    /// is applied, and after workers start, so a panic inside it is not
    /// converted into a typed error and does not reap those workers. Prefer
    /// [`mount`](Self::mount) to add routes.
    pub fn router_transform<R>(mut self, transform: R) -> Self
    where
        R: FnOnce(Router) -> Router + Send + 'static,
    {
        self.router_transform = Some(Box::new(transform));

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
    /// [`RuntimeError::StartupInterrupted`] when cancelled.
    #[doc(hidden)]
    pub async fn start_with_cancellation(
        self,
        cancellation: watch::Receiver<bool>,
    ) -> Result<RunningServer, ServeError> {
        self.start_inner(Some(cancellation)).await
    }

    async fn start_inner(
        self,
        mut cancellation: Option<watch::Receiver<bool>>,
    ) -> Result<RunningServer, ServeError> {
        validate_mounts(&self.mounts, self.router.status_path()).map_err(ServeError::RouteMount)?;

        let listener =
            TcpListener::bind(self.address)
                .await
                .map_err(|source| ServeError::Bind {
                    address: self.address,
                    source,
                })?;
        let local_address = listener.local_addr().map_err(|source| ServeError::Bind {
            address: self.address,
            source,
        })?;
        let (runtime, startup_facts) = HostRuntime::start_with_facts_inner(
            self.pool,
            self.commands,
            self.init,
            self.resolver,
            cancellation.clone(),
        )
        .await
        .map_err(ServeError::Runtime)?;
        let runtime = Arc::new(runtime);
        let control = runtime.control();

        let configured = tokio::select! {
            biased;
            () = startup_cancelled(cancellation.as_mut()) => Err(RuntimeError::StartupInterrupted),
            result = async {
                if let Some(selection) = self.trace_selection {
                    control.set_trace_selection(selection).await?;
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
        let router = self.mounts.into_iter().fold(router, |router, mount| {
            let (prefix, mounted) = mount.into_parts();

            router.nest(prefix.as_str(), mounted)
        });
        let router = match self.router_transform {
            Some(transform) => transform(router),
            None => router,
        };
        let (listener_stop, listener_stopped) = oneshot::channel();
        let (supervisor_stop, supervisor_stopped) = oneshot::channel();
        control.attach_listener_stop(listener_stop, supervisor_stop);
        let task_control = control.clone();
        let (listener_task, listener_authority) = spawn_listener(async move {
            serve_router(listener, router, async move {
                let _ = listener_stopped.await;
            })
            .await
        });
        let (drop_cleanup, mut drop_cleanup_requested) = mpsc::unbounded_channel();
        let drop_cleanup_control = control.clone();
        tokio::spawn(async move {
            if drop_cleanup_requested.recv().await.is_some() {
                let _ = drop_cleanup_control
                    .shutdown(ShutdownRequest::forced(Some(
                        "running server dropped after lifecycle task failure".to_string(),
                    )))
                    .await;
            }
        });
        let task_listener_authority = listener_authority.clone();
        let task = tokio::spawn(async move {
            let mut listener_task = listener_task;
            let result = tokio::select! {
                biased;
                reason = supervisor_stopped => {
                    match reason {
                        Ok(ListenerStopReason::Control) => {
                            let stopped = task_control.wait_stopped().await;
                            finish_stopped_host(
                                stopped,
                                listener_task,
                                &task_listener_authority,
                            )
                            .await
                        }
                        Ok(ListenerStopReason::Drop) | Err(_) => {
                            let stopped = task_control
                                .shutdown(ShutdownRequest::forced(Some(
                                    "running server dropped".to_string(),
                                )))
                                .await;
                            finish_stopped_host(
                                stopped,
                                listener_task,
                                &task_listener_authority,
                            )
                            .await
                        }
                    }
                }
                stopped = task_control.wait_stopped() => {
                    task_control.stop_listener(ListenerStopReason::Control);
                    finish_stopped_host(stopped, listener_task, &task_listener_authority).await
                }
                listener = &mut listener_task => {
                    finish_listener(listener, &task_control).await
                }
            };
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

/// A running HTTP listener and its exact host-cleanup completion.
pub struct RunningServer {
    local_address: SocketAddr,
    control: ServerControl,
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
    pub fn control(&self) -> ServerControl {
        self.control.clone()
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

async fn finish_listener(
    listener: Result<Result<(), RuntimeError>, JoinError>,
    control: &ServerControl,
) -> Result<ShutdownOutcome, ServeError> {
    let operation = match listener {
        Ok(Ok(())) => ServeError::ListenerStopped,
        Ok(Err(error)) => ServeError::Listener(error),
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

async fn finish_stopped_host(
    stopped: Result<ShutdownOutcome, RuntimeError>,
    listener: JoinHandle<Result<(), RuntimeError>>,
    listener_authority: &ListenerAuthority,
) -> Result<ShutdownOutcome, ServeError> {
    listener_authority.abort();
    let listener = match listener.await {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(ServeError::Listener(error)),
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
    /// The listener address could not be bound or inspected.
    Bind {
        /// Requested listener address.
        address: SocketAddr,
        /// Operating-system socket failure.
        source: std::io::Error,
    },
    /// Worker startup, control, or shutdown failed.
    Runtime(RuntimeError),
    /// The HTTP listener failed.
    Listener(RuntimeError),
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
}

impl fmt::Display for ServeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RouteMount(error) => write!(formatter, "route mounts refused: {error}"),
            Self::Bind { address, source } => {
                write!(formatter, "binding listener {address}: {source}")
            }
            Self::Runtime(error) => write!(formatter, "PHP host runtime failed: {error}"),
            Self::Listener(error) => write!(formatter, "HTTP listener failed: {error}"),
            Self::Cleanup { operation, cleanup } => {
                write!(formatter, "{operation}; host cleanup failed: {cleanup}")
            }
            Self::ListenerTask(error) => write!(formatter, "HTTP listener task stopped: {error}"),
            Self::ListenerStopped => formatter.write_str("HTTP listener stopped unexpectedly"),
        }
    }
}

impl Error for ServeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::RouteMount(error) => Some(error),
            Self::Bind { source, .. } => Some(source),
            Self::Runtime(error) | Self::Listener(error) => Some(error),
            Self::Cleanup { operation, .. } => Some(operation),
            Self::ListenerTask(error) => Some(error),
            Self::ListenerStopped => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use super::*;

    #[tokio::test]
    async fn listener_authority_aborts_and_observes_completion() {
        let (listener, mut authority) = spawn_listener(pending());

        authority.abort_and_wait().await;
        let failure = listener.await.expect_err("listener task must be canceled");

        assert!(failure.is_cancelled());
    }

    #[tokio::test]
    async fn completed_listener_failure_is_paired_with_cleanup_failure() {
        let (listener, authority) = spawn_listener(async { Err(RuntimeError::RequestTimeout) });
        while !authority.abort.is_finished() {
            tokio::task::yield_now().await;
        }

        let failure =
            finish_stopped_host(Err(RuntimeError::SupervisorClosed), listener, &authority)
                .await
                .expect_err("listener and cleanup failures must be reported");

        assert!(matches!(
            failure,
            ServeError::Cleanup {
                operation,
                cleanup: RuntimeError::SupervisorClosed,
            } if matches!(*operation, ServeError::Listener(RuntimeError::RequestTimeout))
        ));
    }
}
