use super::ResponseHeader;

/// Instruction a [`ResponseSink`] returns after handling headers, a body
/// chunk, a flush, or finish.
///
/// | Variant | Effect on response delivery |
/// |---|---|
/// | [`Continue`](Self::Continue) | Keep delivering output normally |
/// | [`Closed`](Self::Closed) | Client disconnected: stop delivery and set `client_closed` on [`ExecutionReport`](crate::ExecutionReport) |
/// | [`Abort`](Self::Abort) | Sink error: stop delivery and record [`AbortReason::SinkFailure`] on [`ExecutionReport`](crate::ExecutionReport) |
///
/// For CLI requests, returning either `Closed` or `Abort` stops the PHP script
/// with exit status `255` and `connection_status()` reporting an abort (just
/// like `php-cli` on a broken pipe), unless the script called
/// `ignore_user_abort(true)`. For web requests, `Closed` while the response is
/// still open stops the script the same way (matching PHP-FPM), whereas `Abort`
/// or a disconnect after `fastcgi_finish_request()` lets the script finish
/// while discarding further output.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkResult {
    /// Continue delivering response data.
    Continue,
    /// The client or reader disconnected; stop delivery and abort an open
    /// script unless `ignore_user_abort(true)` is set.
    Closed,
    /// The sink failed; stop delivery and record [`AbortReason::SinkFailure`].
    Abort,
}

/// Cause recorded when response delivery stops early.
///
/// Passed to [`ResponseSink::abort`] and stored in
/// [`ExecutionReport::abort_reason`](crate::ExecutionReport::abort_reason).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    /// The sink returned [`SinkResult::Closed`] or the host called
    /// [`ExecutionControl::mark_client_closed`](crate::ExecutionControl::mark_client_closed).
    ClientClosed,
    /// The sink returned [`SinkResult::Abort`].
    SinkFailure,
    /// The host cancelled the request via
    /// [`ExecutionControl::cancel`](crate::ExecutionControl::cancel).
    HostAbort,
    /// The cooperative request deadline configured in
    /// [`ExecutionOptions`](crate::ExecutionOptions) expired.
    DeadlineExceeded,
}

/// Receives HTTP status, headers, and body chunks live as PHP produces them.
///
/// Implement this trait and pass it to
/// [`Engine::execute_with_sink`](crate::Engine::execute_with_sink) or
/// [`Engine::execute_with_sink_and_options`](crate::Engine::execute_with_sink_and_options)
/// to stream responses straight into your own HTTP server, socket, or buffer
/// without waiting for PHP to finish.
///
/// # Call order
///
/// ```text
/// send_headers            once, before the first body byte
/// write                   zero or more times
/// flush                   whenever PHP flushes (interleaved with write)
/// finish                  once on normal completion   ─┐ exactly one ends
/// abort(reason)           once on early stop          ─┘ delivery
/// ```
///
/// `is_finished` is a read-only check that the engine may query after delivery
/// ends.
///
/// Panics inside `send_headers`, `write`, or `flush` (which PHP calls directly)
/// are contained before crossing back into C and recorded in
/// [`ExecutionReport::callback_panics`](crate::ExecutionReport::callback_panics).
/// Panics inside `finish` or `abort` during post-request finalization propagate
/// to the caller once the engine is cleanly back between requests.
///
/// # Examples
///
/// A minimal sink that counts response body bytes:
///
/// ```
/// use ripht_php_sapi::{AbortReason, ResponseHeader, ResponseSink, SinkResult};
///
/// #[derive(Default)]
/// struct Counter {
///     bytes: usize,
///     done: bool,
/// }
///
/// impl ResponseSink for Counter {
///     fn send_headers(&mut self, _status: u16, _headers: &[ResponseHeader]) -> SinkResult {
///         SinkResult::Continue
///     }
///     fn write(&mut self, bytes: &[u8]) -> SinkResult {
///         self.bytes += bytes.len();
///         SinkResult::Continue
///     }
///     fn flush(&mut self) -> SinkResult { SinkResult::Continue }
///     fn finish(&mut self) -> SinkResult { self.done = true; SinkResult::Continue }
///     fn abort(&mut self, _reason: AbortReason) {}
///     fn is_finished(&self) -> bool { self.done }
/// }
/// ```
pub trait ResponseSink {
    /// Receives the HTTP status code and response headers once, before any
    /// body chunk.
    fn send_headers(
        &mut self,
        status: u16,
        headers: &[ResponseHeader],
    ) -> SinkResult;

    /// Receives one chunk of response body bytes as PHP writes it.
    fn write(&mut self, bytes: &[u8]) -> SinkResult;

    /// Called when PHP flushes its output buffer (for example via `flush()`).
    fn flush(&mut self) -> SinkResult;

    /// Called once when response delivery completes normally, including when a
    /// script calls `fastcgi_finish_request()` while continuing background work.
    fn finish(&mut self) -> SinkResult;

    /// Called once when delivery terminates early for `reason`. No further
    /// body chunks are delivered afterwards.
    fn abort(&mut self, reason: AbortReason);

    /// Returns `true` once this sink has finished its response.
    fn is_finished(&self) -> bool;

    /// Called right after a [`ScriptRouter`](crate::ScriptRouter) returns
    /// `false` with [`then_script`](crate::ScriptRouter::then_script) disabled.
    ///
    /// Signals that the host should answer the request itself (for example by
    /// serving a static file) rather than sending whatever the router emitted.
    /// Runs before [`finish`](Self::finish); defaults to a no-op.
    fn decline(&mut self) {}
}
