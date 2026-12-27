use std::path::Path;

use super::message::ExecutionMessage;
use super::result::ExecutionResult;

/// Decides whether [`ExecutionHooks::on_output`] leaves the response body in
/// [`ExecutionResult`] or consumes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputAction {
    /// Keep the bytes in [`ExecutionResult::body`] in addition to whatever the
    /// hook did with them.
    Continue,
    /// Treat the bytes as consumed and leave [`ExecutionResult::body`] empty.
    /// Does not stop script execution.
    Done,
}

/// Default [`ExecutionHooks`] implementation that observes nothing.
///
/// Used internally by [`Engine::execute`](crate::Engine::execute).
pub struct NoOpHooks;

impl ExecutionHooks for NoOpHooks {}

/// Wraps a closure as [`ExecutionHooks`] whose [`on_output`](ExecutionHooks::on_output)
/// consumes the response body ([`OutputAction::Done`]).
///
/// Through [`Engine::execute_with_hooks`](crate::Engine::execute_with_hooks),
/// the closure runs once after the request finishes with the complete buffered
/// body — it does **not** stream chunks while PHP runs. To receive chunks live
/// as PHP writes them, use
/// [`Engine::execute_streaming`](crate::Engine::execute_streaming) or implement
/// [`ResponseSink`](crate::ResponseSink).
pub struct StreamingCallback<F> {
    output_fn: F,
}

impl<F> StreamingCallback<F>
where
    F: FnMut(&[u8]),
{
    /// Wraps `output_fn` so it receives the buffered output once the request
    /// finishes.
    pub fn new(output_fn: F) -> Self {
        Self { output_fn }
    }
}

impl<F> ExecutionHooks for StreamingCallback<F>
where
    F: FnMut(&[u8]),
{
    fn on_output(&mut self, data: &[u8]) -> OutputAction {
        (self.output_fn)(data);
        OutputAction::Done
    }
}

/// Lifecycle callbacks for observing a single request run with
/// [`Engine::execute_with_hooks`](crate::Engine::execute_with_hooks).
///
/// Methods fire in this order:
///
/// ```text
/// on_context_created -> on_request_starting -> on_request_started
///   -> on_script_executing -> [script runs; on_flush fires on PHP flush()]
///   -> on_script_executed(success) -> on_request_finishing
///   -> on_header* -> on_status -> on_php_message* -> on_output
///   -> on_request_finished(&result)
/// ```
///
/// Every method has a default no-op implementation, so you only override the
/// callbacks you care about. Panics inside `on_flush` (which PHP triggers
/// directly) are contained and recorded in [`ExecutionResult::callback_panics`];
/// panics in the remaining Rust-side hooks tear down the PHP request cleanly
/// and propagate to the caller.
pub trait ExecutionHooks {
    /// Runs after the internal request context is built, before PHP starts the
    /// request.
    fn on_context_created(&mut self) {}
    /// Runs immediately before `php_request_startup`.
    fn on_request_starting(&mut self) {}
    /// Runs after `php_request_startup` and per-request INI overrides succeed.
    fn on_request_started(&mut self) {}

    /// Runs right before executing `script_path`.
    fn on_script_executing(&mut self, script_path: &Path) {
        let _ = script_path;
    }

    /// Runs immediately after the PHP script finishes. `success` is `true`
    /// when PHP's exit status is `0`.
    fn on_script_executed(&mut self, success: bool) {
        let _ = success;
    }

    /// Runs with the buffered response body after the PHP request finishes.
    ///
    /// Return [`OutputAction::Continue`] to keep the bytes in
    /// [`ExecutionResult::body`], or [`OutputAction::Done`] to leave the
    /// result body empty.
    fn on_output(&mut self, data: &[u8]) -> OutputAction {
        let _ = data;

        OutputAction::Continue
    }

    /// Runs whenever PHP flushes output (for example via `flush()`).
    fn on_flush(&mut self) {}

    /// Runs once for each response header PHP sent. Return `false` to omit the
    /// header from [`ExecutionResult::headers`].
    fn on_header(&mut self, name: &str, value: &str) -> bool {
        let _ = (name, value);
        true
    }

    /// Runs with the final HTTP status code PHP produced.
    fn on_status(&mut self, code: u16) {
        let _ = code;
    }

    /// Runs once for each PHP diagnostic (error, warning, notice, or
    /// `error_log()` message) captured during the request.
    fn on_php_message(&mut self, message: &ExecutionMessage) {
        let _ = message;
    }

    /// Reserved hook for connection checks; not invoked by the engine.
    ///
    /// To notify PHP that a client disconnected, call
    /// [`ExecutionControl::mark_client_closed`](crate::ExecutionControl::mark_client_closed)
    /// or return [`SinkResult::Closed`](crate::SinkResult::Closed) from a
    /// [`ResponseSink`](crate::ResponseSink).
    fn is_connection_alive(&self) -> bool {
        true
    }

    /// Runs right before `php_request_shutdown`.
    fn on_request_finishing(&mut self) {}

    /// Runs last with the assembled [`ExecutionResult`].
    fn on_request_finished(&mut self, result: &ExecutionResult) {
        let _ = result;
    }
}
