//! Embedding a PHP worker pool inside your own axum or Tower HTTP server.
//!
//! When another Rust server already owns the TCP listener, start the pool with
//! [`ServerBuilder::unbound`](crate::ServerBuilder::unbound) and
//! [`ServerBuilder::start_pool`](crate::ServerBuilder::start_pool) to get a
//! [`PhpPool`], then mount [`PhpPool::service`] as a Tower [`Service`] or as
//! the fallback for an axum [`Router`] with [`PhpService::fallback_for`].
//!
//! Serve the router with
//! `into_make_service_with_connect_info::<Connection>()`, which gives PHP
//! `REMOTE_ADDR` and `SERVER_PORT`. Without it, every PHP request fails.

use std::convert::Infallible;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};

use axum::{
    BoxError, Router,
    body::Bytes,
    extract::Request,
    http::StatusCode,
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
};
use tokio::sync::mpsc;
use tower::{Service, ServiceExt};

use crate::{FactSubscriber, RuntimeError, ServerControl, ShutdownOutcome, ShutdownRequest};

/// Cloneable Tower [`Service`] that serves static files and dispatches PHP
/// requests to a [`PhpPool`].
///
/// Obtain one via [`PhpPool::service`]. Once its owning [`PhpPool`] is dropped,
/// every request to this service answers `503 Service Unavailable`.
#[derive(Clone)]
pub struct PhpService(Router);

impl PhpService {
    /// Attaches PHP as the fallback for `router`, handling any path or HTTP
    /// method that `router` does not match.
    ///
    /// Call this *after* adding all of your Rust `.route(...)` handlers so
    /// method mismatches on those paths (such as `POST /api/health` when only
    /// `GET /api/health` is registered in Rust) also fall through to PHP
    /// instead of returning `405 Method Not Allowed`.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use axum::{Router, routing};
    /// use ripht_host::{Connection, PhpPool, ShutdownRequest};
    ///
    /// async fn serve_with_axum(pool: PhpPool) -> Result<(), Box<dyn std::error::Error>> {
    ///     let control = pool.control();
    ///     let rust_routes = Router::new().route("/api/health", routing::get(|| async { "ok" }));
    ///     let app = pool.service().fallback_for(rust_routes);
    ///
    ///     let listener = tokio::net::TcpListener::bind("127.0.0.1:8747").await?;
    ///     axum::serve(
    ///         listener,
    ///         app.into_make_service_with_connect_info::<Connection>(),
    ///     )
    ///     .with_graceful_shutdown(async move {
    ///         let _ = tokio::signal::ctrl_c().await;
    ///         if let Ok(graceful) = ShutdownRequest::graceful().build() {
    ///             let _ = control.request_shutdown(graceful).await;
    ///         }
    ///     })
    ///     .await?;
    ///     pool.wait().await?;
    ///     Ok(())
    /// }
    /// ```
    pub fn fallback_for(self, router: Router) -> Router {
        router
            .fallback_service(self.clone())
            .method_not_allowed_fallback(move |request: Request| {
                let service = self.clone();
                async move {
                    match service.oneshot(request).await {
                        Ok(response) => response,
                        Err(never) => match never {},
                    }
                }
            })
    }
}

impl<B> Service<Request<B>> for PhpService
where
    B: http_body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    type Response = Response;
    type Error = Infallible;
    type Future = <Router as Service<Request<B>>>::Future;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Service::<Request<B>>::poll_ready(&mut self.0, context)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        self.0.call(request)
    }
}

/// Running PHP worker pool without a bound TCP listener, created by
/// [`ServerBuilder::start_pool`](crate::ServerBuilder::start_pool).
///
/// For graceful shutdown inside your own HTTP server (such as axum), do it in
/// two steps:
///
/// 1. Inside your server's graceful-shutdown future, call
///    `pool.control().request_shutdown(ShutdownRequest::graceful().build()?)`
///    so in-flight PHP requests drain and held SSE streams close while the
///    listener stops accepting new connections.
/// 2. After the HTTP server finishes, await [`Self::wait`] to confirm every
///    worker process has exited.
///
/// Dropping `PhpPool` without shutting down first immediately stops its
/// workers and causes any remaining [`PhpService`] clones to answer `503`.
#[must_use]
pub struct PhpPool {
    control: ServerControl,
    service: PhpService,
    startup_facts: Option<FactSubscriber>,
    dropped: Arc<AtomicBool>,
    drop_cleanup: Option<mpsc::UnboundedSender<()>>,
}

impl PhpPool {
    pub(crate) fn new(
        control: ServerControl,
        router: Router,
        startup_facts: FactSubscriber,
    ) -> Self {
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_in_service = Arc::clone(&dropped);
        let router = router.layer(from_fn(move |request: Request, next: Next| {
            let dropped = dropped_in_service.load(Ordering::Acquire);
            async move {
                if dropped {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                } else {
                    next.run(request).await
                }
            }
        }));
        let drop_cleanup = drop_shutdown(&control, "PHP pool dropped");
        Self {
            control,
            service: PhpService(router),
            startup_facts: Some(startup_facts),
            dropped,
            drop_cleanup: Some(drop_cleanup),
        }
    }

    /// Returns a cloneable [`PhpService`] backed by this pool.
    ///
    /// Answers `503 Service Unavailable` once this [`PhpPool`] is dropped.
    #[must_use]
    pub fn service(&self) -> PhpService {
        self.service.clone()
    }

    /// Returns a [`ServerControl`] handle for snapshots, facts, rolling
    /// reloads, live tracing, and shutdown.
    ///
    /// Call `control.request_shutdown(...)` inside your HTTP server's
    /// graceful-shutdown hook so connections and PHP requests drain together.
    #[must_use]
    pub fn control(&self) -> ServerControl {
        self.control.clone()
    }

    /// Returns the [`StreamHub`](crate::StreamHub) for publishing to held SSE
    /// streams granted by this pool.
    ///
    /// Requesting shutdown through [`Self::control`] closes every held stream so
    /// an HTTP server draining open connections does not stall on them.
    #[must_use]
    pub fn streams(&self) -> crate::StreamHub {
        self.control.streams()
    }

    /// Takes the one-shot [`FactSubscriber`] created before workers started so
    /// you can observe initial startup events.
    pub fn take_startup_facts(&mut self) -> Option<FactSubscriber> {
        self.startup_facts.take()
    }

    /// Requests shutdown and waits until every worker process has been reaped.
    ///
    /// # Errors
    ///
    /// Returns a [`RuntimeError`] if shutdown could not start or worker reaping failed.
    pub async fn shutdown(
        mut self,
        request: ShutdownRequest,
    ) -> Result<ShutdownOutcome, RuntimeError> {
        let result = self.control.shutdown(request).await?;
        self.drop_cleanup.take();
        Ok(result)
    }

    /// Waits for a shutdown already triggered via [`Self::control`] to finish
    /// reaping every worker process.
    ///
    /// # Errors
    ///
    /// Returns a [`RuntimeError`] if worker reaping failed or the supervisor stopped unexpectedly.
    pub async fn wait(mut self) -> Result<ShutdownOutcome, RuntimeError> {
        let result = self.control.wait_stopped().await?;
        self.drop_cleanup.take();
        Ok(result)
    }
}

impl Drop for PhpPool {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
        if let Some(cleanup) = self.drop_cleanup.take() {
            let _ = cleanup.send(());
        }
    }
}

pub(crate) fn drop_shutdown(
    control: &ServerControl,
    reason: &'static str,
) -> mpsc::UnboundedSender<()> {
    let (trigger, mut requested) = mpsc::unbounded_channel();
    let control = control.clone();
    tokio::spawn(async move {
        if requested.recv().await.is_some() {
            let _ = control
                .shutdown(ShutdownRequest::forced(Some(reason.to_owned())))
                .await;
        }
    });
    trigger
}
