//! HTTP routing, static file serving, and PHP response streaming.
//!
//! - [`host_router`] builds an axum `Router` that serves static files directly
//!   from disk and dispatches PHP requests to a [`HostRuntime`](crate::HostRuntime).
//! - [`HostRouterConfig`] sets request/response size limits, an optional
//!   status endpoint, and held Server-Sent Events streams.
//! - [`static_response`] streams a resolved [`StaticPlan`] with `ETag`,
//!   `Last-Modified`, byte ranges, and precompressed `.br`/`.gz`/`.zst`
//!   support.
//! - [`Connection`] carries client/local socket addresses and TLS status into
//!   request handlers so PHP receives `REMOTE_ADDR`, `SERVER_PORT`, and `HTTPS`.

use std::fmt;
use std::fs::Metadata;
use std::io;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Component, Path};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, State};
use axum::http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, ALLOW, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, DATE, ETAG, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE,
    IF_UNMODIFIED_SINCE, LAST_MODIFIED, LOCATION, RANGE, RETRY_AFTER, TRAILER, TRANSFER_ENCODING,
    VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, Version};
use axum::response::Response;
use axum::serve::IncomingStream;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use http_body::{Body as HttpBody, Frame as HttpFrame, SizeHint};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use http_range::{HttpRange, HttpRangeParseError};
use serde::Serialize;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::io::ReaderStream;

use crate::access::{AccessObserver, ObservedBody};
use crate::host::{DispatchOrigin, OwnedDispatch};
use crate::resolver::StaticSource;
use crate::runtime::NoDelayTcpListener;
use crate::stream::{HeldStreams, Hold, HoldAttempt, HoldPermit, StreamHub, is_channel};
use crate::write_deadline::WriteDeadlineListener;
use crate::{
    AdmissionError, HostSnapshot, PhpPlan, RequestRoute, RouterDecline, RuntimeAdapter,
    RuntimeError, ServePlan, ServeRequest, SharedHostRuntime, StaticPlan, SymlinkPolicy,
};
use ripht_php_protocol::{DEFAULT_RESPONSE_BUFFER_LIMIT, WorkerControlAction, WorkerResponseFrame};

const STREAM_CHUNK_SIZE: usize = 64 * 1024;
/// The response header that grants a held stream.
const RIPHT_STREAM: &str = "ripht-stream";
/// Custom JSON renderer for the host's built-in status endpoint.
///
/// Passed to [`HostRouterConfig::status_body`] when you want the status route
/// to return a custom JSON shape while still letting the host serve it without
/// consuming a worker slot or admission permit.
pub type StatusBody = Arc<dyn Fn(&HostSnapshot) -> serde_json::Value + Send + Sync>;

/// HTTP router settings for [`host_router`] and [`ServerBuilder`](crate::ServerBuilder).
///
/// Controls:
///
/// - Maximum incoming request body size (required by [`Self::new`]).
/// - Per-response and aggregate memory limits for buffered PHP responses
///   (default 128 MiB).
/// - Optional built-in status endpoint ([`Self::status_route`], [`Self::status_body`]).
/// - Optional held Server-Sent Events streams ([`Self::held_streams`]).
///
/// # Examples
///
/// ```
/// use std::num::NonZeroUsize;
/// use ripht_host::{HeldStreams, HostRouterConfig};
///
/// let config = HostRouterConfig::new(NonZeroUsize::new(8 * 1024 * 1024).expect("8 MiB"))
///     .status_route("/_ripht/status")?
///     .held_streams(HeldStreams::default());
///
/// assert_eq!(config.status_path(), Some("/_ripht/status"));
/// # Ok::<(), ripht_host::HostRouterConfigError>(())
/// ```
#[derive(Clone)]
pub struct HostRouterConfig {
    body_limit: NonZeroUsize,
    response_buffer_limit: NonZeroUsize,
    response_buffer_budget: Option<NonZeroUsize>,
    status_path: Option<String>,
    status_body: Option<StatusBody>,
    held_streams: Option<HeldStreams>,
}

impl std::fmt::Debug for HostRouterConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostRouterConfig")
            .field("body_limit", &self.body_limit)
            .field("response_buffer_limit", &self.response_buffer_limit)
            .field("response_buffer_budget", &self.response_buffer_budget)
            .field("status_path", &self.status_path)
            .field("status_body", &self.status_body.as_ref().map(|_| "custom"))
            .field("held_streams", &self.held_streams)
            .finish()
    }
}

impl HostRouterConfig {
    /// Creates router settings with a maximum request-body size (`body_limit`)
    /// and a default 128 MiB limit and aggregate budget for buffered PHP responses.
    pub fn new(body_limit: NonZeroUsize) -> Self {
        Self {
            body_limit,
            response_buffer_limit: NonZeroUsize::new(DEFAULT_RESPONSE_BUFFER_LIMIT)
                .expect("default response buffer limit"),
            response_buffer_budget: None,
            status_path: None,
            status_body: None,
            held_streams: None,
        }
    }

    /// Sets the maximum buffered body size in bytes for a single non-streaming
    /// PHP response (default 128 MiB).
    ///
    /// Responses with `Content-Type: text/event-stream` stream directly and are
    /// not buffered against this limit.
    pub fn response_buffer_limit(mut self, limit: NonZeroUsize) -> Self {
        self.response_buffer_limit = limit;
        self
    }

    /// Sets the total byte budget shared across all concurrently buffered
    /// non-streaming PHP responses handled by this router.
    ///
    /// Defaults to the value set by [`Self::response_buffer_limit`]. Does not
    /// count SSE streams or memory inside PHP worker processes. Requests that
    /// exceed the budget receive `503 Service Unavailable`.
    pub fn response_buffer_budget(mut self, budget: NonZeroUsize) -> Self {
        self.response_buffer_budget = Some(budget);
        self
    }

    /// Enables held Server-Sent Events streams with the given [`HeldStreams`] limits.
    ///
    /// A PHP script grants a held stream by responding `200 OK` with
    /// `Content-Type: text/event-stream` and a single `Ripht-Stream: <channel>`
    /// header. The host sends anything PHP echoed first, frees the PHP worker
    /// as soon as the script exits, and keeps the HTTP connection open, writing
    /// every event published on `<channel>` from PHP (`Ripht\Stream\Native\publish`)
    /// or Rust ([`StreamHub::publish`](crate::StreamHub::publish)).
    ///
    /// The `Ripht-Stream` header is always stripped before reaching the client.
    /// A grant is ignored (logged at `warn`, treated as an ordinary SSE stream)
    /// if the response has multiple `Ripht-Stream` headers, an invalid channel
    /// name, or a `Content-Encoding` other than `identity`. Non-`200` statuses,
    /// non-SSE content types, and `HEAD` requests are never held.
    ///
    /// When `max_streams` is already reached, the grant is replaced with
    /// `503 Service Unavailable` and `Retry-After: 5`, and counted in
    /// [`HostSnapshot::held_stream_refused`]. Without calling this method,
    /// `Ripht-Stream` headers are stripped and nothing is held.
    #[must_use]
    pub fn held_streams(mut self, limits: HeldStreams) -> Self {
        self.held_streams = Some(limits);

        self
    }

    /// Returns the configured status endpoint path, if enabled.
    #[must_use]
    pub fn status_path(&self) -> Option<&str> {
        self.status_path.as_deref()
    }

    /// Exposes a JSON health/status endpoint at `path` (for example `"/_ripht/status"`).
    ///
    /// Answered directly by the host without taking a worker slot or queue
    /// permit, so monitoring still gets a response when the PHP pool is busy.
    ///
    /// # Errors
    ///
    /// Returns [`HostRouterConfigError::InvalidStatusPath`] if `path` is not a
    /// single absolute origin path starting with `/` (no `//`, scheme, host,
    /// query, fragment, whitespace, or router syntax `{`, `}`, `*`, `:`).
    pub fn status_route(mut self, path: impl Into<String>) -> Result<Self, HostRouterConfigError> {
        let path = path.into();
        let uri = path.parse::<Uri>().ok();
        let is_exact_origin_path = uri.as_ref().is_some_and(|uri| {
            uri.scheme().is_none()
                && uri.authority().is_none()
                && uri.query().is_none()
                && uri.path() == path
        });
        if !is_exact_origin_path
            || !path.starts_with('/')
            || path.starts_with("//")
            || path.contains(['?', '#', '{', '}', '*', ':'])
        {
            return Err(HostRouterConfigError::InvalidStatusPath);
        }

        self.status_path = Some(path);

        Ok(self)
    }

    /// Replaces the default status JSON body with a custom renderer.
    ///
    /// The endpoint still bypasses the worker pool and records completions as
    /// [`RequestRoute::Status`]. Has no effect unless [`Self::status_route`] is
    /// also set.
    #[must_use]
    pub fn status_body(
        mut self,
        body: impl Fn(&HostSnapshot) -> serde_json::Value + Send + Sync + 'static,
    ) -> Self {
        self.status_body = Some(Arc::new(body));

        self
    }
}

/// Error returned when [`HostRouterConfig`] receives an invalid setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostRouterConfigError {
    /// Status path was not a single absolute origin path (for example `"/_ripht/status"`).
    InvalidStatusPath,
}

impl fmt::Display for HostRouterConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("status path must be an absolute origin path")
    }
}

impl std::error::Error for HostRouterConfigError {}

/// Incoming HTTP request resolved to a PHP script and ready for a [`RuntimeAdapter`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DynamicRequest {
    /// Resolved PHP script path, `SCRIPT_NAME`, `PATH_INFO`, and document root.
    pub plan: PhpPlan,
    /// HTTP method (`GET`, `POST`, etc.).
    pub method: Method,
    /// HTTP protocol version (`HTTP/1.1`, `HTTP/2`, etc.).
    pub version: Version,
    /// Authority from an absolute-form URI or HTTP/2 `:authority` pseudo-header.
    pub authority: Option<axum::http::uri::Authority>,
    /// Scheme from an absolute-form URI or HTTP/2 `:scheme` pseudo-header.
    pub target_scheme: Option<axum::http::uri::Scheme>,
    /// Peer address, local address, and TLS flag for the accepted connection.
    pub connection: Option<crate::ConnectionMetadata>,
    /// Path and query string as received (without scheme or authority).
    pub uri: String,
    /// Request path without query string.
    pub path: String,
    /// Request headers (with hop-by-hop `Transfer-Encoding` already stripped).
    pub headers: HeaderMap,
    /// Buffered request body bytes.
    pub body: Bytes,
}

struct HostRouterState<I, P, F> {
    runtime: SharedHostRuntime<I, P>,
    adapter_factory: F,
    body_limit: NonZeroUsize,
    response_buffer_limit: NonZeroUsize,
    response_buffer_budget: Arc<ResponseBufferBudget>,
    status_body: Option<StatusBody>,
    streams: StreamGrants,
}

/// What a server does with a `Ripht-Stream` grant: hold it on the hub, or, with
/// held streams off, drop it and warn the first time.
#[derive(Clone)]
enum StreamGrants {
    Held(StreamHub),
    Off(Arc<AtomicBool>),
}

impl StreamGrants {
    /// Tries to hold `channel`; `None` when this server holds no streams.
    fn hold(&self, channel: &str) -> Option<HoldAttempt> {
        match self {
            Self::Held(streams) => Some(streams.hold(channel)),
            Self::Off(warned) => {
                if !warned.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        target: "ripht::stream",
                        event = "stream.grant_refused",
                        reason = "held streams are off; set held_streams on the server",
                        "Ripht-Stream grant refused; nothing is held",
                    );
                }
                None
            }
        }
    }
}

impl<I, P, F: Clone> Clone for HostRouterState<I, P, F> {
    fn clone(&self) -> Self {
        Self {
            runtime: self.runtime.clone(),
            adapter_factory: self.adapter_factory.clone(),
            body_limit: self.body_limit,
            response_buffer_limit: self.response_buffer_limit,
            response_buffer_budget: self.response_buffer_budget.clone(),
            status_body: self.status_body.clone(),
            streams: self.streams.clone(),
        }
    }
}

struct ResponseBufferBudget {
    limit: usize,
    used: AtomicUsize,
}

impl ResponseBufferBudget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    fn try_reserve(&self, bytes: usize) -> bool {
        bytes == 0
            || self
                .used
                .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_add(bytes)
                        .filter(|reserved| *reserved <= self.limit)
                })
                .is_ok()
    }
}

struct ResponseBufferLease {
    budget: Arc<ResponseBufferBudget>,
    held: usize,
}

impl ResponseBufferLease {
    fn new(budget: Arc<ResponseBufferBudget>) -> Self {
        Self { budget, held: 0 }
    }

    fn try_reserve(&mut self, bytes: usize) -> Result<(), RuntimeError> {
        let held = self
            .held
            .checked_add(bytes)
            .ok_or(RuntimeError::ResponseBufferExhausted)?;
        if !self.budget.try_reserve(bytes) {
            return Err(RuntimeError::ResponseBufferExhausted);
        }

        self.held = held;

        Ok(())
    }
}

impl Drop for ResponseBufferLease {
    fn drop(&mut self) {
        if self.held == 0 {
            return;
        }

        let previous = self.budget.used.fetch_sub(self.held, Ordering::AcqRel);
        debug_assert!(previous >= self.held);
    }
}

/// Builds an axum `Router` that serves static files directly and dispatches
/// PHP requests to `runtime` through `adapter_factory`.
///
/// `adapter_factory` runs once per dynamic request to create a fresh
/// [`RuntimeAdapter`]. Ordinary PHP responses are buffered and sent with a
/// `Content-Length` header once PHP finishes (or calls `fastcgi_finish_request()`).
/// Responses with `Content-Type: text/event-stream` stream chunks as PHP
/// calls `flush()`, and can be handed off to [`StreamHub`] when
/// [`HostRouterConfig::held_streams`] is enabled.
///
/// Pool and routing errors map to clean HTTP status codes: full queue or
/// draining -> `503`, request timeout -> `504`, oversized request body -> `413`,
/// worker crash -> `502`. Serve the router with [`serve_router`](crate::serve_router)
/// or any axum server using `into_make_service_with_connect_info::<Connection>()`.
///
/// # Examples
///
/// ```
/// use std::num::NonZeroUsize;
/// use ripht_host::{HostRouterConfig, host_router};
/// # fn demo<I, P, A>(runtime: ripht_host::SharedHostRuntime<I, P>, factory: impl Fn() -> A + Clone + Send + Sync + 'static)
/// # where I: Clone + serde::Serialize + Send + Sync + 'static, P: serde::Serialize + Send + Sync + 'static,
/// #       A: ripht_host::RuntimeAdapter<ripht_host::DynamicRequest, Payload = P> + Send + 'static, A::Response: Send + 'static {
/// let limit = NonZeroUsize::new(8 * 1024 * 1024).expect("8 MiB");
/// let config = HostRouterConfig::new(limit);
/// let router = host_router(runtime, factory, config);
/// # let _ = router;
/// # }
/// ```
pub fn host_router<I, P, F, A>(
    runtime: SharedHostRuntime<I, P>,
    adapter_factory: F,
    config: HostRouterConfig,
) -> Router
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest, Payload = P> + Send + 'static,
    A::Response: Send + 'static,
{
    let status_path = config.status_path.clone();
    let response_buffer_limit = config.response_buffer_limit;
    let response_buffer_budget = config
        .response_buffer_budget
        .unwrap_or(response_buffer_limit);
    let streams = match config.held_streams {
        Some(limits) => {
            let streams = runtime.streams();

            streams.enable(limits);
            StreamGrants::Held(streams)
        }
        None => StreamGrants::Off(Arc::default()),
    };
    let state = HostRouterState {
        runtime,
        adapter_factory,
        body_limit: config.body_limit,
        response_buffer_limit,
        response_buffer_budget: Arc::new(ResponseBufferBudget::new(response_buffer_budget.get())),
        status_body: config.status_body.clone(),
        streams,
    };
    let mut router =
        Router::<HostRouterState<I, P, F>>::new().fallback(route_host_request::<I, P, F, A>);

    if let Some(path) = status_path {
        router = router.route(&path, axum::routing::get(host_status::<I, P, F>));
    }

    router.with_state(state)
}

async fn host_status<I, P, F>(
    State(state): State<HostRouterState<I, P, F>>,
    request: Request<Body>,
) -> Response
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
    F: Clone + Send + Sync + 'static,
{
    let request_id = match state.runtime.next_request_id() {
        Ok(request_id) => request_id,
        Err(error) => return runtime_error_response(error),
    };
    let observer = AccessObserver::new(
        request_id,
        request.method().as_str(),
        request.uri().path(),
        state.runtime.fact_publisher(),
    );
    observer.set_route(RequestRoute::Status);
    let (response_status, body) = match state.runtime.snapshot() {
        Ok(snapshot) => {
            let body = match state.status_body.as_ref() {
                Some(render) => render(&snapshot),
                None => serde_json::json!({
                    "phase": snapshot.phase().as_str(),
                    "queued": snapshot.queued(),
                    "background_failures": snapshot.background_failures(),
                    "workers": snapshot.workers().iter().map(|worker| serde_json::json!({
                        "slot_id": worker.slot_id,
                        "generation": worker.generation.get(),
                        "pid": worker.pid,
                        "state": worker.state.as_str(),
                        "request_count": worker.request_count,
                        "last_request_id": worker.last_request_id,
                    })).collect::<Vec<_>>(),
                }),
            };
            observer.mark_dispatch_terminal(None);
            (StatusCode::OK, body.to_string())
        }
        Err(_) => {
            let error = RuntimeError::SupervisorClosed;
            observer.mark_dispatch_terminal(Some(&error));
            (
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error": "host status unavailable"}).to_string(),
            )
        }
    };
    let length = body.len();
    let mut response = Response::builder()
        .status(response_status)
        .body(Body::from(body))
        .expect("status response is valid");
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, header_value(length.to_string()));

    finalize_response(false, response, observer)
}

async fn route_host_request<I, P, F, A>(
    State(state): State<HostRouterState<I, P, F>>,
    request: Request<Body>,
) -> Response
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest, Payload = P> + Send + 'static,
    A::Response: Send + 'static,
{
    let (mut parts, body) = request.into_parts();
    // Hyper already applied request `Transfer-Encoding` while framing the body
    // stream, so the header describes listener transport state, not the fully
    // decoded body delivered to workers. Forwarding it would hand PHP an
    // HTTP_TRANSFER_ENCODING fact that contradicts the buffered body.
    //
    // Stripping is safe only because hyper rejects requests whose transfer
    // codings it cannot fully decode — a removed header can never mask an
    // un-decoded body. Re-verify that invariant on any hyper major upgrade.
    parts.headers.remove(TRANSFER_ENCODING);
    let method = parts.method.clone();
    let version = parts.version;
    let authority = parts.uri.authority().cloned();
    let target_scheme = parts.uri.scheme().cloned();
    let connection = parts
        .extensions
        .get::<ConnectInfo<Connection>>()
        .and_then(|facts| facts.0.metadata());
    let uri = parts
        .uri
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .to_string();
    let path = parts.uri.path().to_string();
    let request_id = match state.runtime.next_request_id() {
        Ok(request_id) => request_id,
        Err(error) => return runtime_error_response(error),
    };
    let observer = AccessObserver::new(
        request_id,
        method.as_str(),
        &path,
        state.runtime.fact_publisher(),
    );
    let accept_encoding = parts
        .headers
        .get_all(ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(",");
    let serve_request = ServeRequest {
        method: method.as_str().to_string(),
        uri: uri.clone(),
        accept_encoding,
    };
    let is_head = method == Method::HEAD;

    if parts.headers.contains_key(TRAILER) {
        observer.set_route(RequestRoute::RequestError);
        observer.mark_rejected();
        observer.mark_dispatch_terminal(None);
        return finalize_response(
            is_head,
            request_body_error_response(RequestBodyError::DeclaredTrailers),
            observer,
        );
    }

    let plan = state.runtime.resolve(&serve_request);
    let development = state.runtime.is_development_server();
    let logged = development.then(|| {
        (
            connection.as_ref().map(|metadata| metadata.remote_addr()),
            method.clone(),
            uri.clone(),
        )
    });
    let route_kind = match &plan {
        ServePlan::StaticFile(_) => RequestRoute::Static,
        ServePlan::PhpFrontController(_) => RequestRoute::FrontController,
        ServePlan::PhpScriptFile(_) => RequestRoute::ScriptFile,
        ServePlan::Redirect { .. } => RequestRoute::Redirect,
        ServePlan::NotFound => RequestRoute::NotFound,
        ServePlan::MethodNotAllowed { .. } => RequestRoute::MethodNotAllowed,
        ServePlan::NotAcceptable => RequestRoute::NotAcceptable,
        ServePlan::BadRequest(_) => RequestRoute::BadRequest,
        ServePlan::Forbidden(_) => RequestRoute::Forbidden,
    };
    let response = match plan {
        ServePlan::StaticFile(plan) => {
            observer.set_route(route_kind);
            static_response(plan, &method, &parts.headers)
                .await
                .unwrap_or_else(|error| {
                    if error.is_server_failure() {
                        observer.mark_server_error();
                    } else {
                        observer.mark_rejected();
                    }
                    static_error_response(error)
                })
        }
        ServePlan::PhpFrontController(plan) | ServePlan::PhpScriptFile(plan) => {
            observer.set_route(route_kind);
            let reservation = match state.runtime.try_reserve() {
                Ok(reservation) => reservation,
                Err(error) => {
                    observer.mark_runtime_error(&error);
                    observer.mark_dispatch_terminal(None);
                    return finalize_response(is_head, runtime_error_response(error), observer);
                }
            };
            let body = match tokio::time::timeout_at(
                reservation.deadline(),
                collect_dynamic_body(body, state.body_limit.get()),
            )
            .await
            {
                Ok(Ok(body)) => body,
                Ok(Err(error)) => {
                    observer.mark_rejected();
                    observer.mark_dispatch_terminal(None);
                    return finalize_response(
                        is_head,
                        request_body_error_response(error),
                        observer,
                    );
                }
                Err(_) => {
                    observer.mark_runtime_error(&RuntimeError::RequestTimeout);
                    observer.mark_dispatch_terminal(None);
                    return finalize_response(is_head, body_timeout_response(), observer);
                }
            };
            // A router that declines leaves the request to the host.
            let decline = plan
                .development
                .as_ref()
                .and_then(|development| development.router.as_ref())
                .filter(|router| !router.then_script())
                .map(|router| DeclinedRequest {
                    decline: router.declined.clone(),
                    method: method.clone(),
                    headers: parts.headers.clone(),
                    request_uri: plan.request_uri.clone(),
                });
            let sampled = state.runtime.samples(&parts);
            let dynamic = DynamicRequest {
                plan,
                method,
                version,
                authority,
                target_scheme,
                connection,
                uri,
                path,
                headers: parts.headers,
                body,
            };

            let dispatch = state
                .runtime
                .begin_dispatch_reserved(
                    request_id,
                    reservation,
                    dynamic,
                    (state.adapter_factory)(),
                    DispatchOrigin::Http {
                        observer: observer.clone(),
                        sampled,
                    },
                )
                .await
                .map_err(|error| {
                    observer.mark_runtime_error(&error);
                    observer.mark_dispatch_terminal(None);
                    runtime_error_response(error)
                });
            match dispatch {
                Ok(dispatch) => {
                    prepare_dynamic_response(
                        dispatch,
                        is_head,
                        state.response_buffer_limit.get(),
                        state.response_buffer_budget.clone(),
                        decline,
                        &state.streams,
                    )
                    .await
                }
                Err(response) => response,
            }
        }
        ServePlan::Redirect { status, location } => {
            observer.set_route(route_kind);
            redirect_response(status, &location)
        }
        ServePlan::NotFound if development => {
            observer.set_route(route_kind);
            php_error_page(StatusCode::NOT_FOUND, &uri.to_string())
        }
        ServePlan::NotFound => {
            observer.set_route(route_kind);
            text_response(StatusCode::NOT_FOUND, "not found\n")
        }
        ServePlan::MethodNotAllowed { allow } => {
            observer.set_route(route_kind);
            let mut response = if development {
                php_error_page(StatusCode::METHOD_NOT_ALLOWED, &uri.to_string())
            } else {
                text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n")
            };

            response.headers_mut().insert(ALLOW, header_value(allow));

            response
        }
        ServePlan::NotAcceptable => {
            observer.set_route(route_kind);
            text_response(StatusCode::NOT_ACCEPTABLE, "not acceptable\n")
        }
        ServePlan::BadRequest(_) => {
            observer.set_route(route_kind);
            text_response(StatusCode::BAD_REQUEST, "bad request\n")
        }
        ServePlan::Forbidden(_) => {
            observer.set_route(route_kind);
            text_response(StatusCode::FORBIDDEN, "forbidden\n")
        }
    };

    if !route_kind.needs_php() {
        observer.mark_dispatch_terminal(None);
    }
    if let Some((remote, method, uri)) = logged {
        log_development_request(remote, response.status(), &method, &uri);
    }

    finalize_response(is_head, response, observer)
}

/// php's development-server request line on stderr
/// (`php_cli_server_log_response`): `[date] address:port [status]: METHOD uri`.
fn log_development_request(
    remote: Option<SocketAddr>,
    status: StatusCode,
    method: &Method,
    uri: &str,
) {
    use std::io::Write as _;

    let client = remote.map_or_else(|| "unknown".to_string(), |address| address.to_string());
    let _ = writeln!(
        std::io::stderr().lock(),
        "[{}] {client} [{}]: {method} {uri}",
        php_log_time(),
        status.as_u16()
    );
}

/// Formats the current local time the same way PHP's built-in development
/// server writes request timestamps (for example `"Tue Nov  3 08:23:01 2026"`).
pub fn php_log_time() -> String {
    #[cfg(unix)]
    {
        // SAFETY: `time` and `localtime_r` write only the locals passed, and
        // `strftime` writes at most `buffer.len()` bytes into `buffer`.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut local = std::mem::MaybeUninit::<libc::tm>::zeroed();
            if libc::localtime_r(&now, local.as_mut_ptr()).is_null() {
                return "unknown time, can't be fetched".to_string();
            }
            let mut buffer = [0u8; 64];
            let written = libc::strftime(
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                c"%a %b %e %H:%M:%S %Y".as_ptr(),
                local.as_ptr(),
            );
            String::from_utf8_lossy(&buffer[..written]).into_owned()
        }
    }
    #[cfg(windows)]
    {
        unsafe extern "C" {
            // The CRT's `ctime_s`, which php's development server calls on Windows.
            fn _ctime64_s(buffer: *mut std::ffi::c_char, size: usize, time: *const i64) -> i32;
        }
        let now: i64 = std::time::UNIX_EPOCH.elapsed().map_or(0, |elapsed| {
            elapsed.as_secs().try_into().unwrap_or(i64::MAX)
        });
        let mut buffer = [0u8; 52];
        // SAFETY: `_ctime64_s` reads `now` and writes at most `buffer.len()`
        // bytes, NUL included, into `buffer`.
        if unsafe { _ctime64_s(buffer.as_mut_ptr().cast(), buffer.len(), &now) } != 0 {
            return "unknown time, can't be fetched".to_string();
        }
        std::ffi::CStr::from_bytes_until_nul(&buffer)
            .unwrap_or_default()
            .to_string_lossy()
            .trim_end_matches('\n')
            .to_owned()
    }
}

#[derive(Debug)]
enum RequestBodyError {
    DeclaredTrailers,
    ActualTrailers,
    Read(Box<dyn std::error::Error + Send + Sync>),
}

async fn collect_dynamic_body(body: Body, limit: usize) -> Result<Bytes, RequestBodyError> {
    let collected = Limited::new(body, limit)
        .collect()
        .await
        .map_err(RequestBodyError::Read)?;

    if collected.trailers().is_some() {
        return Err(RequestBodyError::ActualTrailers);
    }

    Ok(collected.to_bytes())
}

struct ProjectedHead {
    status: StatusCode,
    headers: HeaderMap,
    content_length: Option<usize>,
    streaming: bool,
    /// Every `Ripht-Stream` value, lifted out of `headers`.
    grants: Vec<HeaderValue>,
}

enum BufferedResponseError {
    Projection(RuntimeError),
    Aborted,
}

async fn prepare_dynamic_response<A>(
    mut dispatch: OwnedDispatch<DynamicRequest, A>,
    is_head: bool,
    response_buffer_limit: usize,
    response_buffer_budget: Arc<ResponseBufferBudget>,
    decline: Option<DeclinedRequest>,
    streams: &StreamGrants,
) -> Response
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let Some(frame) = dispatch.next_frame().await else {
        return match dispatch.finish().await {
            Ok(_) => runtime_error_response(projection_error("worker omitted response head")),
            Err(error) => runtime_error_response(error),
        };
    };
    if let Err(error) = dispatch.emit(&frame) {
        return finalize_failed_dispatch(dispatch, error).await;
    }
    if matches!(frame, WorkerResponseFrame::ResponseAbort { .. }) {
        tokio::spawn(complete_background_dispatch(dispatch, None));
        return runtime_error_response(projection_error("worker aborted response delivery"));
    }
    if matches!(frame, WorkerResponseFrame::RouterDeclined { .. }) {
        tokio::spawn(complete_background_dispatch(dispatch, None));
        return match decline {
            Some(decline) => decline.respond().await,
            None => runtime_error_response(projection_error(
                "worker declined a request that has no router",
            )),
        };
    }
    let WorkerResponseFrame::Head {
        status, headers, ..
    } = frame
    else {
        return finalize_failed_dispatch(
            dispatch,
            projection_error("worker response did not start with headers"),
        )
        .await;
    };
    let mut head = match project_response_head(status, headers) {
        Ok(head) => head,
        Err(error) => return finalize_failed_dispatch(dispatch, error).await,
    };

    if head.streaming
        && !is_head
        && !matches!(
            head.status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        head.headers.remove(CONTENT_LENGTH);
        head.content_length = None;
        let hold = match granted_channel(&head, is_head).and_then(|channel| streams.hold(&channel))
        {
            Some(HoldAttempt::Held(hold, permit)) => Some((hold, permit)),
            Some(HoldAttempt::Refused) => {
                send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                tokio::spawn(complete_background_dispatch(dispatch, None));
                return held_stream_refused_response();
            }
            Some(HoldAttempt::Closed) | None => None,
        };
        return start_streaming_response(dispatch, head, hold);
    }
    prepare_buffered_response(
        dispatch,
        head,
        is_head,
        response_buffer_limit,
        response_buffer_budget,
    )
    .await
}

async fn prepare_buffered_response<A>(
    mut dispatch: OwnedDispatch<DynamicRequest, A>,
    head: ProjectedHead,
    is_head: bool,
    response_buffer_limit: usize,
    response_buffer_budget: Arc<ResponseBufferBudget>,
) -> Response
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let mut body = Vec::new();
    let mut buffer_lease = ResponseBufferLease::new(response_buffer_budget);
    if let Err(error) = collect_buffered_body(
        &mut dispatch,
        &head,
        response_buffer_limit,
        &mut buffer_lease,
        &mut body,
    )
    .await
    {
        return match error {
            BufferedResponseError::Projection(error) => {
                finalize_failed_dispatch(dispatch, error).await
            }
            BufferedResponseError::Aborted => {
                tokio::spawn(complete_background_dispatch(dispatch, None));
                runtime_error_response(projection_error("worker aborted response delivery"))
            }
        };
    }

    if let Err(error) = validate_buffered_body(&head, &body) {
        return finalize_failed_dispatch(dispatch, error).await;
    }

    let mut head = head;
    set_buffered_content_length(&mut head, body.len());
    let suppress_body = is_head
        || matches!(
            head.status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        );
    let response_body = if suppress_body {
        drop(buffer_lease);
        tokio::spawn(complete_background_dispatch(dispatch, None));
        Body::empty()
    } else {
        let (body, incomplete) = OrdinaryResponseBody::with_lease(Bytes::from(body), buffer_lease);
        tokio::spawn(complete_background_dispatch(dispatch, Some(incomplete)));
        Body::new(body)
    };
    response_from_head(head, response_body)
}

async fn collect_buffered_body<A>(
    dispatch: &mut OwnedDispatch<DynamicRequest, A>,
    head: &ProjectedHead,
    response_buffer_limit: usize,
    buffer_lease: &mut ResponseBufferLease,
    body: &mut Vec<u8>,
) -> Result<(), BufferedResponseError>
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    loop {
        let Some(frame) = dispatch.next_frame().await else {
            return Err(BufferedResponseError::Projection(projection_error(
                "worker response ended before response_end",
            )));
        };
        if let Err(error) = dispatch.emit(&frame) {
            return Err(BufferedResponseError::Projection(error));
        }
        match frame {
            // Unreachable, and present for exhaustiveness. `ResponseSequence`
            // admits a trace only once the response is terminal, and this loop
            // has already returned by then. The frame still reaches the observer
            // through `dispatch.emit` above, on the drain that follows.
            WorkerResponseFrame::TraceSelectionRefused { .. }
            | WorkerResponseFrame::Trace { .. } => {}
            WorkerResponseFrame::Body { bytes, .. } => {
                let next = body.len().checked_add(bytes.len());
                if next.is_none_or(|next| next > response_buffer_limit) {
                    return Err(BufferedResponseError::Projection(projection_error(
                        "ordinary response exceeds host buffer limit",
                    )));
                }
                buffer_lease
                    .try_reserve(bytes.len())
                    .map_err(BufferedResponseError::Projection)?;
                body.extend_from_slice(&bytes);
            }
            WorkerResponseFrame::Flush { .. } if !head.streaming => {
                return Err(BufferedResponseError::Projection(projection_error(
                    "ordinary response emitted a flush barrier",
                )));
            }
            WorkerResponseFrame::Flush { .. } => {}
            WorkerResponseFrame::ResponseEnd { .. } => return Ok(()),
            WorkerResponseFrame::ResponseAbort { .. } => {
                return Err(BufferedResponseError::Aborted);
            }
            // The worker transport answers a `HostRequest` or a `HostCall` and never forwards
            // it, and `emit` above refuses one that arrives anyway; the arm
            // keeps the match exhaustive and fails the response like any other
            // out-of-sequence frame.
            WorkerResponseFrame::Head { .. }
            | WorkerResponseFrame::RouterDeclined { .. }
            | WorkerResponseFrame::HostRequest { .. }
            | WorkerResponseFrame::HostCall { .. }
            | WorkerResponseFrame::RequestDone { .. } => {
                return Err(BufferedResponseError::Projection(projection_error(
                    "worker response sequence is invalid",
                )));
            }
        }
    }
}

fn validate_buffered_body(head: &ProjectedHead, body: &[u8]) -> Result<(), RuntimeError> {
    if head.status != StatusCode::NOT_MODIFIED
        && let Some(length) = head.content_length
        && length != body.len()
    {
        return Err(projection_error(
            "response content-length does not match buffered body",
        ));
    }
    if matches!(
        head.status,
        StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::RESET_CONTENT
    ) && !body.is_empty()
    {
        return Err(projection_error(
            "body is forbidden for this response status",
        ));
    }
    Ok(())
}

fn set_buffered_content_length(head: &mut ProjectedHead, body_length: usize) {
    if head.content_length.is_none()
        && !matches!(
            head.status,
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        head.headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&body_length.to_string()).expect("response length"),
        );
    }
}

/// The channel `head` grants a hold on, or `None` when it grants none.
///
/// Logs a grant it refuses for its headers; a status or method that can't hold
/// is refused silently.
fn granted_channel(head: &ProjectedHead, is_head: bool) -> Option<String> {
    let refused = |reason: &str| {
        tracing::warn!(
            target: "ripht::stream",
            event = "stream.grant_refused",
            reason,
            "Ripht-Stream grant refused; nothing is held",
        );
    };
    let [grant] = head.grants.as_slice() else {
        if head.grants.len() > 1 {
            refused("the response carries more than one Ripht-Stream header");
        }
        return None;
    };
    if is_head || head.status != StatusCode::OK || !head.streaming {
        return None;
    }
    let mut encodings = head.headers.get_all(CONTENT_ENCODING).iter();
    let plain = match (encodings.next(), encodings.next()) {
        (None, _) => true,
        (Some(encoding), None) => encoding
            .to_str()
            .is_ok_and(|encoding| encoding.trim().eq_ignore_ascii_case("identity")),
        (Some(_), Some(_)) => false,
    };
    if !plain {
        refused("the response has a Content-Encoding other than identity");
        return None;
    }
    let channel = grant.to_str().ok().filter(|channel| is_channel(channel));
    if channel.is_none() {
        refused("the channel is not 1 to 164 bytes of letters, digits and _ - = @ , . ;");
    }

    channel.map(str::to_owned)
}

/// The answer to a grant past `max_streams`, in place of PHP's response.
fn held_stream_refused_response() -> Response {
    let mut response = text_response(StatusCode::SERVICE_UNAVAILABLE, "too many held streams\n");

    response
        .headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from_static("5"));
    response
}

fn start_streaming_response<A>(
    dispatch: OwnedDispatch<DynamicRequest, A>,
    head: ProjectedHead,
    hold: Option<(Hold, HoldPermit)>,
) -> Response
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let (body_tx, body_rx) = tokio::sync::mpsc::channel(1);
    let (hold, permit) = hold.unzip();
    tokio::spawn(pump_streaming_response(dispatch, body_tx, hold));
    let body = Body::from_stream(StreamingBody {
        frames: ReceiverStream::new(body_rx),
        _permit: permit,
    });

    response_from_head(head, body)
}

/// A streaming response's frames, and the held-stream permit that lives as
/// long as the body.
struct StreamingBody {
    frames: ReceiverStream<Result<Bytes, io::Error>>,
    _permit: Option<HoldPermit>,
}

impl tokio_stream::Stream for StreamingBody {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.frames).poll_next(context)
    }
}

async fn pump_streaming_response<A>(
    mut dispatch: OwnedDispatch<DynamicRequest, A>,
    body_tx: tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>,
    mut hold: Option<Hold>,
) where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let mut client_closed = false;
    let mut response_ended = false;
    let mut terminal = false;
    let mut host_abort_sent = false;
    loop {
        let next = if client_closed {
            dispatch.next_frame().await
        } else {
            tokio::select! {
                frame = dispatch.next_frame() => frame,
                () = body_tx.closed() => {
                    client_closed = true;
                    hold = None;
                    send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                    continue;
                }
            }
        };
        let Some(frame) = next else {
            if !client_closed {
                let _ = body_tx
                    .send(Err(projection_io_error(
                        "worker response ended before response_end",
                    )))
                    .await;
            }
            break;
        };
        if let Err(error) = dispatch.emit(&frame) {
            send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
            let failures = dispatch.background_failures();
            let error = dispatch.abort_cleanup(error).await;
            failures.record();
            let _ = body_tx.send(Err(runtime_io_error(error))).await;
            return;
        }
        match frame {
            // As in the buffered path: unreachable here, kept for
            // exhaustiveness, observed on the drain that follows.
            WorkerResponseFrame::TraceSelectionRefused { .. }
            | WorkerResponseFrame::Trace { .. } => {}
            WorkerResponseFrame::Body { bytes, .. } if !client_closed => {
                if body_tx.send(Ok(Bytes::from(bytes))).await.is_err() {
                    client_closed = true;
                    hold = None;
                    send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                }
            }
            WorkerResponseFrame::Flush { .. } if !client_closed => {
                if body_tx.send(Ok(Bytes::new())).await.is_err() {
                    client_closed = true;
                    hold = None;
                    send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                }
            }
            WorkerResponseFrame::Body { .. } | WorkerResponseFrame::Flush { .. } => {}
            WorkerResponseFrame::ResponseEnd { .. } => {
                response_ended = true;
                if let Some(hold) = hold.take() {
                    tokio::spawn(hold.serve(body_tx));
                }
                break;
            }
            WorkerResponseFrame::ResponseAbort { .. } => {
                terminal = true;
                let _ = body_tx
                    .send(Err(projection_io_error("worker aborted response delivery")))
                    .await;
                break;
            }
            // As in the buffered path, the worker transport consumes a
            // `HostRequest` before any frame reaches this match; it is listed
            // so a new frame kind cannot fall through.
            WorkerResponseFrame::Head { .. }
            | WorkerResponseFrame::RouterDeclined { .. }
            | WorkerResponseFrame::HostRequest { .. }
            | WorkerResponseFrame::HostCall { .. }
            | WorkerResponseFrame::RequestDone { .. } => {
                send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
                host_abort_sent = true;
                let _ = body_tx
                    .send(Err(projection_io_error(
                        "worker response sequence is invalid",
                    )))
                    .await;
                break;
            }
        }
    }

    if !response_ended && !terminal && !host_abort_sent {
        send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
    }
    complete_background_dispatch(dispatch, None).await;
}

fn project_response_head(
    status: u16,
    fields: Vec<(String, String)>,
) -> Result<ProjectedHead, RuntimeError> {
    let status = StatusCode::from_u16(status)
        .map_err(|_| projection_error("worker response status is invalid"))?;
    if status.is_informational() {
        return Err(projection_error("final response cannot be informational"));
    }
    if status.as_u16() >= 600 {
        return Err(projection_error(
            "final response status is outside HTTP range",
        ));
    }

    let mut headers = HeaderMap::new();
    let mut content_length = None;
    let mut content_type_seen = false;
    let mut grants = Vec::new();
    for (name, value) in fields {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| projection_error("worker response header name is invalid"))?;
        if name == RIPHT_STREAM {
            grants.push(
                HeaderValue::from_str(&value)
                    .map_err(|_| projection_error("worker response header value is invalid"))?,
            );
            continue;
        }
        if is_forbidden_response_header(&name) {
            return Err(projection_error(
                "worker response contains connection metadata",
            ));
        }
        let value = HeaderValue::from_str(&value)
            .map_err(|_| projection_error("worker response header value is invalid"))?;
        if name == CONTENT_LENGTH {
            if content_length.is_some() {
                return Err(projection_error("response content-length is duplicated"));
            }
            let text = value
                .to_str()
                .map_err(|_| projection_error("response content-length is not text"))?;
            if text.is_empty()
                || !text.bytes().all(|byte| byte.is_ascii_digit())
                || (text.len() > 1 && text.starts_with('0'))
            {
                return Err(projection_error("response content-length is not canonical"));
            }
            content_length = Some(
                text.parse::<usize>()
                    .map_err(|_| projection_error("response content-length is too large"))?,
            );
        }
        if name == CONTENT_TYPE {
            if content_type_seen {
                return Err(projection_error("response content-type is duplicated"));
            }
            content_type_seen = true;
        }
        headers.append(name, value);
    }

    let streaming = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("text/event-stream"));
    match status {
        StatusCode::NO_CONTENT if content_length.is_some() => {
            return Err(projection_error(
                "204 response cannot declare content-length",
            ));
        }
        StatusCode::RESET_CONTENT if content_length.is_some_and(|length| length != 0) => {
            return Err(projection_error("205 response content-length must be zero"));
        }
        _ => {}
    }

    Ok(ProjectedHead {
        status,
        headers,
        content_length,
        streaming,
        grants,
    })
}

fn is_forbidden_response_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "proxy-connection"
            | "keep-alive"
            | "transfer-encoding"
            | "upgrade"
            | "te"
            | "trailer"
    )
}

fn response_from_head(head: ProjectedHead, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = head.status;
    *response.headers_mut() = head.headers;
    response
}

async fn finalize_failed_dispatch<Request: 'static, A>(
    dispatch: OwnedDispatch<Request, A>,
    error: RuntimeError,
) -> Response
where
    A: RuntimeAdapter<Request> + Send + 'static,
    A::Response: Send + 'static,
{
    dispatch.mark_runtime_error(&error);
    send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
    tokio::spawn(complete_background_dispatch(dispatch, None));

    runtime_error_response(error)
}

async fn send_control(control: Option<crate::WorkerRequestControl>, action: WorkerControlAction) {
    if let Some(control) = control {
        let _ = control.send(action).await;
    }
}

// The notification covers bytes Hyper never requested. Socket failure after Hyper
// pulls the final chunk is outside the `http_body` completion boundary.
struct OrdinaryResponseBody {
    remaining: Bytes,
    incomplete: Option<tokio::sync::oneshot::Sender<bool>>,
    buffer_lease: Option<ResponseBufferLease>,
}

impl OrdinaryResponseBody {
    #[cfg(test)]
    fn new(frame: Bytes) -> (Self, tokio::sync::oneshot::Receiver<bool>) {
        Self::with_optional_lease(frame, None)
    }

    fn with_lease(
        frame: Bytes,
        buffer_lease: ResponseBufferLease,
    ) -> (Self, tokio::sync::oneshot::Receiver<bool>) {
        Self::with_optional_lease(frame, Some(buffer_lease))
    }

    fn with_optional_lease(
        frame: Bytes,
        buffer_lease: Option<ResponseBufferLease>,
    ) -> (Self, tokio::sync::oneshot::Receiver<bool>) {
        let (incomplete, receiver) = tokio::sync::oneshot::channel();

        (
            Self {
                remaining: frame,
                incomplete: Some(incomplete),
                buffer_lease,
            },
            receiver,
        )
    }
}

impl HttpBody for OrdinaryResponseBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<Option<Result<HttpFrame<Self::Data>, Self::Error>>> {
        if self.remaining.is_empty() {
            self.buffer_lease.take();
            return Poll::Ready(None);
        }
        let length = self.remaining.len().min(STREAM_CHUNK_SIZE);
        let bytes = self.remaining.split_to(length);

        Poll::Ready(Some(Ok(HttpFrame::data(bytes))))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining.len() as u64)
    }
}

impl Drop for OrdinaryResponseBody {
    fn drop(&mut self) {
        if let Some(incomplete) = self.incomplete.take() {
            let _ = incomplete.send(!self.remaining.is_empty());
        }
    }
}

async fn complete_background_dispatch<Request, A>(
    mut dispatch: OwnedDispatch<Request, A>,
    mut body_incomplete: Option<tokio::sync::oneshot::Receiver<bool>>,
) where
    A: RuntimeAdapter<Request>,
{
    loop {
        let next = if let Some(receiver) = body_incomplete.as_mut() {
            tokio::select! {
                frame = dispatch.next_frame() => frame,
                result = receiver => {
                    body_incomplete = None;
                    if result == Ok(true) {
                        send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                    }
                    continue;
                }
            }
        } else {
            dispatch.next_frame().await
        };
        let Some(frame) = next else {
            break;
        };
        if let Err(error) = dispatch.emit(&frame) {
            let failures = dispatch.background_failures();
            let _ = dispatch.abort_cleanup(error).await;
            failures.record();
            return;
        }
    }
    let failures = dispatch.background_failures();
    if dispatch.finish().await.is_err() {
        failures.record();
    }
}

fn projection_error(message: &'static str) -> RuntimeError {
    RuntimeError::ResponseProjection(message)
}

fn projection_io_error(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn runtime_io_error(error: RuntimeError) -> io::Error {
    io::Error::other(error)
}

/// Peer address, local address, and TLS flag for one accepted HTTP connection.
///
/// Pass this as the axum `ConnectInfo` type
/// (`router.into_make_service_with_connect_info::<Connection>()`) when serving
/// [`PhpService`](crate::PhpService) or [`host_router`] inside your own axum
/// server so PHP receives `$_SERVER['REMOTE_ADDR']`, `$_SERVER['SERVER_PORT']`,
/// and `$_SERVER['HTTPS']`. Without it, every PHP request fails with a server
/// error, because the worker refuses a request that has no connection metadata.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Connection {
    remote_addr: SocketAddr,
    local_addr: Option<SocketAddr>,
    tls: bool,
}

impl Connection {
    /// Creates connection metadata for an accepted socket.
    #[must_use]
    pub fn new(remote_addr: SocketAddr, local_addr: SocketAddr, tls: bool) -> Self {
        Self::from_socket(remote_addr, Some(local_addr), tls)
    }

    pub(crate) fn from_socket(
        remote_addr: SocketAddr,
        local_addr: Option<SocketAddr>,
        tls: bool,
    ) -> Self {
        Self {
            remote_addr,
            local_addr,
            tls,
        }
    }

    /// Returns the client's TCP socket address (`REMOTE_ADDR` / `REMOTE_PORT`).
    #[must_use]
    pub fn remote_addr(self) -> SocketAddr {
        self.remote_addr
    }

    /// Returns the server's local socket address (`SERVER_PORT`), when available.
    #[must_use]
    pub fn local_addr(self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Returns `true` when the connection arrived over TLS (`HTTPS=on`).
    #[must_use]
    pub fn tls(self) -> bool {
        self.tls
    }

    fn metadata(self) -> Option<crate::ConnectionMetadata> {
        self.local_addr.map(|local_addr| {
            crate::ConnectionMetadata::new(self.remote_addr, local_addr, self.tls)
        })
    }
}

impl Connected<IncomingStream<'_, tokio::net::TcpListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Self::from_socket(*stream.remote_addr(), stream.io().local_addr().ok(), false)
    }
}

impl Connected<IncomingStream<'_, NoDelayTcpListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, NoDelayTcpListener>) -> Self {
        Self::from_socket(*stream.remote_addr(), stream.io().local_addr().ok(), false)
    }
}

impl Connected<IncomingStream<'_, WriteDeadlineListener<NoDelayTcpListener>>> for Connection {
    fn connect_info(stream: IncomingStream<'_, WriteDeadlineListener<NoDelayTcpListener>>) -> Self {
        Self::from_socket(
            *stream.remote_addr(),
            stream.io().get_ref().local_addr().ok(),
            false,
        )
    }
}

fn finalize_response(is_head: bool, mut response: Response, observer: AccessObserver) -> Response {
    insert_date_header(&mut response);
    let status = response.status().as_u16();
    let mut response = suppress_head_body(is_head, response);
    observer.set_status(status);
    observer.mark_response_finalized();
    let body = std::mem::replace(response.body_mut(), Body::empty());
    *response.body_mut() = Body::new(ObservedBody::new(body, observer));
    response
}

fn suppress_head_body(is_head: bool, mut response: Response) -> Response {
    if is_head {
        *response.body_mut() = Body::empty();
    }

    response
}

/// Filesystem error encountered before a static file response could start streaming.
#[derive(Debug)]
#[non_exhaustive]
pub enum StaticFileError {
    /// Opening the selected file failed (for example missing or permission denied).
    Open(io::Error),
    /// The blocking thread-pool task that opened the file panicked or was cancelled.
    OpenTask(tokio::task::JoinError),
    /// Reading file metadata (size and modification time) failed.
    Metadata(io::Error),
    /// Seeking to the requested `Range` byte offset failed.
    Seek(io::Error),
    /// The resolved path is no longer a regular file (for example replaced by a directory).
    NotAFile,
}

impl fmt::Display for StaticFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(error) => write!(formatter, "failed to open static file: {error}"),
            Self::OpenTask(error) => write!(formatter, "static file open task failed: {error}"),
            Self::Metadata(error) => write!(formatter, "failed to inspect static file: {error}"),
            Self::Seek(error) => write!(formatter, "failed to seek static file: {error}"),
            Self::NotAFile => formatter.write_str("static path is not a regular file"),
        }
    }
}

impl std::error::Error for StaticFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open(error) | Self::Metadata(error) | Self::Seek(error) => Some(error),
            Self::OpenTask(error) => Some(error),
            Self::NotAFile => None,
        }
    }
}

impl StaticFileError {
    fn is_server_failure(&self) -> bool {
        match self {
            Self::Open(error) => !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ),
            Self::NotAFile => false,
            Self::OpenTask(_) | Self::Metadata(_) | Self::Seek(_) => true,
        }
    }
}

/// Opens and streams the static file chosen by [`ServeResolver::resolve`](crate::ServeResolver::resolve).
///
/// Handles `HEAD` requests (headers without body), `ETag` and `Last-Modified`
/// conditional checks (`304 Not Modified`, `412 Precondition Failed`), single
/// byte ranges (`206 Partial Content`, `416 Range Not Satisfiable`), and
/// `Content-Encoding` / `Vary: Accept-Encoding` headers for precompressed
/// `.br`, `.gz`, and `.zst` siblings. Opens files relative to the `public/`
/// directory handle so paths cannot escape via symlinks unless
/// [`ServeMode::DevelopmentServer`](crate::ServeMode::DevelopmentServer) with
/// [`SymlinkPolicy::Allow`] explicitly permits it.
///
/// # Errors
///
/// - [`StaticFileError::OpenTask`] — the blocking file-open task failed.
/// - [`StaticFileError::Open`] — opening the file failed (not found, permission denied, etc.).
/// - [`StaticFileError::Metadata`] — reading file metadata failed.
/// - [`StaticFileError::NotAFile`] — the opened path is not a regular file.
/// - [`StaticFileError::Seek`] — seeking to the requested byte range failed.
pub async fn static_response(
    plan: StaticPlan,
    method: &Method,
    request_headers: &HeaderMap,
) -> Result<Response, StaticFileError> {
    let source = plan.source().clone();
    let std_file = tokio::task::spawn_blocking(move || open_static_file(&source))
        .await
        .map_err(StaticFileError::OpenTask)?
        .map_err(StaticFileError::Open)?;
    let mut file = File::from_std(std_file);
    let metadata = file.metadata().await.map_err(StaticFileError::Metadata)?;
    if !metadata.is_file() {
        return Err(StaticFileError::NotAFile);
    }

    let representation = Representation::from_metadata(&plan, &metadata);
    if let Some(status) = representation.precondition_status(method, request_headers) {
        return Ok(representation.empty_response(status));
    }

    let range = representation.selected_range(method, request_headers);
    if matches!(range, SelectedRange::Unsatisfiable) {
        return Ok(representation.range_not_satisfiable());
    }

    let (status, offset, length) = match range {
        SelectedRange::Full | SelectedRange::Unsatisfiable => (StatusCode::OK, 0, metadata.len()),
        SelectedRange::Partial { offset, length } => {
            file.seek(SeekFrom::Start(offset))
                .await
                .map_err(StaticFileError::Seek)?;

            (StatusCode::PARTIAL_CONTENT, offset, length)
        }
    };

    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let reader = file.take(length);
        Body::from_stream(ReaderStream::with_capacity(reader, STREAM_CHUNK_SIZE))
    };

    Ok(representation.response(status, offset, length, body))
}

fn static_error_response(error: StaticFileError) -> Response {
    let status = match &error {
        StaticFileError::Open(error) if error.kind() == io::ErrorKind::NotFound => {
            StatusCode::NOT_FOUND
        }
        StaticFileError::Open(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            StatusCode::FORBIDDEN
        }
        StaticFileError::NotAFile => StatusCode::NOT_FOUND,
        StaticFileError::Open(_)
        | StaticFileError::OpenTask(_)
        | StaticFileError::Metadata(_)
        | StaticFileError::Seek(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };

    text_response(status, "static response unavailable\n")
}

fn runtime_error_response(error: RuntimeError) -> Response {
    let status = match &error {
        RuntimeError::NoIdleWorker
        | RuntimeError::WorkerUnavailable
        | RuntimeError::RequestCancelled
        | RuntimeError::ResponseReceiverClosed
        | RuntimeError::SupervisorClosed
        | RuntimeError::ResponseBufferExhausted
        | RuntimeError::Admission(AdmissionError::Draining | AdmissionError::QueueFull) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        RuntimeError::RequestTimeout => StatusCode::GATEWAY_TIMEOUT,
        RuntimeError::RequestPayloadTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        RuntimeError::Io(_)
        | RuntimeError::Protocol(_)
        | RuntimeError::ResponseProjection(_)
        | RuntimeError::UnexpectedEof
        | RuntimeError::MissingChild(_)
        | RuntimeError::Cleanup { .. } => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };

    if status == StatusCode::PAYLOAD_TOO_LARGE {
        text_response(status, "request too large\n")
    } else {
        text_response(status, "dynamic response unavailable\n")
    }
}

fn request_body_error_response(error: RequestBodyError) -> Response {
    let RequestBodyError::Read(error) = error else {
        return text_response(
            StatusCode::BAD_REQUEST,
            "request trailers are not supported\n",
        );
    };
    let status = body_read_error_status(error.as_ref());

    if status == StatusCode::PAYLOAD_TOO_LARGE {
        text_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large\n")
    } else {
        text_response(StatusCode::BAD_REQUEST, "invalid request body\n")
    }
}

fn body_timeout_response() -> Response {
    text_response(StatusCode::REQUEST_TIMEOUT, "request body timed out\n")
}

fn body_read_error_status(error: &(dyn std::error::Error + 'static)) -> StatusCode {
    if error.is::<LengthLimitError>() {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    }
}

fn redirect_response(status: u16, location: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FOUND);
    let mut response = Response::builder()
        .status(status)
        .body(Body::empty())
        .expect("redirect response status and body are valid");
    let Ok(location) = HeaderValue::from_str(location) else {
        return text_response(StatusCode::BAD_REQUEST, "invalid redirect location\n");
    };

    response.headers_mut().insert(LOCATION, location);
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    insert_date_header(&mut response);

    response
}

/// A request a router declined, which the host answers as php's development
/// server does: the file, or php's 404 page.
struct DeclinedRequest {
    decline: RouterDecline,
    method: Method,
    headers: HeaderMap,
    request_uri: String,
}

impl DeclinedRequest {
    async fn respond(self) -> Response {
        match self.decline {
            RouterDecline::File(plan) => static_response(plan, &self.method, &self.headers)
                .await
                .unwrap_or_else(static_error_response),
            RouterDecline::MethodNotAllowed => {
                let mut response =
                    php_error_page(StatusCode::METHOD_NOT_ALLOWED, &self.request_uri);
                response
                    .headers_mut()
                    .insert(ALLOW, HeaderValue::from_static("GET, HEAD, POST"));
                response
            }
            RouterDecline::Forbidden => text_response(StatusCode::FORBIDDEN, "forbidden\n"),
            // The worker ran the script; nothing reaches here declined.
            RouterDecline::Script | RouterDecline::NotFound => {
                php_error_page(StatusCode::NOT_FOUND, &self.request_uri)
            }
        }
    }
}

/// php's development-server error page (`php_cli_server_send_error_page`,
/// php-src `sapi/cli/php_cli_server.c`, PHP License 3.01).
fn php_error_page(status: StatusCode, request_uri: &str) -> Response {
    const CSS: &str = "<style>\n\
        body { background-color: #fcfcfc; color: #333333; margin: 0; padding:0; }\n\
        h1 { font-size: 1.5em; font-weight: normal; background-color: #9999cc; min-height:2em; line-height:2em; border-bottom: 1px inset black; margin: 0; }\n\
        h1, p { padding-left: 10px; }\n\
        code.url { background-color: #eeeeee; font-family:monospace; padding:0 2px;}\n\
        </style>\n";
    let reason = status.canonical_reason().unwrap_or_default();
    let message = match status {
        StatusCode::BAD_REQUEST => {
            "<p>Your browser sent a request that this server could not understand.</p>".to_string()
        }
        StatusCode::NOT_FOUND => format!(
            "<p>The requested resource <code class=\"url\">{}</code> was not found on this server.</p>",
            escape_html(request_uri)
        ),
        StatusCode::METHOD_NOT_ALLOWED => "<p>Requested method not allowed.</p>".to_string(),
        _ => "<p>The server is temporarily unavailable.</p>".to_string(),
    };
    let body = format!(
        "<!doctype html><html><head><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{} {reason}</title>{CSS}</head><body><h1>{reason}</h1>{message}</body></html>",
        status.as_u16()
    );
    let mut response = text_response(status, body);
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=UTF-8"),
    );
    response
}

/// php's `htmlspecialchars` with `ENT_QUOTES`.
fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#039;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn text_response(status: StatusCode, body: impl Into<String>) -> Response {
    let body = body.into();
    let length = body.len();
    let mut response = Response::builder()
        .status(status)
        .body(Body::from(body))
        .expect("text response status and body are valid");

    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, header_value(length.to_string()));
    insert_date_header(&mut response);

    response
}

fn open_static_file(source: &StaticSource) -> io::Result<std::fs::File> {
    let file = match source {
        StaticSource::PublicRoot {
            public_dir,
            relative_path,
            symlinks: SymlinkPolicy::Deny,
            ..
        } => open_without_symlinks(public_dir, relative_path)?,
        StaticSource::PublicRoot {
            public_dir,
            relative_path,
            ..
        } => public_dir.open(relative_path)?,
        StaticSource::Linked(path) => return std::fs::File::open(path),
    };

    Ok(file.into_std())
}

fn open_without_symlinks(public_dir: &Dir, relative_path: &Path) -> io::Result<cap_std::fs::File> {
    let mut components = relative_path.components().peekable();
    let mut current = public_dir.try_clone()?;

    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "static path is not relative to public root",
            ));
        };

        if components.peek().is_some() {
            current = current.open_dir_nofollow(name)?;
            continue;
        }

        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);

        return current.open_with(name, &options);
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "static path does not name a file",
    ))
}

struct Representation<'a> {
    plan: &'a StaticPlan,
    length: u64,
    etag: Option<String>,
    modified: Option<SystemTime>,
    last_modified: Option<String>,
}

impl<'a> Representation<'a> {
    fn from_metadata(plan: &'a StaticPlan, metadata: &Metadata) -> Self {
        let modified = metadata.modified().ok();

        Self {
            plan,
            length: metadata.len(),
            etag: modified.map(|modified| etag(metadata.len(), modified)),
            last_modified: modified.map(httpdate::fmt_http_date),
            modified,
        }
    }

    fn precondition_status(&self, method: &Method, headers: &HeaderMap) -> Option<StatusCode> {
        if !self.plan.conditional_enabled() {
            return None;
        }

        let if_match = header_combined(headers, IF_MATCH);
        if let Some(value) = if_match.as_deref()
            && value != "*"
            && !self
                .etag
                .as_deref()
                .is_some_and(|etag| strong_match(value, etag))
        {
            return Some(StatusCode::PRECONDITION_FAILED);
        }

        if if_match.is_none()
            && let (Some(value), Some(modified)) =
                (header_combined(headers, IF_UNMODIFIED_SINCE), self.modified)
            && modified_after_date(&value, modified).is_some_and(std::convert::identity)
        {
            return Some(StatusCode::PRECONDITION_FAILED);
        }

        if let Some(value) = header_combined(headers, IF_NONE_MATCH) {
            if value == "*"
                || self
                    .etag
                    .as_deref()
                    .is_some_and(|etag| weak_match(&value, etag))
            {
                return Some(if method == Method::GET || method == Method::HEAD {
                    StatusCode::NOT_MODIFIED
                } else {
                    StatusCode::PRECONDITION_FAILED
                });
            }

            return None;
        }

        if (method == Method::GET || method == Method::HEAD)
            && let (Some(value), Some(modified)) =
                (header_combined(headers, IF_MODIFIED_SINCE), self.modified)
            && modified_after_date(&value, modified).is_some_and(|after| !after)
        {
            return Some(StatusCode::NOT_MODIFIED);
        }

        None
    }

    fn selected_range(&self, method: &Method, headers: &HeaderMap) -> SelectedRange {
        // An empty file has no byte a range could select.
        if method != Method::GET || !self.plan.range_enabled() || self.length == 0 {
            return SelectedRange::Full;
        }

        let Some(value) = header_combined(headers, RANGE) else {
            return SelectedRange::Full;
        };
        let Some(value) = normalize_range_header(&value) else {
            return SelectedRange::Full;
        };

        if !self.if_range_matches(headers) {
            return SelectedRange::Full;
        }

        let ranges = match HttpRange::parse(&value, self.length) {
            Ok(ranges) => ranges,
            Err(HttpRangeParseError::InvalidRange) => return SelectedRange::Full,
            Err(HttpRangeParseError::NoOverlap) => return SelectedRange::Unsatisfiable,
        };

        if ranges.len() != 1 {
            return SelectedRange::Full;
        }

        let range = &ranges[0];

        SelectedRange::Partial {
            offset: range.start,
            length: range.length,
        }
    }

    fn if_range_matches(&self, headers: &HeaderMap) -> bool {
        let Some(value) = header_combined(headers, IF_RANGE) else {
            return true;
        };

        if value.starts_with('"') || value.starts_with("W/\"") {
            return self
                .etag
                .as_deref()
                .is_some_and(|etag| strong_entity_tag_eq(&value, etag));
        }

        self.modified
            .is_some_and(|modified| date_allows_range(&value, modified))
    }

    fn response(&self, status: StatusCode, offset: u64, length: u64, body: Body) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(body)
            .expect("static response status and body are valid");
        let headers = response.headers_mut();

        self.insert_representation_headers(headers);
        headers.insert(CONTENT_LENGTH, header_value(length.to_string()));

        if status == StatusCode::PARTIAL_CONTENT {
            let end = offset + length - 1;
            headers.insert(
                CONTENT_RANGE,
                header_value(format!("bytes {offset}-{end}/{}", self.length)),
            );
        }

        insert_date_header(&mut response);

        response
    }

    fn empty_response(&self, status: StatusCode) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(Body::empty())
            .expect("precondition response status and body are valid");

        self.insert_representation_headers(response.headers_mut());
        insert_date_header(&mut response);

        response
    }

    fn range_not_satisfiable(&self) -> Response {
        let mut response = self.empty_response(StatusCode::RANGE_NOT_SATISFIABLE);

        response.headers_mut().insert(
            CONTENT_RANGE,
            header_value(format!("bytes */{}", self.length)),
        );

        response
    }

    fn insert_representation_headers(&self, headers: &mut HeaderMap) {
        // php's development server names no type for an extension it does not know.
        if !self.plan.mime().is_empty() {
            headers.insert(CONTENT_TYPE, header_value(self.plan.mime()));
        }

        if self.plan.range_enabled() {
            headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        }

        if self.plan.vary_accept_encoding() {
            headers.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
        }

        if let Some(encoding) = self.plan.encoding() {
            headers.insert(CONTENT_ENCODING, HeaderValue::from_static(encoding));
        }

        // Validators the server would ignore only invite stale caching.
        if !self.plan.conditional_enabled() {
            return;
        }

        if let Some(etag) = &self.etag {
            headers.insert(ETAG, header_value(etag));
        }

        if let Some(last_modified) = &self.last_modified {
            headers.insert(LAST_MODIFIED, header_value(last_modified));
        }
    }
}

enum SelectedRange {
    Full,
    Partial { offset: u64, length: u64 },
    Unsatisfiable,
}

fn etag(length: u64, modified: SystemTime) -> String {
    let elapsed = modified.duration_since(UNIX_EPOCH).unwrap_or_default();

    format!(
        "W/\"{length:x}-{:x}-{:x}\"",
        elapsed.as_secs(),
        elapsed.subsec_nanos()
    )
}

fn strong_match(value: &str, etag: &str) -> bool {
    value == "*"
        || value
            .split(',')
            .map(str::trim)
            .any(|candidate| strong_entity_tag_eq(candidate, etag))
}

fn weak_match(value: &str, etag: &str) -> bool {
    value == "*"
        || value
            .split(',')
            .map(str::trim)
            .any(|candidate| weak_entity_tag_eq(candidate, etag))
}

fn strong_entity_tag_eq(left: &str, right: &str) -> bool {
    !left.starts_with("W/") && !right.starts_with("W/") && left == right
}

fn weak_entity_tag_eq(left: &str, right: &str) -> bool {
    left.strip_prefix("W/").unwrap_or(left) == right.strip_prefix("W/").unwrap_or(right)
}

fn modified_after_date(value: &str, modified: SystemTime) -> Option<bool> {
    let Ok(date) = httpdate::parse_http_date(value) else {
        return None;
    };

    let modified_seconds = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let date_seconds = date
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    Some(modified_seconds > date_seconds)
}

fn date_allows_range(value: &str, modified: SystemTime) -> bool {
    modified_after_date(value, modified).is_some_and(|after| !after)
}

fn header_combined(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    let values = headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();

    (!values.is_empty()).then(|| values.join(","))
}

fn normalize_range_header(value: &str) -> Option<String> {
    let (unit, spec) = value.split_once('=')?;

    unit.trim()
        .eq_ignore_ascii_case("bytes")
        .then(|| format!("bytes={spec}"))
}

fn header_value(value: impl AsRef<str>) -> HeaderValue {
    HeaderValue::from_str(value.as_ref()).expect("server-generated header value is valid")
}

fn insert_date_header(response: &mut Response) {
    if response.headers().contains_key(DATE) {
        return;
    }

    response.headers_mut().insert(
        DATE,
        header_value(httpdate::fmt_http_date(SystemTime::now())),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;

    use axum::body::to_bytes;
    use http_body_util::BodyExt;
    use tempfile::TempDir;

    use crate::{ResolverConfig, ServePlan, ServeRequest, ServeResolver};

    #[tokio::test]
    async fn ordinary_body_drop_after_final_frame_is_complete() {
        let contents = Bytes::from_static(b"complete");
        let (mut body, dropped) = OrdinaryResponseBody::new(contents.clone());

        assert_eq!(body.size_hint().exact(), Some(contents.len() as u64));
        assert_eq!(
            body.frame()
                .await
                .expect("body frame")
                .expect("infallible body")
                .into_data()
                .expect("data frame"),
            contents
        );
        assert!(body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(0));
        drop(body);

        assert_eq!(dropped.await, Ok(false));
    }

    #[tokio::test]
    async fn ordinary_body_partial_drop_reports_client_close() {
        let contents = Bytes::from(vec![b'x'; STREAM_CHUNK_SIZE + 1]);
        let (mut body, dropped) = OrdinaryResponseBody::new(contents);

        let first = body
            .frame()
            .await
            .expect("body frame")
            .expect("infallible body")
            .into_data()
            .expect("data frame");
        assert_eq!(first.len(), STREAM_CHUNK_SIZE);
        assert!(!body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(1));
        drop(body);

        assert_eq!(dropped.await, Ok(true));
    }

    #[test]
    fn status_path_must_be_one_absolute_origin_path() {
        let config = HostRouterConfig::new(NonZeroUsize::MIN);

        for path in [
            "status",
            "//status",
            "/status?verbose=1",
            "/status#fragment",
            "/status/{tenant}",
            "/status/*rest",
            "/status/:legacy",
            "/status with space",
            "/status\n",
        ] {
            assert_eq!(
                config.clone().status_route(path).err(),
                Some(HostRouterConfigError::InvalidStatusPath),
                "{path} is not one absolute origin path"
            );
        }

        assert!(config.status_route("/_ripht/status").is_ok());
    }

    #[test]
    fn response_buffer_budget_follows_limit_unless_overridden() {
        let config = HostRouterConfig::new(NonZeroUsize::new(8).expect("body limit"))
            .response_buffer_limit(NonZeroUsize::new(4).expect("response limit"));
        assert_eq!(
            config
                .response_buffer_budget
                .unwrap_or(config.response_buffer_limit),
            NonZeroUsize::new(4).expect("response limit")
        );

        let config = config.response_buffer_budget(NonZeroUsize::new(12).expect("budget"));
        assert_eq!(config.response_buffer_budget, NonZeroUsize::new(12));
    }

    #[test]
    fn response_buffer_budget_rejects_oversubscription_and_releases() {
        let budget = Arc::new(ResponseBufferBudget::new(4));
        let mut first = ResponseBufferLease::new(budget.clone());
        let mut second = ResponseBufferLease::new(budget.clone());

        assert!(first.try_reserve(2).is_ok());
        assert!(second.try_reserve(2).is_ok());
        assert!(matches!(
            second.try_reserve(1),
            Err(RuntimeError::ResponseBufferExhausted)
        ));

        drop(first);

        assert!(second.try_reserve(2).is_ok());
        drop(second);
        assert_eq!(budget.used.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn response_buffer_lease_releases_after_body_drain() {
        let budget = Arc::new(ResponseBufferBudget::new(4));
        let mut lease = ResponseBufferLease::new(budget.clone());
        lease.try_reserve(4).expect("budget reservation");
        let (mut body, dropped) =
            OrdinaryResponseBody::with_lease(Bytes::from_static(b"body"), lease);

        assert_eq!(budget.used.load(Ordering::Acquire), 4);
        assert!(body.frame().await.expect("body frame").is_ok());
        assert!(body.frame().await.is_none());
        assert_eq!(budget.used.load(Ordering::Acquire), 0);
        drop(body);
        assert_eq!(dropped.await, Ok(false));
    }

    #[test]
    fn response_head_preserves_repeated_end_to_end_headers() {
        let head = project_response_head(
            200,
            vec![
                ("set-cookie".to_string(), "one=1".to_string()),
                ("set-cookie".to_string(), "two=2".to_string()),
                ("content-type".to_string(), "text/plain".to_string()),
            ],
        )
        .expect("response head");

        assert_eq!(
            head.headers
                .get_all("set-cookie")
                .iter()
                .map(|value| value.to_str().expect("cookie"))
                .collect::<Vec<_>>(),
            ["one=1", "two=2"]
        );
        assert!(!head.streaming);
    }

    #[test]
    fn response_head_rejects_unsafe_final_metadata() {
        assert!(project_response_head(103, Vec::new()).is_err());
        assert!(project_response_head(999, Vec::new()).is_err());
        for name in [
            "connection",
            "proxy-connection",
            "keep-alive",
            "transfer-encoding",
            "upgrade",
            "te",
            "trailer",
        ] {
            assert!(
                project_response_head(200, vec![(name.to_string(), "value".to_string())]).is_err(),
                "{name} must be rejected"
            );
        }
        assert!(
            project_response_head(
                200,
                vec![
                    ("content-type".to_string(), "text/plain".to_string()),
                    ("content-type".to_string(), "text/html".to_string()),
                ],
            )
            .is_err()
        );
    }

    #[test]
    fn response_head_applies_streaming_and_no_body_length_rules() {
        let streaming = project_response_head(
            200,
            vec![
                (
                    "content-type".to_string(),
                    "text/event-stream; charset=utf-8".to_string(),
                ),
                ("content-length".to_string(), "12".to_string()),
            ],
        )
        .expect("streaming head");
        assert!(streaming.streaming);
        assert_eq!(streaming.content_length, Some(12));
        assert_eq!(streaming.headers[CONTENT_LENGTH], "12");

        assert!(
            project_response_head(
                204,
                vec![
                    ("content-type".to_string(), "text/event-stream".to_string()),
                    ("content-length".to_string(), "0".to_string()),
                ],
            )
            .is_err()
        );
        assert!(
            project_response_head(205, vec![("content-length".to_string(), "1".to_string())],)
                .is_err()
        );
        assert!(
            project_response_head(304, vec![("content-length".to_string(), "42".to_string())],)
                .is_ok()
        );
    }

    fn granted(
        status: u16,
        extra: &[(&str, &str)],
        is_head: bool,
    ) -> (ProjectedHead, Option<String>) {
        let mut fields = vec![("content-type".to_string(), "text/event-stream".to_string())];

        fields.extend(
            extra
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        );

        let head = project_response_head(status, fields).expect("a valid head");
        let channel = granted_channel(&head, is_head);

        (head, channel)
    }

    #[test]
    fn a_grant_is_lifted_out_of_the_head_and_held_only_where_it_can_be() {
        let (head, channel) = granted(200, &[("Ripht-Stream", "orders.7")], false);

        assert_eq!(channel.as_deref(), Some("orders.7"));
        assert!(!head.headers.contains_key(RIPHT_STREAM));

        for (status, extra, is_head) in [
            (
                200,
                &[("ripht-stream", "a"), ("ripht-stream", "b")][..],
                false,
            ),
            (200, &[("ripht-stream", "has space")][..], false),
            (404, &[("ripht-stream", "orders")][..], false),
            (500, &[("ripht-stream", "orders")][..], false),
            (200, &[("ripht-stream", "orders")][..], true),
        ] {
            let (head, channel) = granted(status, extra, is_head);

            assert_eq!(channel, None, "{status} {extra:?} {is_head}");
            assert!(!head.headers.contains_key(RIPHT_STREAM));
        }

        let html = project_response_head(
            200,
            vec![
                ("content-type".to_string(), "text/html".to_string()),
                ("ripht-stream".to_string(), "orders".to_string()),
            ],
        )
        .expect("a valid head");

        assert_eq!(granted_channel(&html, false), None);
        assert!(!html.headers.contains_key(RIPHT_STREAM));
    }

    /// Plain SSE appended to encoded bytes can't be decoded.
    #[test]
    fn only_an_unencoded_or_identity_response_holds() {
        let grant = ("ripht-stream", "orders");

        for (encodings, holds) in [
            (&[][..], true),
            (&[("content-encoding", "identity")][..], true),
            (&[("content-encoding", "Identity ")][..], true),
            (&[("content-encoding", "gzip")][..], false),
            (&[("content-encoding", "identity, gzip")][..], false),
            (
                &[
                    ("content-encoding", "identity"),
                    ("content-encoding", "identity"),
                ][..],
                false,
            ),
        ] {
            let mut extra = encodings.to_vec();

            extra.push(grant);

            let (head, channel) = granted(200, &extra, false);

            assert_eq!(channel.is_some(), holds, "{encodings:?}");
            assert!(!head.headers.contains_key(RIPHT_STREAM));
        }
    }

    #[test]
    fn response_head_requires_one_canonical_content_length() {
        for value in ["", "00", "+1", "1, 1", " 1"] {
            assert!(
                project_response_head(
                    200,
                    vec![("content-length".to_string(), value.to_string())],
                )
                .is_err(),
                "{value:?} must be rejected"
            );
        }
        assert!(
            project_response_head(
                200,
                vec![
                    ("content-length".to_string(), "1".to_string()),
                    ("content-length".to_string(), "1".to_string()),
                ],
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn body_read_errors_distinguish_limit_from_transport() {
        let limit_error = to_bytes(Body::from("too large"), 1)
            .await
            .expect_err("body limit");
        let limit_source = std::error::Error::source(&limit_error).expect("limit source");

        assert_eq!(
            body_read_error_status(limit_source),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            body_read_error_status(&io::Error::new(io::ErrorKind::UnexpectedEof, "truncated")),
            StatusCode::BAD_REQUEST
        );
    }

    struct Fixture {
        _temp: TempDir,
        resolver: ServeResolver,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_symlink_policy(SymlinkPolicy::DenyEscape)
        }

        fn with_symlink_policy(symlinks: SymlinkPolicy) -> Self {
            let temp = TempDir::new().expect("tempdir");
            let public = temp.path().join("public");

            fs::create_dir_all(public.join("assets")).expect("assets dir");
            fs::write(public.join("index.php"), "<?php echo 'front';").expect("front");
            fs::write(public.join("assets/app.css"), "body{}").expect("css");
            fs::write(public.join("assets/app.css.br"), "brotli").expect("brotli");
            fs::write(public.join("assets/app.css.gz"), "gzip").expect("gzip");
            fs::write(public.join("assets/app.css.zst"), "zstd").expect("zstd");

            let config = ResolverConfig {
                symlinks,
                ..ResolverConfig::default()
            };
            let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");

            Self {
                _temp: temp,
                resolver,
            }
        }

        fn plan(&self, accept_encoding: &str) -> StaticPlan {
            let request = ServeRequest::get("/assets/app.css").accept_encoding(accept_encoding);
            let ServePlan::StaticFile(plan) = self.resolver.resolve(&request) else {
                panic!("expected static file");
            };

            plan
        }
    }

    #[tokio::test]
    async fn head_keeps_representation_headers_without_body() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::HEAD,
            &headers(&[(RANGE, "bytes=0-1")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_LENGTH], "6");
        assert_eq!(response.headers()[ACCEPT_RANGES], "bytes");
        assert_eq!(response.headers()[VARY], "Accept-Encoding");
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn range_streams_only_selected_bytes() {
        let fixture = Fixture::new();
        let headers = headers(&[(RANGE, "bytes=0-3")]);
        let response = static_response(fixture.plan(""), &Method::GET, &headers)
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[CONTENT_RANGE], "bytes 0-3/6");
        assert_eq!(body(response).await.as_ref(), b"body");
    }

    #[tokio::test]
    async fn range_unit_is_case_insensitive() {
        let fixture = Fixture::new();
        let headers = headers(&[(RANGE, "BYTES=0-3")]);
        let response = static_response(fixture.plan(""), &Method::GET, &headers)
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(body(response).await.as_ref(), b"body");
    }

    #[tokio::test]
    async fn suffix_and_open_ended_ranges_are_supported() {
        let fixture = Fixture::new();

        for (value, expected) in [
            ("bytes=-2", b"{}".as_slice()),
            ("bytes=4-", b"{}".as_slice()),
        ] {
            let response =
                static_response(fixture.plan(""), &Method::GET, &headers(&[(RANGE, value)]))
                    .await
                    .expect("response");

            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(body(response).await.as_ref(), expected);
        }
    }

    #[tokio::test]
    async fn an_empty_file_is_sent_whole_whatever_the_range() {
        let fixture = Fixture::new();
        fs::write(fixture._temp.path().join("public/assets/app.css"), "").expect("empty file");

        for value in ["bytes=-1", "bytes=0-", "bytes=0-0", "bytes=1-"] {
            let response =
                static_response(fixture.plan(""), &Method::GET, &headers(&[(RANGE, value)]))
                    .await
                    .expect("response");

            assert_eq!(response.status(), StatusCode::OK, "{value}");
            assert_eq!(response.headers()[CONTENT_LENGTH], "0", "{value}");
            assert!(!response.headers().contains_key(CONTENT_RANGE), "{value}");
            assert!(body(response).await.is_empty(), "{value}");
        }
    }

    #[tokio::test]
    async fn multipart_range_falls_back_to_full_response() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=0-1,4-5")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }

    #[tokio::test]
    async fn unsatisfiable_range_reports_current_length() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=20-30")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()[CONTENT_RANGE], "bytes */6");
    }

    #[tokio::test]
    async fn malformed_range_is_ignored() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=bad")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }

    #[tokio::test]
    async fn nonmatching_if_range_ignores_range() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=0-1"), (IF_RANGE, "\"different\"")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }

    #[tokio::test]
    async fn if_none_match_takes_precedence_over_modified_since() {
        let fixture = Fixture::new();
        let initial = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let last_modified = initial.headers()[LAST_MODIFIED].clone();
        let headers = headers(&[
            (IF_NONE_MATCH, "W/\"different\""),
            (IF_MODIFIED_SINCE, last_modified.to_str().unwrap()),
        ]);
        let response = static_response(fixture.plan(""), &Method::GET, &headers)
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn repeated_conditionals_are_combined_before_evaluation() {
        let fixture = Fixture::new();
        let initial = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let etag = initial.headers()[ETAG].clone();
        let headers = repeated_headers(&[
            (IF_NONE_MATCH, "\"different\""),
            (IF_NONE_MATCH, etag.to_str().unwrap()),
        ]);
        let response = static_response(fixture.plan(""), &Method::GET, &headers)
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn matching_if_none_match_returns_not_modified() {
        let fixture = Fixture::new();
        let initial = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let etag = initial.headers()[ETAG].clone();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(IF_NONE_MATCH, etag.to_str().unwrap())]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[ETAG], etag);
    }

    #[tokio::test]
    async fn matching_modified_since_returns_not_modified() {
        let fixture = Fixture::new();
        let initial = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let last_modified = initial.headers()[LAST_MODIFIED].clone();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(IF_MODIFIED_SINCE, last_modified.to_str().unwrap())]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn malformed_conditional_dates_are_ignored() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(IF_MODIFIED_SINCE, "not a date")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn malformed_if_range_date_ignores_range() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=0-1"), (IF_RANGE, "not a date")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }

    #[tokio::test]
    async fn failed_if_match_returns_precondition_failed() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(IF_MATCH, "\"different\"")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
    }

    #[tokio::test]
    async fn validators_describe_replaced_file() {
        let fixture = Fixture::new();
        let plan = fixture.plan("");
        fs::write(
            fixture._temp.path().join("public/assets/app.css"),
            "replacement",
        )
        .expect("replace file");

        let response = static_response(plan, &Method::GET, &HeaderMap::new())
            .await
            .expect("response");

        assert_eq!(response.headers()[CONTENT_LENGTH], "11");
        assert_eq!(body(response).await.as_ref(), b"replacement");
    }

    #[tokio::test]
    async fn encoded_response_varies_and_uses_encoded_length() {
        let fixture = Fixture::new();
        let response = static_response(fixture.plan("br"), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");

        assert_eq!(response.headers()[CONTENT_ENCODING], "br");
        assert_eq!(response.headers()[CONTENT_LENGTH], "6");
        assert_eq!(response.headers()[VARY], "Accept-Encoding");
        assert_eq!(body(response).await.as_ref(), b"brotli");
    }

    #[tokio::test]
    async fn encoded_response_emits_registered_coding_not_storage_suffix() {
        let fixture = Fixture::new();

        for (coding, contents) in [("gzip", b"gzip".as_slice()), ("zstd", b"zstd".as_slice())] {
            let accept_encoding = format!("{coding}, identity;q=0");
            let response = static_response(
                fixture.plan(&accept_encoding),
                &Method::GET,
                &HeaderMap::new(),
            )
            .await
            .expect("encoded response");

            assert_eq!(response.headers()[CONTENT_ENCODING], coding);
            assert_eq!(response.headers()[VARY], "Accept-Encoding");
            assert_eq!(body(response).await.as_ref(), contents);
        }
    }

    #[tokio::test]
    async fn host_error_responses_are_sanitized_and_length_delimited() {
        let cases = [
            (
                runtime_error_response(RuntimeError::RequestTimeout),
                StatusCode::GATEWAY_TIMEOUT,
                "dynamic response unavailable\n",
            ),
            (
                runtime_error_response(RuntimeError::UnexpectedEof),
                StatusCode::BAD_GATEWAY,
                "dynamic response unavailable\n",
            ),
            (
                runtime_error_response(RuntimeError::Admission(AdmissionError::QueueFull)),
                StatusCode::SERVICE_UNAVAILABLE,
                "dynamic response unavailable\n",
            ),
            (
                runtime_error_response(RuntimeError::WorkerUnavailable),
                StatusCode::SERVICE_UNAVAILABLE,
                "dynamic response unavailable\n",
            ),
            (
                runtime_error_response(RuntimeError::ResponseBufferExhausted),
                StatusCode::SERVICE_UNAVAILABLE,
                "dynamic response unavailable\n",
            ),
            (
                runtime_error_response(RuntimeError::RequestPayloadTooLarge {
                    length: 65,
                    limit: 64,
                }),
                StatusCode::PAYLOAD_TOO_LARGE,
                "request too large\n",
            ),
            (
                static_error_response(StaticFileError::Open(io::Error::new(
                    io::ErrorKind::NotFound,
                    "/private/machine/path",
                ))),
                StatusCode::NOT_FOUND,
                "static response unavailable\n",
            ),
        ];

        for (response, status, expected_body) in cases {
            assert_eq!(response.status(), status);
            assert_eq!(
                response.headers()[CONTENT_LENGTH],
                expected_body.len().to_string()
            );
            assert_eq!(body(response).await.as_ref(), expected_body.as_bytes());
        }
    }

    #[tokio::test]
    async fn clocked_responses_include_date_header() {
        let fixture = Fixture::new();
        let ok = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let not_found = text_response(StatusCode::NOT_FOUND, "not found\n");
        let redirect = redirect_response(308, "/docs/");

        for response in [ok, not_found, redirect] {
            assert!(response.headers().contains_key(DATE));
        }
    }

    #[tokio::test]
    async fn large_file_is_emitted_in_bounded_frames() {
        let fixture = Fixture::new();
        let contents = vec![b'x'; STREAM_CHUNK_SIZE * 3];
        fs::write(
            fixture._temp.path().join("public/assets/app.css"),
            &contents,
        )
        .expect("large file");

        let mut response = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let first_frame = response
            .body_mut()
            .frame()
            .await
            .expect("body frame")
            .expect("file read")
            .into_data()
            .expect("data frame");

        assert!(first_frame.len() <= STREAM_CHUNK_SIZE);
        assert_eq!(
            response.headers()[CONTENT_LENGTH],
            contents.len().to_string()
        );
    }

    #[tokio::test]
    async fn deleted_selection_returns_structured_open_error() {
        let fixture = Fixture::new();
        let plan = fixture.plan("");
        fs::remove_file(fixture._temp.path().join("public/assets/app.css")).expect("remove file");

        let error = static_response(plan, &Method::GET, &HeaderMap::new())
            .await
            .expect_err("open must fail");

        assert!(matches!(error, StaticFileError::Open(_)));
    }

    #[test]
    fn static_failure_taxonomy_separates_refusals_from_host_failures() {
        assert!(
            !StaticFileError::Open(io::Error::from(io::ErrorKind::NotFound,)).is_server_failure()
        );
        assert!(!StaticFileError::NotAFile.is_server_failure());
        assert!(StaticFileError::Open(io::Error::from(io::ErrorKind::Other)).is_server_failure());
        assert!(
            StaticFileError::Metadata(io::Error::from(io::ErrorKind::Other)).is_server_failure()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_absolute_link_inside_the_public_root_is_served() {
        let fixture = Fixture::new();
        let public = fixture._temp.path().join("public");
        for suffix in ["", ".br"] {
            std::os::unix::fs::symlink(
                public.join(format!("assets/app.css{suffix}")),
                public.join(format!("current.txt{suffix}")),
            )
            .expect("absolute link");
        }

        for (accept_encoding, content) in [("", "body{}"), ("br", "brotli")] {
            let request = ServeRequest::get("/current.txt").accept_encoding(accept_encoding);
            let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
                panic!("expected static file");
            };
            let response = static_response(plan, &Method::GET, &HeaderMap::new())
                .await
                .expect("response");

            // The type is that of the file the link leads to.
            assert_eq!(response.headers()[CONTENT_TYPE], "text/css");
            assert_eq!(body(response).await, content);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_development_server_follows_an_absolute_link_inside_the_public_root() {
        let fixture = Fixture::new();
        let public = fixture._temp.path().join("public");
        std::os::unix::fs::symlink(public.join("assets/app.css"), public.join("current.txt"))
            .expect("absolute link");
        let config = ResolverConfig {
            mode: crate::ServeMode::DevelopmentServer,
            ..ResolverConfig::default()
        };
        let resolver = ServeResolver::new(fixture._temp.path(), &config).expect("resolver");

        let ServePlan::StaticFile(plan) = resolver.resolve(&ServeRequest::get("/current.txt"))
        else {
            panic!("expected static file");
        };
        let response = static_response(plan, &Method::GET, &HeaderMap::new())
            .await
            .expect("response");

        // `php -S` takes the type from the requested name.
        assert_eq!(
            response.headers()[CONTENT_TYPE],
            "text/plain; charset=UTF-8"
        );
        assert_eq!(body(response).await, "body{}");
    }

    /// An operating system stops at a number of links, 32 on macOS, where other
    /// lookups still go on.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_path_through_many_links_sends_the_file_that_was_checked() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new();
        let public = fixture._temp.path().join("public");
        for folder in [".git/objects", ".git/pages", "pages", "real"] {
            fs::create_dir_all(public.join(folder)).expect("folder");
        }
        fs::write(public.join("pages/index.html"), "public").expect("public page");
        fs::write(public.join(".git/pages/index.html"), "hidden").expect("hidden page");
        for (link, target) in [
            ("self", "."),
            ("objects", ".git/objects"),
            // Taken as text, this names `pages`; followed, `.git/pages`.
            ("wd", "objects/../pages"),
            ("real/again", "../self/real"),
            ("real/wd", "../.git/pages"),
        ] {
            symlink(target, public.join(link)).expect("folder link");
        }

        for links in 0..=45 {
            for uri in [
                format!("/{}wd/", "self/".repeat(links)),
                format!("/{}wd/index.html", "self/".repeat(links)),
                format!("/real/{}wd/", "again/".repeat(links)),
                format!("/real/{}wd/index.html", "again/".repeat(links)),
            ] {
                let ServePlan::StaticFile(plan) =
                    fixture.resolver.resolve(&ServeRequest::get(&uri))
                else {
                    continue;
                };
                let response = static_response(plan, &Method::GET, &HeaderMap::new()).await;
                if let Ok(response) = response {
                    assert_eq!(body(response).await, "public", "{links} links: {uri}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacement_symlink_cannot_escape_public_root() {
        for policy in [SymlinkPolicy::Deny, SymlinkPolicy::DenyEscape] {
            let fixture = Fixture::with_symlink_policy(policy);
            let plan = fixture.plan("");
            let public_file = fixture._temp.path().join("public/assets/app.css");
            let outside_file = fixture._temp.path().join("outside-secret.txt");

            fs::write(&outside_file, "outside secret").expect("outside file");
            fs::remove_file(&public_file).expect("remove selected file");
            std::os::unix::fs::symlink(&outside_file, &public_file).expect("replacement symlink");

            let error = static_response(plan, &Method::GET, &HeaderMap::new())
                .await
                .expect_err("capability open must reject escape");

            assert!(matches!(error, StaticFileError::Open(_)));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacement_internal_symlink_obeys_policy() {
        let allowed = Fixture::with_symlink_policy(SymlinkPolicy::DenyEscape);
        let allowed_plan = allowed.plan("");
        let allowed_assets = allowed._temp.path().join("public/assets");

        fs::write(allowed_assets.join("other.css"), "inside").expect("inside file");
        fs::remove_file(allowed_assets.join("app.css")).expect("remove selected file");
        std::os::unix::fs::symlink("other.css", allowed_assets.join("app.css"))
            .expect("internal symlink");

        let response = static_response(allowed_plan, &Method::GET, &HeaderMap::new())
            .await
            .expect("internal symlink remains beneath root");

        assert_eq!(body(response).await.as_ref(), b"inside");

        let denied = Fixture::with_symlink_policy(SymlinkPolicy::Deny);
        let denied_plan = denied.plan("");
        let denied_assets = denied._temp.path().join("public/assets");

        fs::write(denied_assets.join("other.css"), "inside").expect("inside file");
        fs::remove_file(denied_assets.join("app.css")).expect("remove selected file");
        std::os::unix::fs::symlink("other.css", denied_assets.join("app.css"))
            .expect("internal symlink");

        let error = static_response(denied_plan, &Method::GET, &HeaderMap::new())
            .await
            .expect_err("deny policy must reject internal symlink");

        assert!(matches!(error, StaticFileError::Open(_)));
    }

    fn headers(values: &[(axum::http::header::HeaderName, &str)]) -> HeaderMap {
        values
            .iter()
            .map(|(name, value)| (name.clone(), HeaderValue::from_str(value).unwrap()))
            .collect()
    }

    fn repeated_headers(values: &[(axum::http::header::HeaderName, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();

        for (name, value) in values {
            headers.append(name, HeaderValue::from_str(value).unwrap());
        }

        headers
    }

    async fn body(response: Response) -> axum::body::Bytes {
        to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
    }
}
