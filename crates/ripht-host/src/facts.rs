//! Immutable host observation values.
//!
//! These values describe completed work. They carry no transport, callback,
//! process-control, runtime, or subscription authority.

use std::fmt;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::{PhpExecutionReport, PhpTrace};

/// Host-generated identity for one request.
#[derive(Clone, Copy, Debug, Deserialize, Hash, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct RequestId(NonZeroU64);

impl RequestId {
    /// Creates a request identity from a nonzero integer.
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        match NonZeroU64::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Returns the integer representation used by worker frames and logs.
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

/// Route selected for a completed request.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RequestRoute {
    /// A static file response.
    Static,
    /// The host status response.
    Status,
    /// PHP front-controller execution.
    FrontController,
    /// Direct PHP script-file execution.
    ScriptFile,
    /// A canonical path redirect.
    Redirect,
    /// No route matched.
    NotFound,
    /// The route rejected the request method.
    MethodNotAllowed,
    /// The route could not satisfy content negotiation.
    NotAcceptable,
    /// The request target or body was invalid.
    BadRequest,
    /// Route policy denied the request.
    Forbidden,
    /// Routing ended before a more specific classification was available.
    RequestError,
}

impl RequestRoute {
    /// Returns the stable lowercase route name.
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

/// Terminal outcome of a completed request.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RequestOutcome {
    /// Response delivery and host cleanup completed normally.
    Completed,
    /// Admission or request policy rejected the request.
    Rejected,
    /// Host processing failed before a more specific outcome was available.
    ServerError,
    /// The client closed before response delivery completed.
    ClientClosed,
    /// The request deadline elapsed.
    Timeout,
    /// Host shutdown or cancellation stopped the request.
    Cancelled,
    /// The response sink failed.
    SinkFailure,
    /// Worker execution or transport failed.
    WorkerError,
    /// Request or response projection failed.
    ProjectionError,
    /// The configured response buffer was exhausted.
    ResponseBufferExhausted,
    /// Owned request or worker cleanup failed.
    CleanupError,
}

impl RequestOutcome {
    /// Returns the stable lowercase outcome name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Rejected => "rejected",
            Self::ServerError => "server_error",
            Self::ClientClosed => "client_closed",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::SinkFailure => "sink_failure",
            Self::WorkerError => "worker_error",
            Self::ProjectionError => "projection_error",
            Self::ResponseBufferExhausted => "response_buffer_exhausted",
            Self::CleanupError => "cleanup_error",
        }
    }

    pub(crate) const fn rank(self) -> u8 {
        match self {
            Self::Completed => 0,
            Self::Rejected => 1,
            Self::Cancelled => 2,
            Self::ClientClosed => 3,
            Self::WorkerError => 4,
            Self::ProjectionError => 5,
            Self::ResponseBufferExhausted | Self::ServerError => 6,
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

/// Immutable facts recorded after response delivery and host cleanup finish.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RequestCompletion {
    /// Host-generated request identity.
    pub request_id: RequestId,
    /// HTTP method as received by the host.
    pub method: String,
    /// Bounded request path with query, fragment, and controls removed.
    pub path: String,
    /// Selected host route.
    pub route: RequestRoute,
    /// Final HTTP response status.
    pub status_code: u16,
    /// Host-observed request duration in nanoseconds.
    pub duration_ns: u64,
    /// Response body bytes observed by the host.
    pub response_bytes: u64,
    /// Whether the client closed before response delivery completed.
    pub client_closed: bool,
    /// Terminal host outcome.
    pub outcome: RequestOutcome,
    /// PHP completion facts for a dynamic request.
    pub php: Option<PhpExecutionReport>,
}

/// One request-correlated PHP call tree.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RequestTrace {
    /// Host-generated request identity.
    pub request_id: RequestId,
    /// Worker-recorded PHP call tree.
    pub trace: PhpTrace,
}

impl RequestTrace {
    /// Correlates a worker-recorded PHP call tree with its host request.
    #[must_use]
    pub fn new(request_id: RequestId, trace: PhpTrace) -> Self {
        Self { request_id, trace }
    }
}
