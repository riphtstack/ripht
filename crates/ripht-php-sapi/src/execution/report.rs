use std::time::Duration;

use super::{AbortReason, ExecutionMessage};

/// Summary of a request executed with a streaming [`ResponseSink`](crate::ResponseSink).
///
/// Returned by [`Engine::execute_with_sink`](crate::Engine::execute_with_sink)
/// and [`Engine::execute_with_sink_and_options`](crate::Engine::execute_with_sink_and_options).
/// Response headers and body bytes were streamed directly to your sink; this
/// struct reports the final status, exit code, diagnostics, optional function
/// trace, and lifecycle flags.
///
/// # Reading the flags
///
/// | Scenario | `php_success` | `finalized_early` | `aborted` | `client_closed` | `timed_out` |
/// |---|---|---|---|---|---|
/// | Normal completion | `true` | `false` | `false` | `false` | `false` |
/// | Script called `fastcgi_finish_request()` and kept working | `true` | `true` | `false` | `false` | `false` |
/// | Sink returned [`SinkResult::Closed`](crate::SinkResult::Closed) or client closed | either | either | `false` | `true` | `false` |
/// | Host cancelled or deadline passed | either | either | `true` | `false` | `true` on deadline |
/// | Fatal error or non-zero `exit()` | `false` | — | — | — | — |
///
/// Flags record independent facts rather than mutually exclusive states — for
/// example, a request can finish early via `fastcgi_finish_request()` and still
/// exceed its deadline during post-finish work. A closed client sets
/// `client_closed` without setting `aborted` (though your sink still receives
/// `abort(AbortReason::ClientClosed)`). When `aborted` is `true`,
/// [`abort_reason`](Self::abort_reason) identifies the first cause (deadline
/// takes precedence over host cancellation).
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct ExecutionReport {
    /// Final HTTP status code (`200` unless the PHP script set another status,
    /// or `500` on an uncaught fatal error before headers were sent).
    pub status_code: u16,
    /// PHP exit status: `0` for normal completion, the argument passed to
    /// `exit($n)`, or `255` after a fatal error.
    pub exit_status: i32,
    /// `true` when PHP finished with exit status `0`.
    pub php_success: bool,
    /// `true` when the PHP script ended the HTTP response early via
    /// `fastcgi_finish_request()`; see [`post_finish_duration`](Self::post_finish_duration).
    pub finalized_early: bool,
    /// `true` when response delivery stopped early due to a sink abort, host
    /// cancellation, or deadline; see [`abort_reason`](Self::abort_reason).
    pub aborted: bool,
    /// `true` when the client disconnected (reported by
    /// [`SinkResult::Closed`](crate::SinkResult::Closed) or
    /// [`ExecutionControl::mark_client_closed`](crate::ExecutionControl::mark_client_closed)).
    /// Delivery stops, and an open script also stops at its next output unless
    /// it called `ignore_user_abort(true)`.
    pub client_closed: bool,
    /// `true` when the request's cooperative deadline expired. Delivery stops
    /// at the next output check; the PHP script itself is not preemptively
    /// interrupted.
    pub timed_out: bool,
    /// Wall time PHP spent running after `fastcgi_finish_request()`, or `None`
    /// if the response was not finalized early.
    pub post_finish_duration: Option<Duration>,
    /// First cause of early termination when [`aborted`](Self::aborted) is
    /// `true`.
    pub abort_reason: Option<AbortReason>,
    /// PHP diagnostics (fatal errors, warnings, notices, and `error_log()`
    /// output) captured during the request.
    pub messages: Vec<ExecutionMessage>,
    /// Per-function call tree collected during the request when the engine was
    /// started with [`SapiConfig::function_tracing`](crate::SapiConfig::function_tracing).
    ///
    /// `Some` means tracing is enabled on the engine; the trace's
    /// [`nodes()`](crate::FunctionTrace::nodes) slice is empty if no functions
    /// matched the active [`TracePatterns`](crate::TracePatterns).
    pub trace: Option<super::FunctionTrace>,

    /// SAPI callback names whose Rust bodies panicked during this request and
    /// were contained before crossing back into C. Empty for a clean request;
    /// non-empty means the delivered response may be incomplete.
    pub callback_panics: Vec<&'static str>,
}

impl ExecutionReport {
    pub(crate) fn new(parts: ExecutionReportParts) -> Self {
        Self {
            status_code: parts.status_code,
            exit_status: parts.exit_status,
            php_success: parts.php_success,
            finalized_early: parts.finalized_early,
            aborted: parts.aborted,
            client_closed: parts.client_closed,
            timed_out: parts.timed_out,
            post_finish_duration: parts.post_finish_duration,
            abort_reason: parts.abort_reason,
            messages: parts.messages,
            trace: parts.trace,
            callback_panics: parts.callback_panics,
        }
    }
}

pub(crate) struct ExecutionReportParts {
    pub(crate) trace: Option<super::FunctionTrace>,
    pub(crate) status_code: u16,
    pub(crate) exit_status: i32,
    pub(crate) php_success: bool,
    pub(crate) finalized_early: bool,
    pub(crate) aborted: bool,
    pub(crate) client_closed: bool,
    pub(crate) timed_out: bool,
    pub(crate) post_finish_duration: Option<Duration>,
    pub(crate) abort_reason: Option<AbortReason>,
    pub(crate) messages: Vec<ExecutionMessage>,
    pub(crate) callback_panics: Vec<&'static str>,
}
