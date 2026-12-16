use std::time::Duration;

use super::{AbortReason, ExecutionMessage};

/// What happened to a sink-executed request, from the host's point of view.
///
/// Returned by
/// [`Engine::execute_with_sink`](crate::Engine::execute_with_sink)
/// and its `_and_options` sibling. The response itself went to your
/// [`ResponseSink`](crate::ResponseSink); this is the outcome.
///
/// # Reading the flags
///
/// | Situation | `php_success` | `finalized_early` | `aborted` | `client_closed` | `timed_out` |
/// |---|---|---|---|---|---|
/// | Clean request | `true` | `false` | `false` | `false` | `false` |
/// | Script called `fastcgi_finish_request()` then kept working | `true` | `true` | `false` | `false` | `false` |
/// | Sink said the client left ([`SinkResult::Closed`](crate::SinkResult::Closed)) | either | either | `false` | `true` | `false` |
/// | Host cancelled or deadline passed | either | either | `true` | `false` | deadline: `true` |
/// | Script fatal / non-zero `exit()` | `false` | — | — | — | — |
///
/// The flags are independent facts, not exclusive states — a request can
/// finish early *and* time out afterwards. A closed client is not an
/// abort at the report level, though the sink itself still receives
/// `abort(ClientClosed)`. When `aborted` is set, `abort_reason` names the
/// cause (deadline takes precedence over host cancellation).
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct ExecutionReport {
    /// HTTP status the response carried (200 unless the script changed it).
    pub status_code: u16,
    /// PHP's exit status: 0 for success, the `exit($n)` value otherwise.
    pub exit_status: i32,
    /// True when the script ran to completion with exit status 0.
    pub php_success: bool,
    /// The script finalized its response early via
    /// `fastcgi_finish_request()`; see [`post_finish_duration`](Self::post_finish_duration).
    pub finalized_early: bool,
    /// Response delivery stopped before a normal finish;
    /// [`abort_reason`](Self::abort_reason) says why.
    pub aborted: bool,
    /// The client is gone — reported by the sink or by
    /// [`ExecutionControl::mark_client_closed`](crate::ExecutionControl::mark_client_closed).
    /// Delivery stopped; a script whose response was still open stopped at
    /// its next output unless it set `ignore_user_abort`.
    pub client_closed: bool,
    /// The request deadline passed. Deadlines are cooperative — the script
    /// was not interrupted, but delivery stopped at the next output edge.
    pub timed_out: bool,
    /// How long the script kept running after `fastcgi_finish_request()`;
    /// `None` when the response was never finalized early.
    pub post_finish_duration: Option<Duration>,
    /// First cause of the abort when [`aborted`](Self::aborted) is set.
    pub abort_reason: Option<AbortReason>,
    /// Engine and script diagnostics (warnings, notices, `error_log()`
    /// output) collected during the request.
    pub messages: Vec<ExecutionMessage>,
    /// The request's call tree, drained at teardown when the tracer is
    /// registered.
    ///
    /// `Some` says the engine can trace, not that anything was traced: a
    /// registered tracer attaches a tree to every request, empty when the
    /// selection matched nothing. Read
    /// [`nodes`](crate::FunctionTrace::nodes) for that question.
    ///
    /// A public field is safe here: the struct is `#[non_exhaustive]` and its
    /// constructor is crate-private, so neither matching nor construction
    /// breaks.
    pub trace: Option<super::FunctionTrace>,

    /// SAPI callback sites whose bodies panicked during this request.
    /// Empty for a clean request; non-empty means the response may be
    /// partial even though the request completed.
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
