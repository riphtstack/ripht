//! Request-completion records and PHP call traces emitted by the host.
//!
//! Every HTTP request handled by [`host_router`](crate::host_router) produces
//! one [`RequestCompletion`] (and, when function tracing recorded calls, one
//! preceding [`RequestTrace`] sharing the same [`RequestId`]) on the host's
//! [`HostFact`](crate::HostFact) event stream.
//!
//! These are plain, serializable data types suited for access logging,
//! metrics, and OpenTelemetry-style span export. Request paths are stripped of
//! query strings, fragments, and control characters so secrets in query
//! parameters cannot leak into access logs.
//!
//! PHP's own messages ([`PhpExecutionReport::messages`]) keep their text, which
//! can quote request data, secrets included, as in PHP's error log. The host
//! also logs each one as a `tracing` event of the target `ripht::php`, unless
//! [`RuntimeAdapter::reports_messages`](crate::RuntimeAdapter::reports_messages)
//! returns `true`.

use std::fmt;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::{PhpExecutionReport, PhpTrace};

/// Nonzero, host-unique identifier assigned to one HTTP request.
///
/// Links a [`RequestTrace`] to its matching [`RequestCompletion`], and matches
/// [`HostCall::request_id`](crate::HostCall::request_id) inside host-call
/// handlers.
///
/// ```
/// use ripht_host::RequestId;
///
/// assert!(RequestId::new(0).is_none());
/// let id = RequestId::new(42).expect("nonzero");
/// assert_eq!(id.get(), 42);
/// ```
#[derive(Clone, Copy, Debug, Deserialize, Hash, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct RequestId(NonZeroU64);

impl RequestId {
    /// Creates a request ID from a nonzero integer, returning `None` for `0`.
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        match NonZeroU64::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Returns the raw nonzero integer ID used in worker frames and logs.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl From<NonZeroU64> for RequestId {
    fn from(value: NonZeroU64) -> Self {
        Self(value)
    }
}

impl From<RequestId> for NonZeroU64 {
    fn from(value: RequestId) -> Self {
        value.0
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// How the host router handled a request.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RequestRoute {
    /// Served directly from disk as a static file.
    Static,
    /// Handled by the built-in status endpoint configured via [`HostRouterConfig::with_status_path`](crate::HostRouterConfig::with_status_path).
    Status,
    /// Executed the configured PHP front controller (`public/index.php`).
    FrontController,
    /// Executed a `.php` file directly under `public/`.
    ScriptFile,
    /// Returned a redirect (such as adding a trailing slash to a directory).
    Redirect,
    /// No static file or PHP route matched (`404`).
    NotFound,
    /// The HTTP method was not allowed for the target (`405`).
    MethodNotAllowed,
    /// Client `Accept-Encoding` refused every available static representation (`406`).
    NotAcceptable,
    /// The request URL or body was malformed (`400`).
    BadRequest,
    /// Blocked by host policy, such as a hidden file (`/.env`) or escaping symlink (`403`).
    Forbidden,
    /// Request failed before routing finished (for example declared HTTP trailers).
    RequestError,
}

impl RequestRoute {
    /// Returns the lowercase snake_case route name used in JSON access logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Status => "status",
            Self::FrontController => "front_controller",
            Self::ScriptFile => "script_file",
            Self::Redirect => "redirect",
            Self::NotFound => "not_found",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::NotAcceptable => "not_acceptable",
            Self::BadRequest => "bad_request",
            Self::Forbidden => "forbidden",
            Self::RequestError => "request_error",
        }
    }

    pub(crate) const fn needs_php(self) -> bool {
        matches!(self, Self::FrontController | Self::ScriptFile)
    }
}

impl fmt::Display for RequestRoute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Final result of processing a request.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RequestOutcome {
    /// Response finished sending and worker cleanup succeeded normally.
    Completed,
    /// Refused by the server: queue full (`503`), body too large, policy denial, or PHP's
    /// response replaced because the server holds no more streams (`503`).
    Rejected,
    /// Internal host error before a more specific cause was recorded, or a file that could
    /// not be sent to its end.
    ServerError,
    /// The HTTP client disconnected before the full response was delivered.
    ClientClosed,
    /// Request exceeded the configured request timeout (`504` before headers, or cut stream),
    /// or its body stopped arriving (`408`).
    Timeout,
    /// Stopped by host shutdown or explicit request cancellation.
    Canceled,
    /// Writing response bytes to the worker sink failed.
    SinkFailure,
    /// Worker process crashed, exited unexpectedly, or had a transport error.
    WorkerError,
    /// Request or response framing/validation failed between host and worker.
    ProjectionError,
    /// The request bodies on this server filled the budget they share (`503`).
    RequestBodyBudgetExhausted,
    /// The buffered responses on this server filled the budget they share (`503`).
    /// One response over its own limit is a [`Self::ProjectionError`].
    ResponseBufferExhausted,
    /// Cleaning up or reaping the worker after the request failed.
    CleanupError,
}

impl RequestOutcome {
    /// Returns the lowercase snake_case outcome name used in JSON access logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Rejected => "rejected",
            Self::ServerError => "server_error",
            Self::ClientClosed => "client_closed",
            Self::Timeout => "timeout",
            Self::Canceled => "canceled",
            Self::SinkFailure => "sink_failure",
            Self::WorkerError => "worker_error",
            Self::ProjectionError => "projection_error",
            Self::RequestBodyBudgetExhausted => "request_body_budget_exhausted",
            Self::ResponseBufferExhausted => "response_buffer_exhausted",
            Self::CleanupError => "cleanup_error",
        }
    }

    pub(crate) const fn rank(self) -> u8 {
        match self {
            Self::Completed => 0,
            Self::Rejected => 1,
            Self::Canceled => 2,
            Self::ClientClosed => 3,
            Self::WorkerError => 4,
            Self::ProjectionError => 5,
            Self::RequestBodyBudgetExhausted
            | Self::ResponseBufferExhausted
            | Self::ServerError => 6,
            Self::SinkFailure => 7,
            Self::CleanupError => 8,
            Self::Timeout => 9,
        }
    }
}

impl fmt::Display for RequestOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Complete access-log record emitted after a request finishes sending and
/// any PHP worker cleanup is done.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RequestCompletion {
    /// Unique identifier for this request.
    pub request_id: RequestId,
    /// HTTP method (for example `"GET"`, `"POST"`).
    pub method: String,
    /// Sanitized request path with query string, fragment, and control characters removed
    /// (capped at 4 KiB).
    pub path: String,
    /// Which route handled the request (static file, PHP front controller, status, etc.).
    pub route: RequestRoute,
    /// HTTP status code sent to the client, or `499` when the client disconnected
    /// before its response.
    pub status_code: u16,
    /// Total end-to-end request duration observed by the host, in nanoseconds.
    pub duration_ns: u64,
    /// Total response body bytes written to the client.
    pub response_bytes: u64,
    /// `true` if the client disconnected before receiving the full response.
    pub client_closed: bool,
    /// Final host classification for how the request ended.
    pub outcome: RequestOutcome,
    /// Detailed PHP execution report (exit status, `fastcgi_finish_request()` post-finish
    /// duration, PHP warnings/errors) for dynamic requests; `None` for static or status requests.
    pub php: Option<PhpExecutionReport>,
}

/// PHP function call tree correlated to one HTTP request.
///
/// Published as [`HostFact::RequestTraced`](crate::HostFact::RequestTraced)
/// immediately before the matching [`RequestCompletion`].
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RequestTrace {
    /// Request identifier matching [`RequestCompletion::request_id`].
    pub request_id: RequestId,
    /// Recorded PHP call tree, timestamps, and optional argument/return types.
    pub trace: PhpTrace,
}

impl RequestTrace {
    /// Pairs a worker-recorded [`PhpTrace`] with its [`RequestId`].
    #[must_use]
    pub fn new(request_id: RequestId, trace: PhpTrace) -> Self {
        Self { request_id, trace }
    }
}
