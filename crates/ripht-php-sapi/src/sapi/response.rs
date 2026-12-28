//! Built-in [`ResponseSink`] implementations ([`BufferedResponseSink`] and
//! [`StreamingResponseSink`]) and the internal per-request response state
//! machine.

use std::cell::Cell;

use crate::execution::{AbortReason, ResponseHeader, ResponseSink, SinkResult};

/// One-way delivery outcome for a single PHP request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DeliveryPhase {
    #[default]
    Open,
    Finished {
        early: bool,
    },
    Aborted(AbortReason),
    ClientClosed,
}

/// The one-way response state machine every request moves through.
///
/// ```text
/// open ──finish(early)────────► finished     (terminal)
///   │──abort(reason)──────────► aborted      (terminal)
///   └──mark_client_closed─────► client-gone  (terminal)
/// ```
///
/// Terminal states are mutually exclusive and first-wins: once any is set,
/// later transitions return `false`, and only an open response is written,
/// flushed or finished.
#[derive(Debug, Default)]
pub(crate) struct ResponseLifecycle {
    headers_finalized: Cell<bool>,
    phase: Cell<DeliveryPhase>,
}

impl ResponseLifecycle {
    pub(crate) fn headers_finalized(&self) -> bool {
        self.headers_finalized.get()
    }

    pub(crate) fn finalize_headers(&self) -> bool {
        !self
            .headers_finalized
            .replace(true)
    }

    pub(crate) fn is_open(&self) -> bool {
        self.phase.get() == DeliveryPhase::Open
    }

    /// Leaves the open state for `phase`; `false` once it was left.
    fn leave_open(&self, phase: DeliveryPhase) -> bool {
        let open = self.is_open();
        if open {
            self.phase.set(phase);
        }
        open
    }

    pub(crate) fn finish(&self, early: bool) -> bool {
        self.leave_open(DeliveryPhase::Finished { early })
    }

    pub(crate) fn abort(&self, reason: AbortReason) -> bool {
        self.leave_open(DeliveryPhase::Aborted(reason))
    }

    pub(crate) fn mark_client_closed(&self) -> bool {
        self.leave_open(DeliveryPhase::ClientClosed)
    }

    pub(crate) fn finalized_early(&self) -> bool {
        self.phase.get() == DeliveryPhase::Finished { early: true }
    }

    pub(crate) fn aborted(&self) -> bool {
        matches!(self.phase.get(), DeliveryPhase::Aborted(_))
    }

    pub(crate) fn client_closed(&self) -> bool {
        self.phase.get() == DeliveryPhase::ClientClosed
    }

    pub(crate) fn abort_reason(&self) -> Option<AbortReason> {
        match self.phase.get() {
            DeliveryPhase::Aborted(reason) => Some(reason),
            _ => None,
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        matches!(self.phase.get(), DeliveryPhase::Finished { .. })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SinkPhase {
    #[default]
    Open,
    Finished,
    Aborted,
}

impl SinkPhase {
    fn status(self) -> SinkResult {
        match self {
            Self::Aborted => SinkResult::Abort,
            Self::Open | Self::Finished => SinkResult::Continue,
        }
    }

    fn refuse_write(self) -> Option<SinkResult> {
        match self {
            Self::Open => None,
            Self::Finished => Some(SinkResult::Closed),
            Self::Aborted => Some(SinkResult::Abort),
        }
    }

    fn finish(&mut self) -> SinkResult {
        match *self {
            Self::Aborted => SinkResult::Abort,
            Self::Finished => SinkResult::Closed,
            Self::Open => {
                *self = Self::Finished;
                SinkResult::Continue
            }
        }
    }

    fn abort(&mut self) {
        if *self == Self::Open {
            *self = Self::Aborted;
        }
    }
}

/// A [`ResponseSink`] that buffers the entire PHP response body in memory.
///
/// Used internally by [`Engine::execute`](crate::Engine::execute). Because
/// [`Engine::execute_with_sink`](crate::Engine::execute_with_sink) consumes
/// its sink by value, use a custom [`ResponseSink`] holding shared state (such
/// as `Arc<Mutex<Vec<u8>>>`) if you need to read output back from
/// `execute_with_sink`, or use [`BufferedResponseSink`] directly when driving
/// the trait yourself.
///
/// # `finish` and `take_output`
///
/// Calling [`finish`](ResponseSink::finish) moves the accumulated bytes into a
/// finalized buffer; [`take_output`](Self::take_output) drains the finalized
/// buffer after `finish()` or the in-progress buffer before it. Writes after
/// `finish()` return [`SinkResult::Closed`], and [`abort`](ResponseSink::abort)
/// clears buffered bytes so a subsequent `take_output()` returns an empty
/// vector.
///
/// # Examples
///
/// ```
/// use ripht_php_sapi::{BufferedResponseSink, ResponseSink, SinkResult};
///
/// let mut sink = BufferedResponseSink::with_capacity(64);
/// assert_eq!(sink.write(b"hello"), SinkResult::Continue);
/// assert_eq!(sink.finish(), SinkResult::Continue);
/// assert_eq!(sink.take_output(), b"hello");
/// ```
pub struct BufferedResponseSink {
    output: Vec<u8>,
    finalized_output: Vec<u8>,
    phase: SinkPhase,
}

impl BufferedResponseSink {
    /// Creates an empty buffered sink with `capacity` bytes preallocated.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            output: Vec::with_capacity(capacity),
            finalized_output: Vec::new(),
            phase: SinkPhase::Open,
        }
    }

    /// Returns the allocated capacity of the in-progress buffer, in bytes.
    pub fn capacity(&self) -> usize {
        self.output.capacity()
    }

    /// Returns the number of bytes currently held in the pre-finish buffer.
    pub fn len(&self) -> usize {
        self.output.len()
    }

    /// Returns `true` if the pre-finish buffer contains no bytes.
    pub fn is_empty(&self) -> bool {
        self.output.is_empty()
    }

    /// Reserves space for at least `additional` more bytes in the buffer.
    pub fn reserve(&mut self, additional: usize) {
        self.output
            .reserve(additional);
    }

    /// Drains and returns the buffered body (the finalized body after
    /// [`finish`](ResponseSink::finish), or the in-progress buffer before it),
    /// leaving the sink empty.
    pub fn take_output(&mut self) -> Vec<u8> {
        if self.phase == SinkPhase::Finished {
            std::mem::take(&mut self.finalized_output)
        } else {
            std::mem::take(&mut self.output)
        }
    }
}

/// A [`ResponseSink`] that passes each PHP output chunk to a closure as PHP
/// writes it.
///
/// Headers, flushes, and completion are handled automatically. Used internally
/// by [`Engine::execute_streaming`](crate::Engine::execute_streaming) and
/// [`Engine::execute_streaming_fallible`](crate::Engine::execute_streaming_fallible).
pub struct StreamingResponseSink<F> {
    output: F,
    phase: SinkPhase,
}

impl<F> StreamingResponseSink<F>
where
    F: FnMut(&[u8]),
{
    /// Creates a streaming sink that invokes `output` for each body chunk PHP
    /// writes.
    pub fn new(output: F) -> Self {
        Self {
            output,
            phase: SinkPhase::Open,
        }
    }
}

impl<F> StreamingResponseSink<FallibleOutput<F>>
where
    F: FnMut(&[u8]) -> SinkResult,
{
    pub(crate) fn fallible(output: F) -> Self {
        Self {
            output: FallibleOutput(output),
            phase: SinkPhase::Open,
        }
    }
}

impl<F> ResponseSink for StreamingResponseSink<F>
where
    F: FnMut(&[u8]),
{
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        self.phase.status()
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        if let Some(refused) = self.phase.refuse_write() {
            return refused;
        }

        (self.output)(bytes);
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        self.phase.status()
    }

    fn finish(&mut self) -> SinkResult {
        self.phase.finish()
    }

    fn abort(&mut self, _reason: AbortReason) {
        self.phase.abort();
    }
}

/// Internal adapter wrapping a fallible chunk closure as a [`ResponseSink`].
pub(crate) struct FallibleOutput<F>(pub(crate) F);

impl<F> ResponseSink for StreamingResponseSink<FallibleOutput<F>>
where
    F: FnMut(&[u8]) -> SinkResult,
{
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        self.phase.status()
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        if let Some(refused) = self.phase.refuse_write() {
            return refused;
        }

        (self.output.0)(bytes)
    }

    fn flush(&mut self) -> SinkResult {
        self.phase.status()
    }

    fn finish(&mut self) -> SinkResult {
        self.phase.finish()
    }

    fn abort(&mut self, _reason: AbortReason) {
        self.phase.abort();
    }
}

impl ResponseSink for BufferedResponseSink {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        self.phase.status()
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        if let Some(refused) = self.phase.refuse_write() {
            return refused;
        }

        self.output
            .extend_from_slice(bytes);
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        self.phase.status()
    }

    fn finish(&mut self) -> SinkResult {
        let result = self.phase.finish();
        if result == SinkResult::Continue {
            self.finalized_output = std::mem::take(&mut self.output);
        }
        result
    }

    fn abort(&mut self, _reason: AbortReason) {
        if self.phase == SinkPhase::Open {
            self.phase = SinkPhase::Aborted;
            self.output.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_state_finishes_once() {
        let response = ResponseLifecycle::default();

        assert!(response.finish(false));
        assert!(!response.finish(false));
        assert!(response.is_finished());
    }

    #[test]
    fn response_state_discards_after_finish() {
        let mut sink = BufferedResponseSink::with_capacity(16);

        assert_eq!(sink.write(b"before"), SinkResult::Continue);
        assert_eq!(sink.finish(), SinkResult::Continue);
        assert_eq!(sink.write(b"after"), SinkResult::Closed);
        assert_eq!(sink.take_output(), b"before");
    }

    #[test]
    fn response_state_abort_prevents_delivery() {
        let response = ResponseLifecycle::default();
        let mut sink = BufferedResponseSink::with_capacity(16);

        assert!(response.abort(AbortReason::SinkFailure));
        sink.abort(AbortReason::SinkFailure);
        assert!(!response.finish(false));
        assert_eq!(sink.write(b"after"), SinkResult::Abort);
        assert_eq!(sink.take_output(), b"");
        assert_eq!(response.abort_reason(), Some(AbortReason::SinkFailure));
    }
}
