//! PHP routing and worker lifecycle for a caller-owned listener.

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

/// Routes HTTP requests to a PHP worker pool.
#[derive(Clone)]
pub struct PhpService(Router);

impl PhpService {
    /// Serves PHP when the supplied router has no matching path or method.
    ///
    /// Call after adding the Rust routes. This sets the path fallback and the
    /// method fallback of each route already registered on the supplied router.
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

/// Owns the PHP workers behind a caller-owned HTTP listener.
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

    /// Returns a service that answers 503 after this pool is dropped.
    #[must_use]
    pub fn service(&self) -> PhpService {
        self.service.clone()
    }

    /// Returns lifecycle and observation control for the pool.
    ///
    /// Request pool shutdown from the HTTP server's graceful shutdown
    /// callback so both the HTTP connections and the PHP requests can drain.
    #[must_use]
    pub fn control(&self) -> ServerControl {
        self.control.clone()
    }

    /// Returns the hub that publishes to the pool's held streams.
    ///
    /// Requesting shutdown through [`control`](Self::control) ends every held
    /// stream, so a server waiting for its connections to close isn't held
    /// open by them.
    #[must_use]
    pub fn streams(&self) -> crate::StreamHub {
        self.control.streams()
    }

    /// Takes the subscriber that observed worker startup.
    pub fn take_startup_facts(&mut self) -> Option<FactSubscriber> {
        self.startup_facts.take()
    }

    /// Requests shutdown and waits for the worker processes to be reaped.
    ///
    /// # Errors
    ///
    /// Returns a typed runtime error if shutdown or reaping fails.
    pub async fn shutdown(
        mut self,
        request: ShutdownRequest,
    ) -> Result<ShutdownOutcome, RuntimeError> {
        let result = self.control.shutdown(request).await?;
        self.drop_cleanup.take();
        Ok(result)
    }

    /// Waits for a previously requested shutdown and exact worker reaping.
    ///
    /// # Errors
    ///
    /// Returns a typed runtime error if shutdown or reaping fails.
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
