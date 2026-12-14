use super::ResponseHeader;

/// What the engine should do after a sink callback.
///
/// | Return | Effect on the request |
/// |---|---|
/// | `Continue` | Keep delivering |
/// | `Closed` | Treat the client as gone: delivery stops, the report records `client_closed` |
/// | `Abort` | Delivery stops with [`AbortReason::SinkFailure`] recorded on the report |
///
/// A CLI script stops after either, as php-cli does when a write to stdout
/// fails: exit status 255 and `connection_status()` reporting the abort,
/// unless the script called `ignore_user_abort(true)`, in which case it runs
/// to its end with its later output discarded. A web script stops the same
/// way, without the exit status, on `Closed` before its response finished, as
/// php-fpm's does when its client is gone; after `Abort`, or once the response
/// finished, it keeps running. The outcome lands in the [`ExecutionReport`].
///
/// [`ExecutionReport`]: crate::execution::ExecutionReport
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkResult {
    /// Keep delivering response data.
    Continue,
    /// The receiving end is gone; stop delivery and stop the script, unless it
    /// set `ignore_user_abort` or its web response already finished.
    Closed,
    /// The sink failed; stop delivery and record a sink failure.
    Abort,
}

/// Why response delivery stopped early.
///
/// Reported through [`ResponseSink::abort`] and
/// [`ExecutionReport::abort_reason`](crate::execution::ExecutionReport::abort_reason).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    /// The sink reported the client disconnected ([`SinkResult::Closed`]).
    ClientClosed,
    /// The sink returned [`SinkResult::Abort`].
    SinkFailure,
    /// The host cancelled the request via
    /// [`ExecutionControl::cancel`](crate::execution::ExecutionControl::cancel).
    HostAbort,
    /// The request deadline passed
    /// ([`ExecutionOptions`](crate::execution::ExecutionOptions) — observed
    /// at output edges, not preemptively).
    DeadlineExceeded,
}

/// Receives the response as PHP produces it.
///
/// The host-control counterpart to buffered execution: pass an
/// implementation to
/// [`Engine::execute_with_sink`](crate::Engine::execute_with_sink)
/// and stream status, headers, and body straight to your transport.
///
/// # Call order
///
/// ```text
/// send_headers            once, before the first body byte reaches you
/// write                   zero or more times
/// flush                   whenever PHP flushes (interleaved with write)
/// finish                  once on success   ─┐ exactly one of these
/// abort(reason)           once on failure   ─┘ ends delivery
/// ```
///
/// `is_finished` is a query, not an event — the engine may consult it after
/// delivery ends.
///
/// # Examples
///
/// A sink that counts body bytes and never interferes:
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
///
/// Panics in sink calls made while PHP runs (headers, writes, flushes)
/// are contained and recorded on the report's `callback_panics`. Panics in
/// the post-request calls (`finish`/`abort` during finalization) propagate
/// to the caller — the engine has already been restored by then.
pub trait ResponseSink {
    /// Delivers the response status and complete header set, once, before
    /// any body bytes.
    fn send_headers(
        &mut self,
        status: u16,
        headers: &[ResponseHeader],
    ) -> SinkResult;

    /// Delivers one chunk of body output.
    fn write(&mut self, bytes: &[u8]) -> SinkResult;

    /// PHP flushed its output buffer; forward or ignore as your transport
    /// needs.
    fn flush(&mut self) -> SinkResult;

    /// The response completed normally (including an early
    /// `fastcgi_finish_request()` — the script may still be running).
    fn finish(&mut self) -> SinkResult;

    /// Delivery ended early; `reason` says why. Terminal — no further calls
    /// deliver data.
    fn abort(&mut self, reason: AbortReason);

    /// Whether this sink considers the response complete.
    fn is_finished(&self) -> bool;

    /// A [`ScriptRouter`](crate::ScriptRouter) declined the request and no
    /// script runs after it: the host answers the request itself, so what
    /// the router produced is not the response. Called before
    /// [`finish`](Self::finish), right after the router returns; the default
    /// does nothing.
    fn decline(&mut self) {}
}
