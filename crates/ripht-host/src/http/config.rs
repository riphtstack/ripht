use super::*;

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
/// - Memory for all request bodies together ([`Self::request_body_budget`]), and how
///   long to wait for a client that stops sending one ([`Self::request_body_timeout`]).
/// - Memory for one buffered PHP response ([`Self::response_buffer_limit`]) and
///   for all of them together ([`Self::response_buffer_budget`]).
/// - Optional built-in status endpoint ([`Self::with_status_path`], [`Self::status_body`]).
/// - Optional held Server-Sent Events streams ([`Self::held_streams`]).
/// - Reverse proxies that name the client in `X-Forwarded-*` headers
///   ([`Self::trusted_proxies`]).
///
/// # Examples
///
/// ```
/// use std::num::NonZeroUsize;
/// use ripht_host::{HeldStreams, HostRouterConfig};
///
/// let config = HostRouterConfig::new(NonZeroUsize::new(8 * 1024 * 1024).expect("8 MiB"))
///     .with_status_path("/_ripht/status")?
///     .held_streams(HeldStreams::default());
///
/// assert_eq!(config.status_path(), Some("/_ripht/status"));
/// # Ok::<(), ripht_host::HostRouterConfigError>(())
/// ```
#[derive(Clone)]
pub struct HostRouterConfig {
    pub(crate) request_body_limit: NonZeroUsize,
    request_body_budget: Option<NonZeroUsize>,
    pub(crate) request_body_timeout: Duration,
    pub(crate) response_buffer_limit: NonZeroUsize,
    response_buffer_budget: Option<NonZeroUsize>,
    pub(super) status_path: Option<String>,
    pub(super) status_body: Option<StatusBody>,
    pub(super) held_streams: Option<HeldStreams>,
    pub(super) trusted_proxies: TrustedProxies,
}

impl std::fmt::Debug for HostRouterConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostRouterConfig")
            .field("request_body_limit", &self.request_body_limit)
            .field("request_body_budget", &self.request_body_budget)
            .field("request_body_timeout", &self.request_body_timeout)
            .field("response_buffer_limit", &self.response_buffer_limit)
            .field("response_buffer_budget", &self.response_buffer_budget)
            .field("status_path", &self.status_path)
            .field("status_body", &self.status_body.as_ref().map(|_| "custom"))
            .field("held_streams", &self.held_streams)
            .field("trusted_proxies", &self.trusted_proxies)
            .finish()
    }
}

impl HostRouterConfig {
    /// Creates router settings with a maximum request-body size (`request_body_limit`)
    /// and the default of every other setting. A larger body gets
    /// `413 Content Too Large`.
    ///
    /// Starting a [`ServerBuilder`](crate::ServerBuilder) refuses a size over
    /// [`MAX_BODY_BYTES`](crate::MAX_BODY_BYTES) (128 MiB) with
    /// [`ServeError::RequestBodyLimit`](crate::ServeError::RequestBodyLimit).
    pub fn new(request_body_limit: NonZeroUsize) -> Self {
        Self {
            request_body_limit,
            request_body_budget: None,
            request_body_timeout: Duration::from_secs(60),
            response_buffer_limit: MAX_BODY_BYTES,
            response_buffer_budget: None,
            status_path: None,
            status_body: None,
            held_streams: None,
            trusted_proxies: TrustedProxies::default(),
        }
    }

    /// Replaces the maximum request-body size given to [`Self::new`], which has the
    /// same maximum.
    #[must_use]
    pub fn request_body_limit(mut self, limit: NonZeroUsize) -> Self {
        self.request_body_limit = limit;
        self
    }

    /// Sets the byte budget all request bodies share, from a body's first byte
    /// until a worker has it (default: four times the size limit).
    ///
    /// A request is read whole before it takes a worker or a place in the
    /// queue. One whose next bytes do not fit gets `503 Service Unavailable` with
    /// `Retry-After`, so the uploads already here can finish. Each such refusal
    /// also ends every upload that has not received another hundredth of the size
    /// limit within five times [`Self::request_body_timeout`] with
    /// `408 Request Timeout`, so the next one finds room. A budget under the size
    /// limit counts as the size limit.
    #[must_use]
    pub fn request_body_budget(mut self, budget: NonZeroUsize) -> Self {
        self.request_body_budget = Some(budget);
        self
    }

    /// Sets how long the server waits for the next bytes of a request body
    /// (default 60 seconds) before it returns `408 Request Timeout`.
    ///
    /// An upload that keeps sending may take any time while
    /// [`Self::request_body_budget`] has room. When another upload is refused for
    /// lack of budget, one that has not received another hundredth of the size
    /// limit within five times this timeout ends with `408`.
    ///
    /// The time PHP takes counts from the end of the body, against
    /// [`PoolConfigBuilder::request_timeout`](crate::PoolConfigBuilder::request_timeout).
    ///
    /// Starting a [`ServerBuilder`](crate::ServerBuilder) refuses a zero timeout
    /// with [`ServeError::RequestBodyTimeout`](crate::ServeError::RequestBodyTimeout).
    #[must_use]
    pub fn request_body_timeout(mut self, timeout: Duration) -> Self {
        self.request_body_timeout = timeout;
        self
    }

    pub(super) fn request_body_limits(&self) -> RequestBodyLimits {
        let limit = self.request_body_limit.get();
        let budget = self
            .request_body_budget
            .map_or(limit.saturating_mul(4), |budget| budget.get().max(limit));

        RequestBodyLimits {
            size: limit,
            timeout: self.request_body_timeout,
            budget: Arc::new(ByteBudget::new(budget)),
            refusals: tokio::sync::watch::Sender::new(()),
        }
    }

    pub(super) fn response_budget(&self) -> Arc<ByteBudget> {
        let limit = self.response_buffer_limit.get();
        let budget = self
            .response_buffer_budget
            .map_or(limit.saturating_mul(4), |budget| budget.get().max(limit));

        Arc::new(ByteBudget::new(budget))
    }

    /// Sets the maximum buffered body size in bytes for a single non-streaming
    /// PHP response (default 128 MiB).
    ///
    /// Responses with `Content-Type: text/event-stream` stream directly and are
    /// not buffered against this limit.
    ///
    /// Starting a [`ServerBuilder`](crate::ServerBuilder) refuses a size over
    /// [`MAX_BODY_BYTES`](crate::MAX_BODY_BYTES) (128 MiB) with
    /// [`ServeError::ResponseBufferLimit`](crate::ServeError::ResponseBufferLimit).
    pub fn response_buffer_limit(mut self, limit: NonZeroUsize) -> Self {
        self.response_buffer_limit = limit;
        self
    }

    /// Sets the total byte budget shared across all concurrently buffered
    /// non-streaming PHP responses handled by this router.
    ///
    /// Defaults to four times [`Self::response_buffer_limit`]. Does not
    /// count SSE streams or memory inside PHP worker processes. Requests that
    /// exceed the budget receive `503 Service Unavailable`. A budget under the
    /// size limit counts as the size limit.
    pub fn response_buffer_budget(mut self, budget: NonZeroUsize) -> Self {
        self.response_buffer_budget = Some(budget);
        self
    }

    /// How many streams the router holds at once.
    pub(crate) fn stream_limit(&self) -> usize {
        self.held_streams.map_or(0, HeldStreams::limit)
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

    /// Sets the reverse proxies whose `X-Forwarded-*` headers are trusted
    /// (default: none).
    ///
    /// For a request from one of them, PHP sees the client the headers name in
    /// `REMOTE_ADDR`, `HTTPS`, `HTTP_HOST` and `SERVER_PORT` instead of the
    /// proxy. A header that cannot be read, such as `X-Forwarded-Proto: gopher`,
    /// gets `400 Bad Request`, because the request would otherwise count as the
    /// proxy's own.
    #[must_use]
    pub fn trusted_proxies(mut self, proxies: TrustedProxies) -> Self {
        self.trusted_proxies = proxies;
        self
    }

    /// Returns the configured status endpoint path, if enabled.
    #[must_use]
    pub fn status_path(&self) -> Option<&str> {
        self.status_path.as_deref()
    }

    /// Exposes a JSON health/status endpoint at `path` (for example `"/_ripht/status"`).
    ///
    /// Handled directly by the host without taking a worker slot or queue
    /// permit, so monitoring still gets a response when the PHP pool is busy.
    ///
    /// # Errors
    ///
    /// Returns [`HostRouterConfigError::InvalidStatusPath`] if `path` is not a
    /// single absolute origin path starting with `/` (no `//`, scheme, host,
    /// query, fragment, whitespace, or router syntax `{`, `}`, `*`, `:`).
    pub fn with_status_path(
        mut self,
        path: impl Into<String>,
    ) -> Result<Self, HostRouterConfigError> {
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
    /// [`RequestRoute::Status`]. Has no effect unless [`Self::with_status_path`] is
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

pub(super) struct HostRouterState<I, P, F> {
    pub(super) runtime: SharedHostRuntime<I, P>,
    pub(super) adapter_factory: F,
    pub(super) request_body_limits: RequestBodyLimits,
    pub(super) response_buffer_limit: NonZeroUsize,
    pub(super) response_buffer_budget: Arc<ByteBudget>,
    pub(super) status_body: Option<StatusBody>,
    pub(super) streams: StreamGrants,
    pub(super) trusted_proxies: Arc<TrustedProxies>,
}

/// What a server does with a `Ripht-Stream` grant: hold it on the hub, or, with
/// held streams off, drop it and warn the first time.
#[derive(Clone)]
pub(super) enum StreamGrants {
    Held(StreamHub),
    Off(Arc<AtomicBool>),
}

impl StreamGrants {
    /// Tries to hold `channel`; `None` when this server holds no streams.
    pub(super) fn hold(&self, channel: &str) -> Option<HoldAttempt> {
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
            request_body_limits: self.request_body_limits.clone(),
            response_buffer_limit: self.response_buffer_limit,
            response_buffer_budget: self.response_buffer_budget.clone(),
            status_body: self.status_body.clone(),
            streams: self.streams.clone(),
            trusted_proxies: self.trusted_proxies.clone(),
        }
    }
}

/// Bytes that every body of one kind on this server may take together.
pub(super) struct ByteBudget {
    pub(super) limit: usize,
    pub(super) used: AtomicUsize,
}

impl ByteBudget {
    pub(super) fn new(limit: usize) -> Self {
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

/// One body's share of a [`ByteBudget`], given back on drop.
pub(super) struct ByteLease {
    budget: Arc<ByteBudget>,
    held: usize,
}

impl ByteLease {
    pub(super) fn new(budget: Arc<ByteBudget>) -> Self {
        Self { budget, held: 0 }
    }

    /// Whether `bytes` more fit in the budget; if so, this lease holds them.
    pub(super) fn try_reserve(&mut self, bytes: usize) -> bool {
        let reserved = self.budget.try_reserve(bytes);
        if reserved {
            self.held += bytes;
        }

        reserved
    }
}

impl Drop for ByteLease {
    fn drop(&mut self) {
        if self.held == 0 {
            return;
        }

        let previous = self.budget.used.fetch_sub(self.held, Ordering::AcqRel);
        debug_assert!(previous >= self.held);
    }
}
