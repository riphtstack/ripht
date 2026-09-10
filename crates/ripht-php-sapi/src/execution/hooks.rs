use std::path::Path;

use super::message::ExecutionMessage;
use super::result::ExecutionResult;

/// What to do with the PHP output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputAction {
    /// Keep the chunk: it stays in the buffered [`ExecutionResult`] body in
    /// addition to whatever the hook did with it.
    ///
    /// [`ExecutionResult`]: crate::execution::ExecutionResult
    Continue,
    /// The hook consumed the chunk: it is dropped from the buffered result
    /// body. This does **not** stop script execution or further output —
    /// it only controls buffering of this chunk.
    Done,
}

/// Hooks that observe nothing — the default for plain
/// [`execute`](crate::RiphtSapi::execute).
pub struct NoOpHooks;

impl ExecutionHooks for NoOpHooks {}

/// Adapts a closure into [`ExecutionHooks`] whose `on_output` consumes the
/// output ([`OutputAction::Done`]).
///
/// Despite the name, this does **not** stream: through
/// [`execute_with_hooks`](crate::RiphtSapi::execute_with_hooks) the closure
/// runs once, after the request completes, with the full buffered output.
/// For chunk-by-chunk delivery use
/// [`execute_streaming`](crate::RiphtSapi::execute_streaming) or a
/// [`ResponseSink`](crate::ResponseSink).
pub struct StreamingCallback<F> {
    output_fn: F,
}

impl<F> StreamingCallback<F>
where
    F: FnMut(&[u8]),
{
    /// Wraps `output_fn`; see the type docs for when it runs.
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

/// Callbacks observing the request lifecycle, in call order:
///
/// ```text
/// on_context_created → on_request_starting → on_request_started
///   → on_script_executing → [script runs; on_flush fires on flushes]
///   → on_script_executed(success) → on_request_finishing
///   → on_header* → on_status → on_php_message* → on_output
///   → on_request_finished(&result)
/// ```
///
/// Every method has a default, so implement only what you need. Panics in
/// hook methods called from engine callbacks (like `on_flush`) are
/// contained and recorded; panics in host-side methods tear the request
/// down cleanly and propagate to the caller.
pub trait ExecutionHooks {
    /// Called after server context is created.
    fn on_context_created(&mut self) {}
    /// Called just before PHP request startup.
    fn on_request_starting(&mut self) {}
    /// Called once PHP request startup succeeded.
    fn on_request_started(&mut self) {}

    /// Called before script execution begins.
    fn on_script_executing(&mut self, script_path: &Path) {
        let _ = script_path;
    }

    /// Called after script execution completes.
    fn on_script_executed(&mut self, success: bool) {
        let _ = success;
    }

    /// Called with the complete buffered output after the request finishes.
    ///
    /// The return value decides whether the chunk stays in the buffered
    /// [`ExecutionResult`] body ([`OutputAction::Continue`]) or is treated
    /// as consumed and dropped from it ([`OutputAction::Done`]); it never
    /// affects script execution itself.
    ///
    /// [`ExecutionResult`]: crate::execution::ExecutionResult
    fn on_output(&mut self, data: &[u8]) -> OutputAction {
        let _ = data;

        OutputAction::Continue
    }

    /// Called when PHP flushes output.
    fn on_flush(&mut self) {}

    /// Called for each response header. Return false to suppress the header.
    fn on_header(&mut self, name: &str, value: &str) -> bool {
        let _ = (name, value);
        true
    }

    /// Called when HTTP status code is set.
    fn on_status(&mut self, code: u16) {
        let _ = code;
    }

    /// Called for PHP errors, warnings, and notices.
    fn on_php_message(&mut self, message: &ExecutionMessage) {
        let _ = message;
    }

    /// Reserved: the engine does not currently call this method.
    ///
    /// It exists for forward compatibility with connection-liveness
    /// checks; today, client-disconnect signaling goes through
    /// [`ExecutionControl::mark_client_closed`](crate::ExecutionControl::mark_client_closed)
    /// or a sink returning [`SinkResult::Closed`](crate::SinkResult::Closed).
    fn is_connection_alive(&self) -> bool {
        true
    }

    /// Called before php_request_shutdown.
    fn on_request_finishing(&mut self) {}

    /// Called after request completes with the final result.
    fn on_request_finished(&mut self, result: &ExecutionResult) {
        let _ = result;
    }
}
