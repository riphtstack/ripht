//! Turns PHP response output into protocol frames on the worker's response pipe.
//!
//! Each request creates one [`WorkerResponseSession`], hands its
//! [`WorkerResponseSink`] to PHP via
//! [`ripht_php_sapi::Engine::execute_with_sink_and_options`], and calls
//! [`WorkerResponseSession::complete`] after PHP finishes request shutdown.
//!
//! - **Ordinary responses** buffer headers and body bytes up to
//!   [`DEFAULT_RESPONSE_BUFFER_LIMIT`] (or a custom limit) and emit `Head`,
//!   chunked `Body`, and `ResponseEnd` frames when PHP finishes.
//! - **Server-Sent Events (`text/event-stream`)** switch automatically to
//!   streaming mode: `Head`, `Body`, and `Flush` frames are written to the
//!   host immediately as PHP outputs them.
//! - **Development-server routers** that return `false` call
//!   [`ResponseSink::decline`], dropping any buffered output and emitting
//!   `RouterDeclined` so the host serves the static file directly.
//! - **Function traces and completion reports** are sent after PHP cleanup as
//!   an optional `Trace` frame followed by `RequestDone`.

use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard};

use ripht_php_protocol::{
    DEFAULT_FRAME_LIMIT, ProtocolError, ShutdownRelay, TraceFunctionTypes, TraceTypeSet,
    TraceValueKind, WireTraceNode, WorkerAbortReason, WorkerExecutionMessage,
    WorkerExecutionReport, WorkerIdentity, WorkerMessageLevel, WorkerResponseFrame,
    encode_frame_with_limit, validate_worker_body_frame_size_with_limit,
    worker_body_frame_chunk_capacity_with_limit, write_frame,
};
use ripht_php_sapi::{
    AbortReason, ExecutionMessage, ExecutionReport, ResponseHeader, ResponseSink, SinkResult,
    SyslogLevel,
};
use thiserror::Error;

use crate::CompletedRequest;
use crate::host_port::{HostFrameWrite, HostFrameWriter, HostRequestWriter};

/// Default maximum byte size buffered for an ordinary (non-streaming) response.
pub use ripht_php_protocol::DEFAULT_RESPONSE_BUFFER_LIMIT;

struct ResponseHead {
    status: u16,
    headers: Vec<(String, String)>,
}

#[derive(Default)]
struct ResponseState {
    head: Option<ResponseHead>,
    body: Vec<u8>,
    streaming: bool,
    head_sent: bool,
    finished: bool,
    aborted: bool,
    failure: Option<WorkerResponseError>,
}

struct Shared<W> {
    request_id: u64,
    identity: WorkerIdentity,
    buffer_limit: usize,
    frame_limit: usize,
    writer: Mutex<W>,
    state: Mutex<ResponseState>,
    shutdown_relay_source: Option<Arc<ShutdownRelaySource>>,
}

type ShutdownRelaySource = dyn Fn() -> io::Result<Option<ShutdownRelay>> + Send + Sync;

/// Per-request owner of the response pipe that hands out the
/// [`WorkerResponseSink`] and emits the final `Trace` and `RequestDone` frames
/// after PHP finishes request shutdown.
pub struct WorkerResponseSession<W> {
    shared: Arc<Shared<W>>,
    sink_available: bool,
}

impl<W> WorkerResponseSession<W>
where
    W: Write + 'static,
{
    /// Creates a response session using [`DEFAULT_RESPONSE_BUFFER_LIMIT`].
    pub fn new(writer: W, request_id: u64, identity: WorkerIdentity) -> Self {
        Self::with_buffer_limit(writer, request_id, identity, DEFAULT_RESPONSE_BUFFER_LIMIT)
    }

    /// Creates a response session that buffers at most `buffer_limit` bytes for
    /// ordinary (non-streaming) responses.
    pub fn with_buffer_limit(
        writer: W,
        request_id: u64,
        identity: WorkerIdentity,
        buffer_limit: usize,
    ) -> Self {
        Self::with_limits(
            writer,
            request_id,
            identity,
            buffer_limit,
            DEFAULT_FRAME_LIMIT,
        )
    }

    fn with_limits(
        writer: W,
        request_id: u64,
        identity: WorkerIdentity,
        buffer_limit: usize,
        frame_limit: usize,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                request_id,
                identity,
                buffer_limit,
                frame_limit,
                writer: Mutex::new(writer),
                state: Mutex::new(ResponseState::default()),
                shutdown_relay_source: None,
            }),
            sink_available: true,
        }
    }

    /// Attaches a callback that reads local shutdown state for every `Head`,
    /// `ResponseEnd`, and `RequestDone` frame.
    ///
    /// Sampling per frame lets a shutdown initiated from PHP reach the host
    /// during or right after the request. Must be called before
    /// [`take_sink`](Self::take_sink) and
    /// [`host_request_writer`](Self::host_request_writer); calling it later
    /// returns [`WorkerResponseError::ShutdownRelaySourceAfterSink`].
    pub fn with_shutdown_relay_source(
        mut self,
        source: impl Fn() -> io::Result<Option<ShutdownRelay>> + Send + Sync + 'static,
    ) -> Result<Self, WorkerResponseError> {
        if !self.sink_available {
            return Err(WorkerResponseError::ShutdownRelaySourceAfterSink);
        }
        let shared = Arc::get_mut(&mut self.shared)
            .ok_or(WorkerResponseError::ShutdownRelaySourceAfterSink)?;
        shared.shutdown_relay_source = Some(Arc::new(source));

        Ok(self)
    }

    /// Takes the single [`WorkerResponseSink`] to pass to
    /// [`ripht_php_sapi::Engine::execute_with_sink_and_options`].
    ///
    /// May be called once per session, either before or after
    /// [`host_request_writer`](Self::host_request_writer). A second call
    /// returns [`WorkerResponseError::SinkAlreadyTaken`].
    pub fn take_sink(&mut self) -> Result<WorkerResponseSink<W>, WorkerResponseError> {
        if !self.sink_available {
            return Err(WorkerResponseError::SinkAlreadyTaken);
        }
        self.sink_available = false;

        Ok(WorkerResponseSink {
            shared: Arc::clone(&self.shared),
        })
    }

    /// Emits any captured `Trace` frame followed by `RequestDone` after PHP
    /// finishes executing and cleaning up the request.
    ///
    /// Requires the matching [`CompletedRequest`] token from
    /// [`WorkerInput::complete`](crate::WorkerInput::complete) to guarantee the
    /// input reader has released the request first.
    pub fn complete(
        self,
        mut report: ExecutionReport,
        completed: CompletedRequest,
    ) -> Result<WorkerExecutionReport, WorkerResponseError> {
        // The trace leaves on its own frame, so it is taken here rather than
        // projected into the report — a tree of tens of thousands of nodes has
        // no business inside a completion summary.
        let trace = report.trace.take();

        self.complete_report(completed, trace, || worker_report(report))
    }

    /// Emits `RequestDone` for a request answered before PHP ran (for example,
    /// a `400` or `500` mapping error).
    ///
    /// The caller must finish or abort the [`WorkerResponseSink`] and call
    /// [`WorkerInput::complete`](crate::WorkerInput::complete) first.
    pub fn complete_without_execution(
        self,
        report: WorkerExecutionReport,
        completed: CompletedRequest,
    ) -> Result<WorkerExecutionReport, WorkerResponseError> {
        self.complete_report(completed, None, || Ok(report))
    }

    fn complete_report<F>(
        self,
        completed: CompletedRequest,
        trace: Option<ripht_php_sapi::FunctionTrace>,
        report: F,
    ) -> Result<WorkerExecutionReport, WorkerResponseError>
    where
        F: FnOnce() -> Result<WorkerExecutionReport, WorkerResponseError>,
    {
        if completed.request_id() != self.shared.request_id
            || completed.identity() != self.shared.identity
        {
            return Err(WorkerResponseError::CompletionIdentity);
        }
        let report = report()?;
        let mut state = lock(&self.shared.state)?;

        if let Some(error) = state.failure.take() {
            return Err(error);
        }
        if !state.finished && !state.aborted {
            return Err(WorkerResponseError::ResponseOpen);
        }
        drop(state);

        // Ordered before `RequestDone`, so a host that renders the tree has
        // already finished with the response itself.
        if let Some(trace) = trace.as_ref()
            && let Some((mut names, nodes)) = worker_trace(trace)
        {
            let types = worker_types(trace, &mut names);
            emit(
                &self.shared,
                &WorkerResponseFrame::Trace {
                    request_id: self.shared.request_id,
                    identity: self.shared.identity,
                    names,
                    nodes,
                    dropped: trace.dropped(),
                    started_unix_ns: trace.started_unix_ns(),
                    types,
                },
            )?;
        }

        emit(
            &self.shared,
            &WorkerResponseFrame::RequestDone {
                request_id: self.shared.request_id,
                identity: self.shared.identity,
                report: report.clone(),
                shutdown: shutdown_relay(&self.shared)?,
            },
        )?;

        Ok(report)
    }
}

impl<W> WorkerResponseSession<W>
where
    W: Write + Send + 'static,
{
    /// Returns a [`HostRequestWriter`] sharing this session's response pipe and
    /// writer mutex, so [`HostPort`](crate::HostPort) frames are never
    /// interleaved with PHP response frames.
    ///
    /// Attach it to the request with
    /// [`WorkerExecution::with_host_writer`](crate::WorkerExecution::with_host_writer).
    /// Call this after
    /// [`with_shutdown_relay_source`](Self::with_shutdown_relay_source), since
    /// sharing the session state prevents modifying the shutdown relay source.
    #[must_use]
    pub fn host_request_writer(&self) -> HostRequestWriter {
        HostRequestWriter::new(Arc::clone(&self.shared) as Arc<dyn HostFrameWriter>)
    }
}

impl<W> HostFrameWriter for Shared<W>
where
    W: Write + Send + 'static,
{
    fn write_host_frame(
        &self,
        frame: &WorkerResponseFrame,
        limit: usize,
        still_active: &dyn Fn() -> bool,
    ) -> Result<HostFrameWrite, WorkerResponseError> {
        let body = encode_frame_with_limit(frame, limit)?;

        // `write_frame` is a prefix write, a body write, and a flush. Sending
        // the prefix and the body as one buffer is what keeps the frame whole
        // for a reader that sees the bytes in write order, and holding the
        // writer lock for that one write is what keeps it out of the middle of
        // a response frame.
        let mut frame = Vec::with_capacity(body.len() + 4);

        // The body is at most a host frame limit, far below `u32::MAX`.
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);

        let mut writer = lock(&self.writer)?;

        if !still_active() {
            return Ok(HostFrameWrite::RequestEnded);
        }

        if lock(&self.state)?.failure.is_some() {
            return Err(WorkerResponseError::SessionFailed);
        }

        // A failed write may have left part of the frame on the transport, so
        // the session is poisoned the way a failed response write poisons it:
        // the sink stops writing and completion reports the failure.
        if let Err(error) = writer.write_all(&frame).and_then(|()| writer.flush()) {
            record_failure(
                self,
                WorkerResponseError::Io(io::Error::new(error.kind(), error.to_string())),
            );

            return Err(WorkerResponseError::Io(error));
        }

        Ok(HostFrameWrite::Written)
    }
}

/// [`ResponseSink`] implementation that turns PHP response headers, body
/// chunks, flushes, aborts, and router declines into worker protocol frames.
///
/// Ordinary responses are buffered up to the session's `buffer_limit` and
/// flushed in chunked frames on [`ResponseSink::finish`]; `text/event-stream`
/// responses stream `Head`, `Body`, and `Flush` frames immediately.
pub struct WorkerResponseSink<W> {
    shared: Arc<Shared<W>>,
}

impl<W> WorkerResponseSink<W>
where
    W: Write + 'static,
{
    fn emit(&self, frame: &WorkerResponseFrame) -> SinkResult {
        match emit(&self.shared, frame) {
            Ok(()) => SinkResult::Continue,
            Err(error) => {
                record_failure(&self.shared, error);
                SinkResult::Abort
            }
        }
    }

    fn ensure_head(&mut self) -> SinkResult {
        let needs_head = match lock(&self.shared.state) {
            Ok(state) => state.head.is_none() && !state.head_sent,
            Err(error) => {
                record_failure(&self.shared, error);
                return SinkResult::Abort;
            }
        };

        if needs_head {
            self.send_headers(200, &[])
        } else {
            SinkResult::Continue
        }
    }

    fn abort_reason(reason: AbortReason) -> WorkerAbortReason {
        match reason {
            AbortReason::ClientClosed => WorkerAbortReason::ClientClosed,
            AbortReason::SinkFailure => WorkerAbortReason::SinkFailure,
            AbortReason::HostAbort => WorkerAbortReason::HostAbort,
            AbortReason::DeadlineExceeded => WorkerAbortReason::DeadlineExceeded,
            _ => WorkerAbortReason::SinkFailure,
        }
    }

    fn emit_body(&self, mut bytes: &[u8]) -> SinkResult {
        while !bytes.is_empty() {
            let length = match body_chunk_length(&self.shared, bytes) {
                Ok(length) => length,
                Err(error) => {
                    record_failure(&self.shared, error);
                    return SinkResult::Abort;
                }
            };
            let result = self.emit(&WorkerResponseFrame::Body {
                request_id: self.shared.request_id,
                identity: self.shared.identity,
                bytes: bytes[..length].to_vec(),
            });
            if result != SinkResult::Continue {
                return result;
            }
            bytes = &bytes[length..];
        }

        SinkResult::Continue
    }
}

impl<W> ResponseSink for WorkerResponseSink<W>
where
    W: Write + 'static,
{
    fn send_headers(&mut self, status: u16, headers: &[ResponseHeader]) -> SinkResult {
        let head = ResponseHead {
            status,
            headers: headers
                .iter()
                .map(|header| (header.name().to_string(), header.value().to_string()))
                .collect(),
        };
        let streaming = is_event_stream(&head.headers);
        let mut state = match lock(&self.shared.state) {
            Ok(state) => state,
            Err(error) => {
                record_failure(&self.shared, error);
                return SinkResult::Abort;
            }
        };

        if state.finished {
            return SinkResult::Closed;
        }
        if state.aborted || state.failure.is_some() {
            return SinkResult::Abort;
        }
        if state.head.is_some() || state.head_sent {
            return SinkResult::Continue;
        }

        state.streaming = streaming;
        if !streaming {
            state.head = Some(head);
            return SinkResult::Continue;
        }
        state.head_sent = true;
        drop(state);

        let frame = match head_frame(&self.shared, head) {
            Ok(frame) => frame,
            Err(error) => {
                record_failure(&self.shared, error);
                return SinkResult::Abort;
            }
        };

        self.emit(&frame)
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        if bytes.is_empty() {
            return SinkResult::Continue;
        }
        let result = self.ensure_head();
        if result != SinkResult::Continue {
            return result;
        }

        let mut state = match lock(&self.shared.state) {
            Ok(state) => state,
            Err(error) => {
                record_failure(&self.shared, error);
                return SinkResult::Abort;
            }
        };
        if state.finished {
            return SinkResult::Closed;
        }
        if state.aborted || state.failure.is_some() {
            return SinkResult::Abort;
        }
        if state.streaming {
            drop(state);
            return self.emit_body(bytes);
        }

        let Some(body_length) = state.body.len().checked_add(bytes.len()) else {
            return SinkResult::Abort;
        };
        if body_length > self.shared.buffer_limit {
            return SinkResult::Abort;
        }

        state.body.extend_from_slice(bytes);
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        let state = match lock(&self.shared.state) {
            Ok(state) => state,
            Err(error) => {
                record_failure(&self.shared, error);
                return SinkResult::Abort;
            }
        };
        if state.finished {
            return SinkResult::Closed;
        }
        if state.aborted || state.failure.is_some() {
            return SinkResult::Abort;
        }
        if state.streaming {
            drop(state);
            return self.emit(&WorkerResponseFrame::Flush {
                request_id: self.shared.request_id,
                identity: self.shared.identity,
            });
        }
        drop(state);

        match lock(&self.shared.writer)
            .and_then(|mut writer| writer.flush().map_err(WorkerResponseError::Io))
        {
            Ok(()) => SinkResult::Continue,
            Err(error) => {
                record_failure(&self.shared, error);
                SinkResult::Abort
            }
        }
    }

    fn finish(&mut self) -> SinkResult {
        let result = self.ensure_head();
        if result != SinkResult::Continue {
            return result;
        }
        let mut state = match lock(&self.shared.state) {
            Ok(state) => state,
            Err(error) => {
                record_failure(&self.shared, error);
                return SinkResult::Abort;
            }
        };
        if state.finished {
            return SinkResult::Closed;
        }
        if state.aborted || state.failure.is_some() {
            return SinkResult::Abort;
        }

        let streaming = state.streaming;
        let head = state.head.take();
        let body = std::mem::take(&mut state.body);
        drop(state);

        if let Some(head) = head {
            let frame = match head_frame(&self.shared, head) {
                Ok(frame) => frame,
                Err(error) => {
                    record_failure(&self.shared, error);
                    return SinkResult::Abort;
                }
            };
            let result = self.emit(&frame);
            if result != SinkResult::Continue {
                return result;
            }
        }
        if !streaming && !body.is_empty() {
            let result = self.emit_body(&body);
            if result != SinkResult::Continue {
                return result;
            }
        }
        let shutdown = match shutdown_relay(&self.shared) {
            Ok(shutdown) => shutdown,
            Err(error) => {
                record_failure(&self.shared, error);
                return SinkResult::Abort;
            }
        };
        let result = self.emit(&WorkerResponseFrame::ResponseEnd {
            request_id: self.shared.request_id,
            identity: self.shared.identity,
            shutdown,
        });
        if result == SinkResult::Continue
            && let Ok(mut state) = self.shared.state.lock()
        {
            state.finished = true;
        }

        result
    }

    fn abort(&mut self, reason: AbortReason) {
        let state = match lock(&self.shared.state) {
            Ok(state) => state,
            Err(error) => {
                record_failure(&self.shared, error);
                return;
            }
        };
        if state.finished || state.aborted {
            return;
        }

        let frame = WorkerResponseFrame::ResponseAbort {
            request_id: self.shared.request_id,
            identity: self.shared.identity,
            reason: Self::abort_reason(reason),
        };
        drop(state);

        if self.emit(&frame) == SinkResult::Continue
            && let Ok(mut state) = self.shared.state.lock()
        {
            state.aborted = true;
        }
    }

    fn is_finished(&self) -> bool {
        self.shared
            .state
            .lock()
            .map(|state| state.finished || state.aborted)
            .unwrap_or(true)
    }

    /// Drops what the router buffered and tells the host it answers the
    /// request. A streamed head is already sent, and the response stands.
    fn decline(&mut self) {
        let mut state = match lock(&self.shared.state) {
            Ok(state) => state,
            Err(error) => {
                record_failure(&self.shared, error);
                return;
            }
        };
        if state.finished || state.aborted || state.failure.is_some() || state.head_sent {
            return;
        }
        state.head = None;
        state.body.clear();
        state.finished = true;
        drop(state);

        let _ = self.emit(&WorkerResponseFrame::RouterDeclined {
            request_id: self.shared.request_id,
            identity: self.shared.identity,
        });
    }
}

fn head_frame<W>(
    shared: &Shared<W>,
    head: ResponseHead,
) -> Result<WorkerResponseFrame, WorkerResponseError> {
    Ok(WorkerResponseFrame::Head {
        request_id: shared.request_id,
        identity: shared.identity,
        status: head.status,
        headers: head.headers,
        shutdown: shutdown_relay(shared)?,
    })
}

fn shutdown_relay<W>(shared: &Shared<W>) -> Result<Option<ShutdownRelay>, WorkerResponseError> {
    shared
        .shutdown_relay_source
        .as_ref()
        .map_or(Ok(None), |source| {
            source().map_err(WorkerResponseError::ShutdownRelaySource)
        })
}

fn emit<W>(shared: &Shared<W>, frame: &WorkerResponseFrame) -> Result<(), WorkerResponseError>
where
    W: Write,
{
    let mut writer = lock(&shared.writer)?;
    write_frame(&mut *writer, frame).map_err(WorkerResponseError::Protocol)
}

fn body_chunk_length<W>(shared: &Shared<W>, bytes: &[u8]) -> Result<usize, WorkerResponseError> {
    let capacity = worker_body_frame_chunk_capacity_with_limit(
        shared.request_id,
        shared.identity,
        shared.frame_limit,
    )?;
    let length = bytes.len().min(capacity);
    validate_worker_body_frame_size_with_limit(
        shared.request_id,
        shared.identity,
        &bytes[..length],
        shared.frame_limit,
    )?;

    Ok(length)
}

fn record_failure<W>(shared: &Shared<W>, error: WorkerResponseError) {
    if let Ok(mut state) = shared.state.lock()
        && state.failure.is_none()
    {
        state.failure = Some(error);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, WorkerResponseError> {
    mutex.lock().map_err(|_| WorkerResponseError::StatePoisoned)
}

fn is_event_stream(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-type")
            && value
                .split(';')
                .next()
                .map(str::trim)
                .is_some_and(|mime| mime.eq_ignore_ascii_case("text/event-stream"))
    })
}

fn worker_report(report: ExecutionReport) -> Result<WorkerExecutionReport, WorkerResponseError> {
    Ok(WorkerExecutionReport {
        status_code: report.status_code,
        exit_status: report.exit_status,
        php_success: report.php_success,
        finalized_early: report.finalized_early,
        aborted: report.aborted,
        client_closed: report.client_closed,
        timed_out: report.timed_out,
        post_finish_duration_ns: report.post_finish_duration.map(duration_ns),
        abort_reason: report.abort_reason.map(worker_abort_reason).transpose()?,
        messages: report.messages.into_iter().map(worker_message).collect(),
    })
}

/// Encodes a captured PHP call tree into interned function names and wire
/// trace nodes, returning `None` when nothing was traced so no `Trace` frame
/// is emitted.
///
/// Sends every node the engine captured without imposing a second cap here.
pub(crate) fn worker_trace(
    trace: &ripht_php_sapi::FunctionTrace,
) -> Option<(Vec<String>, Vec<WireTraceNode>)> {
    if trace.nodes().is_empty() {
        return None;
    }

    let (names, indices) = trace.interned(trace.nodes().len());

    let nodes = trace
        .nodes()
        .iter()
        .zip(&indices)
        .enumerate()
        .map(|(index, (node, name))| {
            // A parent always precedes its child, so every parent index fits
            // in `u32` given the engine's own node cap. Asserted rather than
            // filtered: a filter here would silently turn a node into a root,
            // which is a malformed tree the engine never produces.
            debug_assert!(
                node.parent
                    .is_none_or(|parent| u32::try_from(parent).is_ok()),
                "a node's parent index does not fit the wire"
            );
            WireTraceNode {
                parent: node.parent.and_then(|parent| u32::try_from(parent).ok()),
                name: *name,
                elapsed_ns: node.elapsed_ns,
                depth: node.depth,
                started_ns: trace.started_ns(index).unwrap_or_default(),
            }
        })
        .collect();

    Some((
        names.into_iter().map(|name| name.to_string()).collect(),
        nodes,
    ))
}

/// Converts a trace's per-function argument and return type sets into wire
/// records, interning any function names not already present in `names`.
fn worker_types(
    trace: &ripht_php_sapi::FunctionTrace,
    names: &mut Vec<String>,
) -> Vec<TraceFunctionTypes> {
    let mut indexes: std::collections::HashMap<String, usize> = names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.clone(), index))
        .collect();
    trace
        .types()
        .iter()
        .map(|function| {
            let name = *indexes.entry(function.name.to_string()).or_insert_with(|| {
                names.push(function.name.to_string());
                names.len() - 1
            });
            TraceFunctionTypes {
                name: u32::try_from(name).unwrap_or(u32::MAX),
                arguments: function.arguments.iter().map(wire_type_set).collect(),
                returns: wire_type_set(&function.returns),
            }
        })
        .collect()
}

fn wire_type_set(set: &ripht_php_sapi::TypeSet) -> TraceTypeSet {
    use ripht_php_sapi::ValueKind;

    TraceTypeSet {
        kinds: set
            .kinds()
            .iter()
            .filter_map(|kind| match kind {
                ValueKind::Null => Some(TraceValueKind::Null),
                ValueKind::Bool => Some(TraceValueKind::Bool),
                ValueKind::Int => Some(TraceValueKind::Int),
                ValueKind::Float => Some(TraceValueKind::Float),
                ValueKind::String => Some(TraceValueKind::String),
                ValueKind::Array => Some(TraceValueKind::Array),
                ValueKind::Object => Some(TraceValueKind::Object),
                ValueKind::Resource => Some(TraceValueKind::Resource),
                _ => None,
            })
            .collect(),
        classes: set.classes().iter().map(ToString::to_string).collect(),
        overflowed: set.overflowed(),
    }
}

fn duration_ns(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn worker_abort_reason(reason: AbortReason) -> Result<WorkerAbortReason, WorkerResponseError> {
    match reason {
        AbortReason::ClientClosed => Ok(WorkerAbortReason::ClientClosed),
        AbortReason::SinkFailure => Ok(WorkerAbortReason::SinkFailure),
        AbortReason::HostAbort => Ok(WorkerAbortReason::HostAbort),
        AbortReason::DeadlineExceeded => Ok(WorkerAbortReason::DeadlineExceeded),
        _ => Err(WorkerResponseError::UnsupportedAbortReason),
    }
}

fn worker_message(message: ExecutionMessage) -> WorkerExecutionMessage {
    WorkerExecutionMessage {
        level: match message.level {
            SyslogLevel::Emergency => WorkerMessageLevel::Emergency,
            SyslogLevel::Alert => WorkerMessageLevel::Alert,
            SyslogLevel::Critical => WorkerMessageLevel::Critical,
            SyslogLevel::Error => WorkerMessageLevel::Error,
            SyslogLevel::Warning => WorkerMessageLevel::Warning,
            SyslogLevel::Notice => WorkerMessageLevel::Notice,
            SyslogLevel::Info => WorkerMessageLevel::Info,
            SyslogLevel::Debug => WorkerMessageLevel::Debug,
        },
        message: message.message,
    }
}

#[non_exhaustive]
#[derive(Debug, Error)]
/// Failure while encoding or writing PHP response frames to the host.
pub enum WorkerResponseError {
    /// The response writer failed outside protocol serialization.
    #[error("worker response writer failed: {0}")]
    Io(#[source] std::io::Error),
    /// Sampling process-local shutdown state failed.
    #[error("worker shutdown relay source failed: {0}")]
    ShutdownRelaySource(#[source] std::io::Error),
    /// A shutdown relay source was configured after the response sink was taken
    /// or a host request writer was created.
    #[error(
        "worker shutdown relay source must be configured before the response sink is taken or a host request writer is created"
    )]
    ShutdownRelaySourceAfterSink,
    /// An earlier write on this session failed, so nothing more is written.
    #[error("an earlier write on this worker response session failed")]
    SessionFailed,
    /// Worker protocol serialization or I/O failed.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    /// The shared response state or writer lock was poisoned.
    #[error("worker response state is poisoned")]
    StatePoisoned,
    /// PHP cleanup completed before the response reached a terminal state.
    #[error("worker response remained open after PHP cleanup")]
    ResponseOpen,
    /// A future SAPI abort classification has no stable worker-wire mapping.
    #[error("SAPI abort reason is not supported by this worker protocol")]
    UnsupportedAbortReason,
    /// Cleanup proof belongs to a different request or worker generation.
    #[error("worker response completion identity does not match the session")]
    CompletionIdentity,
    /// This request session already handed its response sink to an executor.
    #[error("worker response sink has already been taken")]
    SinkAlreadyTaken,
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor};
    use std::num::{NonZeroU32, NonZeroU64};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use ripht_php_protocol::{
        HOST_CALL_FRAME_LIMIT, HOST_CALL_PAYLOAD_LIMIT, HOST_REQUEST_FRAME_LIMIT, HostRequestKind,
        WorkerResponseFrame, read_frame,
    };

    use super::*;

    #[derive(Clone, Default)]
    struct SharedWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        fail_write: bool,
        fail_flush: bool,
    }

    impl SharedWriter {
        fn frames(&self) -> Vec<WorkerResponseFrame> {
            let bytes = self.bytes.lock().expect("writer bytes").clone();
            let mut cursor = Cursor::new(bytes);
            let mut frames = Vec::new();

            while let Some(frame) = read_frame(&mut cursor).expect("response frame") {
                frames.push(frame);
            }

            frames
        }
    }

    impl Write for SharedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                return Err(io::Error::other("injected write failure"));
            }

            self.bytes
                .lock()
                .expect("writer bytes")
                .extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                return Err(io::Error::other("injected flush failure"));
            }

            Ok(())
        }
    }

    fn identity() -> WorkerIdentity {
        WorkerIdentity::new(
            4,
            NonZeroU64::new(2).expect("generation"),
            NonZeroU32::new(42).expect("pid"),
        )
    }

    fn relay(reason: impl Into<String>) -> ShutdownRelay {
        let reason = reason.into();
        let source = format!("source-{reason}");
        ShutdownRelay {
            reason: Some(reason),
            source: Some(source),
            graceful_remaining_ns: Some(30),
            hard_remaining_ns: Some(60),
            cancel: false,
            force: false,
        }
    }

    #[test]
    fn a_decline_drops_the_buffered_response_and_tells_the_host() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(
            sink.send_headers(200, &[ResponseHeader::new("x-router", "1")]),
            SinkResult::Continue
        );
        assert_eq!(sink.write(b"router output"), SinkResult::Continue);
        sink.decline();
        assert!(sink.is_finished());
        assert_eq!(sink.write(b"late"), SinkResult::Closed);
        assert_eq!(sink.finish(), SinkResult::Closed);

        let frames = writer.frames();
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert!(matches!(
            frames[0],
            WorkerResponseFrame::RouterDeclined { request_id: 7, .. }
        ));
    }

    #[test]
    fn a_decline_after_a_streamed_head_leaves_the_response_alone() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(
            sink.send_headers(
                200,
                &[ResponseHeader::new("content-type", "text/event-stream")]
            ),
            SinkResult::Continue
        );
        sink.decline();
        assert!(!sink.is_finished());
        assert_eq!(sink.finish(), SinkResult::Continue);

        let frames = writer.frames();
        assert!(matches!(frames[0], WorkerResponseFrame::Head { .. }));
        assert!(
            !frames
                .iter()
                .any(|frame| matches!(frame, WorkerResponseFrame::RouterDeclined { .. }))
        );
    }

    #[test]
    fn ordinary_response_buffers_one_body_until_finish() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");
        let headers = [
            ResponseHeader::new("set-cookie", "one=1"),
            ResponseHeader::new("set-cookie", "two=2"),
            ResponseHeader::new("content-type", "text/plain"),
        ];

        assert_eq!(sink.send_headers(201, &headers), SinkResult::Continue);
        assert_eq!(sink.write(b"alpha"), SinkResult::Continue);
        assert_eq!(sink.flush(), SinkResult::Continue);
        assert_eq!(sink.write(b"omega"), SinkResult::Continue);
        assert!(writer.frames().is_empty());
        assert_eq!(sink.finish(), SinkResult::Continue);
        assert_eq!(sink.finish(), SinkResult::Closed);
        assert_eq!(sink.write(b"late"), SinkResult::Closed);

        let frames = writer.frames();
        assert_eq!(frames.len(), 3);
        assert!(matches!(
            &frames[0],
            WorkerResponseFrame::Head { status: 201, headers, .. }
                if headers == &[
                    ("set-cookie".to_string(), "one=1".to_string()),
                    ("set-cookie".to_string(), "two=2".to_string()),
                    ("content-type".to_string(), "text/plain".to_string()),
                ]
        ));
        assert!(matches!(
            &frames[1],
            WorkerResponseFrame::Body { bytes, .. } if bytes == b"alphaomega"
        ));
        assert!(matches!(frames[2], WorkerResponseFrame::ResponseEnd { .. }));
    }

    #[test]
    fn session_cannot_mint_concurrent_response_sinks() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("first response sink");

        assert!(matches!(
            session.take_sink(),
            Err(WorkerResponseError::SinkAlreadyTaken)
        ));
        assert_eq!(sink.write(b"owned"), SinkResult::Continue);
        assert_eq!(sink.finish(), SinkResult::Continue);
        assert!(matches!(
            &writer.frames()[..],
            [
                WorkerResponseFrame::Head { .. },
                WorkerResponseFrame::Body { bytes, .. },
                WorkerResponseFrame::ResponseEnd { .. },
            ] if bytes == b"owned"
        ));
    }

    #[test]
    fn finish_without_headers_synthesizes_empty_200_response() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(sink.write(b""), SinkResult::Continue);
        assert_eq!(sink.finish(), SinkResult::Continue);

        let frames = writer.frames();
        assert_eq!(frames.len(), 2);
        assert!(matches!(
            &frames[0],
            WorkerResponseFrame::Head { status: 200, headers, .. } if headers.is_empty()
        ));
        assert!(matches!(frames[1], WorkerResponseFrame::ResponseEnd { .. }));
    }

    #[test]
    fn default_session_emits_no_shutdown_relay() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(sink.finish(), SinkResult::Continue);

        assert!(matches!(
            &writer.frames()[..],
            [
                WorkerResponseFrame::Head { shutdown: None, .. },
                WorkerResponseFrame::ResponseEnd { shutdown: None, .. },
            ]
        ));
    }

    #[test]
    fn shutdown_relay_source_is_sampled_for_head_and_response_end() {
        let writer = SharedWriter::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let source_calls = Arc::clone(&calls);
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity())
            .with_shutdown_relay_source(move || {
                let sample = source_calls.fetch_add(1, Ordering::SeqCst) + 1;

                Ok(Some(relay(format!("sample-{sample}"))))
            })
            .expect("shutdown relay source");
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(sink.write(b"body"), SinkResult::Continue);
        assert_eq!(sink.finish(), SinkResult::Continue);

        let frames = writer.frames();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(matches!(
            &frames[..],
            [
                WorkerResponseFrame::Head {
                    shutdown: Some(head),
                    ..
                },
                WorkerResponseFrame::Body { .. },
                WorkerResponseFrame::ResponseEnd {
                    shutdown: Some(end),
                    ..
                },
            ] if head.reason.as_deref() == Some("sample-1")
                && head.source.as_deref() == Some("source-sample-1")
                && end.reason.as_deref() == Some("sample-2")
                && end.source.as_deref() == Some("source-sample-2")
        ));
    }

    #[test]
    fn shutdown_relay_source_failure_is_a_terminal_sink_failure() {
        let writer = SharedWriter::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let source_calls = Arc::clone(&calls);
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity())
            .with_shutdown_relay_source(move || {
                let sample = source_calls.fetch_add(1, Ordering::SeqCst);
                if sample == 0 {
                    Ok(None)
                } else {
                    Err(io::Error::other("injected shutdown source failure"))
                }
            })
            .expect("shutdown relay source");
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(sink.write(b"body"), SinkResult::Continue);
        assert_eq!(sink.finish(), SinkResult::Abort);
        assert!(!sink.is_finished());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(matches!(
            &writer.frames()[..],
            [
                WorkerResponseFrame::Head { shutdown: None, .. },
                WorkerResponseFrame::Body { bytes, .. },
            ] if bytes == b"body"
        ));
    }

    #[test]
    fn shutdown_relay_source_cannot_be_configured_after_sink_handoff() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer, 7, identity());
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(sink.finish(), SinkResult::Continue);
        drop(sink);

        assert!(matches!(
            session.with_shutdown_relay_source(|| Ok(None)),
            Err(WorkerResponseError::ShutdownRelaySourceAfterSink)
        ));
    }

    #[test]
    fn event_stream_emits_head_body_and_flush_incrementally() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");
        let headers = [ResponseHeader::new(
            "Content-Type",
            "Text/Event-Stream; charset=utf-8",
        )];

        assert_eq!(sink.send_headers(200, &headers), SinkResult::Continue);
        assert_eq!(sink.write(b"data: one\n\n"), SinkResult::Continue);
        assert_eq!(sink.flush(), SinkResult::Continue);
        assert_eq!(sink.write(b"data: two\n\n"), SinkResult::Continue);
        assert_eq!(sink.finish(), SinkResult::Continue);

        let frames = writer.frames();
        assert_eq!(frames.len(), 5);
        assert!(matches!(frames[0], WorkerResponseFrame::Head { .. }));
        assert!(matches!(frames[1], WorkerResponseFrame::Body { .. }));
        assert!(matches!(frames[2], WorkerResponseFrame::Flush { .. }));
        assert!(matches!(frames[3], WorkerResponseFrame::Body { .. }));
        assert!(matches!(frames[4], WorkerResponseFrame::ResponseEnd { .. }));
    }

    #[test]
    fn event_stream_substring_does_not_enable_streaming() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");
        let headers = [ResponseHeader::new(
            "content-type",
            "application/text/event-stream",
        )];

        assert_eq!(sink.send_headers(200, &headers), SinkResult::Continue);
        assert_eq!(sink.write(b"buffered"), SinkResult::Continue);
        assert!(writer.frames().is_empty());
    }

    #[test]
    fn buffer_limit_and_explicit_abort_emit_only_response_abort() {
        let writer = SharedWriter::default();
        let mut session =
            WorkerResponseSession::with_buffer_limit(writer.clone(), 7, identity(), 4);
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(sink.write(b"12345"), SinkResult::Abort);
        sink.abort(AbortReason::SinkFailure);
        assert!(sink.is_finished());
        assert_eq!(sink.finish(), SinkResult::Abort);

        let frames = writer.frames();
        assert_eq!(frames.len(), 1);
        assert!(matches!(
            frames[0],
            WorkerResponseFrame::ResponseAbort {
                reason: WorkerAbortReason::SinkFailure,
                ..
            }
        ));
    }

    #[test]
    fn ordinary_flush_failure_is_a_terminal_sink_failure() {
        let writer = SharedWriter {
            fail_flush: true,
            ..SharedWriter::default()
        };
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");

        assert_eq!(sink.write(b"buffered"), SinkResult::Continue);
        assert_eq!(sink.flush(), SinkResult::Abort);
        sink.abort(AbortReason::SinkFailure);
        assert_eq!(sink.finish(), SinkResult::Abort);
        assert!(!sink.is_finished());
    }

    #[test]
    fn writer_failure_cannot_manufacture_a_terminal_response() {
        let writer = SharedWriter {
            fail_write: true,
            ..SharedWriter::default()
        };
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");
        let headers = [ResponseHeader::new("content-type", "text/event-stream")];

        assert_eq!(sink.send_headers(200, &headers), SinkResult::Abort);
        sink.abort(AbortReason::SinkFailure);
        assert_eq!(sink.finish(), SinkResult::Abort);
        assert!(!sink.is_finished());
        assert!(writer.frames().is_empty());
    }

    #[test]
    fn successful_stream_can_abort_once_without_late_end() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
        let mut sink = session.take_sink().expect("response sink");
        let headers = [ResponseHeader::new("content-type", "text/event-stream")];

        assert_eq!(sink.send_headers(200, &headers), SinkResult::Continue);
        assert_eq!(sink.write(b"data: visible\n\n"), SinkResult::Continue);
        sink.abort(AbortReason::HostAbort);
        sink.abort(AbortReason::SinkFailure);
        assert_eq!(sink.write(b"late"), SinkResult::Abort);
        assert_eq!(sink.finish(), SinkResult::Abort);

        let frames = writer.frames();
        assert!(matches!(
            &frames[..],
            [
                WorkerResponseFrame::Head { .. },
                WorkerResponseFrame::Body { .. },
                WorkerResponseFrame::ResponseAbort {
                    reason: WorkerAbortReason::HostAbort,
                    ..
                },
            ]
        ));
    }

    #[test]
    fn worst_case_bytes_split_without_exceeding_raw_or_encoded_limits() {
        for streaming in [false, true] {
            let writer = SharedWriter::default();
            let mut session =
                WorkerResponseSession::with_limits(writer.clone(), 7, identity(), 64, 160);
            let mut sink = session.take_sink().expect("response sink");
            let content_type = if streaming {
                "text/event-stream"
            } else {
                "application/octet-stream"
            };
            let headers = [ResponseHeader::new("content-type", content_type)];
            let body = vec![u8::MAX; 64];

            assert_eq!(sink.send_headers(200, &headers), SinkResult::Continue);
            assert_eq!(sink.write(&body[..31]), SinkResult::Continue);
            assert_eq!(sink.write(&body[31..]), SinkResult::Continue);
            let overflow = sink.write(&[u8::MAX]);
            if streaming {
                assert_eq!(overflow, SinkResult::Continue);
                assert_eq!(sink.finish(), SinkResult::Continue);
            } else {
                assert_eq!(overflow, SinkResult::Abort);
                sink.abort(AbortReason::SinkFailure);
            }

            let frames = writer.frames();
            let chunks = frames
                .iter()
                .filter_map(|frame| match frame {
                    WorkerResponseFrame::Body { bytes, .. } => Some(bytes),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if streaming {
                assert!(chunks.len() > 2);
                let mut expected = body.clone();
                expected.push(u8::MAX);
                let actual = chunks
                    .iter()
                    .flat_map(|chunk| chunk.iter().copied())
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected);
            } else {
                assert!(chunks.is_empty(), "ordinary body escaped before finish");
            }
            for chunk in chunks {
                validate_worker_body_frame_size_with_limit(7, identity(), chunk, 160)
                    .expect("bounded body frame");
            }
        }
    }

    #[test]
    fn ordinary_finish_splits_worst_case_bytes_after_semantic_buffering() {
        let writer = SharedWriter::default();
        let mut session =
            WorkerResponseSession::with_limits(writer.clone(), 7, identity(), 64, 160);
        let mut sink = session.take_sink().expect("response sink");
        let body = vec![u8::MAX; 64];

        assert_eq!(sink.write(&body), SinkResult::Continue);
        assert!(writer.frames().is_empty());
        assert_eq!(sink.finish(), SinkResult::Continue);

        let frames = writer.frames();
        let chunks = frames
            .iter()
            .filter_map(|frame| match frame {
                WorkerResponseFrame::Body { bytes, .. } => Some(bytes),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(chunks.len() > 1);
        let actual = chunks
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect::<Vec<_>>();
        assert_eq!(actual, body);
        for chunk in chunks {
            validate_worker_body_frame_size_with_limit(7, identity(), chunk, 160)
                .expect("bounded body frame");
        }
        assert!(matches!(
            frames.last(),
            Some(WorkerResponseFrame::ResponseEnd { .. })
        ));
    }

    #[test]
    fn execution_message_and_duration_mappings_are_exact() {
        for (level, expected) in [
            (SyslogLevel::Emergency, WorkerMessageLevel::Emergency),
            (SyslogLevel::Alert, WorkerMessageLevel::Alert),
            (SyslogLevel::Critical, WorkerMessageLevel::Critical),
            (SyslogLevel::Error, WorkerMessageLevel::Error),
            (SyslogLevel::Warning, WorkerMessageLevel::Warning),
            (SyslogLevel::Notice, WorkerMessageLevel::Notice),
            (SyslogLevel::Info, WorkerMessageLevel::Info),
            (SyslogLevel::Debug, WorkerMessageLevel::Debug),
        ] {
            let mapped = worker_message(ExecutionMessage::new(level, level.as_str()));
            assert_eq!(mapped.level, expected);
            assert_eq!(mapped.message, level.as_str());
        }

        assert_eq!(duration_ns(std::time::Duration::from_nanos(17)), 17);
        assert_eq!(duration_ns(std::time::Duration::MAX), u64::MAX);
    }

    #[test]
    fn event_stream_is_not_capped_by_the_ordinary_buffer_limit() {
        let writer = SharedWriter::default();
        let mut session = WorkerResponseSession::with_limits(writer.clone(), 7, identity(), 4, 160);
        let mut sink = session.take_sink().expect("response sink");
        let headers = [ResponseHeader::new("content-type", "text/event-stream")];

        assert_eq!(sink.send_headers(200, &headers), SinkResult::Continue);
        assert_eq!(sink.write(b"1234"), SinkResult::Continue);
        assert_eq!(sink.write(b"5678"), SinkResult::Continue);
        assert_eq!(sink.finish(), SinkResult::Continue);

        let body = writer
            .frames()
            .into_iter()
            .filter_map(|frame| match frame {
                WorkerResponseFrame::Body { bytes, .. } => Some(bytes),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(body, b"12345678");
    }

    #[test]
    fn a_trace_at_the_engine_cap_fits_the_frame_limit() {
        let cap = ripht_php_sapi::MAX_TRACE_NODES as usize;
        let nodes = (0..cap)
            .map(|index| WireTraceNode {
                parent: index
                    .checked_sub(1)
                    .and_then(|value| u32::try_from(value).ok()),
                name: 0,
                elapsed_ns: u64::MAX,
                depth: 1,
                started_ns: u64::MAX,
            })
            .collect();
        let frame = WorkerResponseFrame::Trace {
            request_id: 9,
            identity: identity(),
            names: vec!["App\\Query\\Builder::where".to_string()],
            nodes,
            dropped: u64::MAX,
            started_unix_ns: u64::MAX,
            types: Vec::new(),
        };
        let length = serde_json::to_vec(&frame)
            .expect("encoded trace frame")
            .len();

        assert!(length < DEFAULT_FRAME_LIMIT);
    }

    /// Records the size of every `write` call, so a test can tell one buffer
    /// from a prefix followed by a body.
    #[derive(Clone, Default)]
    struct ChunkRecorder {
        chunks: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl ChunkRecorder {
        fn chunks(&self) -> Vec<Vec<u8>> {
            self.chunks.lock().expect("chunks").clone()
        }

        fn frames(&self) -> Vec<WorkerResponseFrame> {
            let bytes = self.chunks().concat();
            let mut cursor = Cursor::new(bytes);
            let mut frames = Vec::new();

            while let Some(frame) = read_frame(&mut cursor).expect("intact response frame") {
                frames.push(frame);
            }

            frames
        }
    }

    impl Write for ChunkRecorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.chunks.lock().expect("chunks").push(bytes.to_vec());

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn active() -> bool {
        true
    }

    fn host_request(
        request_id: u64,
        identity: WorkerIdentity,
        call_id: u64,
        request: HostRequestKind,
    ) -> WorkerResponseFrame {
        WorkerResponseFrame::HostRequest {
            request_id,
            identity,
            call_id,
            request,
        }
    }

    /// The largest host call leaves in one write and arrives whole.
    #[test]
    fn a_one_mebibyte_host_call_is_one_write_within_its_frame_limit() {
        let recorder = ChunkRecorder::default();
        let session = WorkerResponseSession::new(recorder.clone(), 7, identity());
        let payload = vec![u8::MAX; HOST_CALL_PAYLOAD_LIMIT];
        let frame = WorkerResponseFrame::HostCall {
            request_id: 7,
            identity: identity(),
            call_id: 1,
            name: "thumbnail".to_string(),
            payload: payload.clone(),
            wait_ms: 5_000,
        };

        let written = session
            .shared
            .write_host_frame(&frame, HOST_CALL_FRAME_LIMIT, &active)
            .expect("write host call");

        assert!(matches!(written, HostFrameWrite::Written));
        assert_eq!(recorder.chunks().len(), 1);
        assert!(matches!(
            recorder.frames().as_slice(),
            [WorkerResponseFrame::HostCall { payload: decoded, .. }] if *decoded == payload
        ));
    }

    #[test]
    fn a_host_request_is_one_write_and_decodes_to_the_frame() {
        let recorder = ChunkRecorder::default();
        let session = WorkerResponseSession::new(recorder.clone(), 7, identity());

        let written = session
            .shared
            .write_host_frame(
                &host_request(7, identity(), 41, HostRequestKind::Drain),
                HOST_REQUEST_FRAME_LIMIT,
                &active,
            )
            .expect("write host request");

        assert!(matches!(written, HostFrameWrite::Written));
        assert_eq!(
            recorder.chunks().len(),
            1,
            "the prefix and the body leave in one write"
        );
        assert!(matches!(
            recorder.frames().as_slice(),
            [WorkerResponseFrame::HostRequest {
                request_id: 7,
                call_id: 41,
                request: HostRequestKind::Drain,
                ..
            }]
        ));
    }

    #[test]
    fn the_widest_host_request_fits_its_frame_limit() {
        let recorder = ChunkRecorder::default();
        let session = WorkerResponseSession::new(recorder.clone(), u64::MAX, identity());
        let widest = WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, NonZeroU32::MAX);

        for request in [
            HostRequestKind::Status,
            HostRequestKind::Drain,
            HostRequestKind::RecycleWorker,
        ] {
            let written = session
                .shared
                .write_host_frame(
                    &host_request(
                        u64::MAX,
                        widest,
                        ripht_php_protocol::MAX_HOST_CALL_ID,
                        request,
                    ),
                    HOST_REQUEST_FRAME_LIMIT,
                    &active,
                )
                .expect("widest host request");

            assert!(matches!(written, HostFrameWrite::Written));
        }

        assert_eq!(recorder.frames().len(), 3);
    }

    #[test]
    fn an_ended_request_writes_nothing() {
        let recorder = ChunkRecorder::default();
        let session = WorkerResponseSession::new(recorder.clone(), 7, identity());

        let written = session
            .shared
            .write_host_frame(
                &host_request(7, identity(), 1, HostRequestKind::Status),
                HOST_REQUEST_FRAME_LIMIT,
                &|| false,
            )
            .expect("check before write");

        assert!(matches!(written, HostFrameWrite::RequestEnded));
        assert!(recorder.chunks().is_empty());
    }

    #[test]
    fn a_failing_writer_reports_the_failure() {
        let session = WorkerResponseSession::new(
            SharedWriter {
                fail_write: true,
                ..SharedWriter::default()
            },
            7,
            identity(),
        );

        assert!(matches!(
            session.shared.write_host_frame(
                &host_request(7, identity(), 1, HostRequestKind::Status),
                HOST_REQUEST_FRAME_LIMIT,
                &active
            ),
            Err(WorkerResponseError::Io(_))
        ));
    }

    /// A failed host request write may leave part of a frame on the transport,
    /// so it fails the session as any failed response write does.
    #[test]
    fn a_failed_host_request_write_poisons_the_session() {
        for (fail_write, fail_flush) in [(true, false), (false, true)] {
            let writer = SharedWriter {
                fail_write,
                fail_flush,
                ..SharedWriter::default()
            };
            let mut session = WorkerResponseSession::new(writer.clone(), 7, identity());
            let mut sink = session.take_sink().expect("response sink");

            assert!(matches!(
                session.shared.write_host_frame(
                    &host_request(7, identity(), 1, HostRequestKind::Status),
                    HOST_REQUEST_FRAME_LIMIT,
                    &active
                ),
                Err(WorkerResponseError::Io(_))
            ));
            assert_eq!(
                sink.write(b"body"),
                SinkResult::Abort,
                "fail_write {fail_write}, fail_flush {fail_flush}: the sink stops writing"
            );
            assert_eq!(sink.finish(), SinkResult::Abort);

            let written = writer.bytes.lock().expect("writer bytes").len();

            assert!(matches!(
                session.shared.write_host_frame(
                    &host_request(7, identity(), 2, HostRequestKind::Status),
                    HOST_REQUEST_FRAME_LIMIT,
                    &active
                ),
                Err(WorkerResponseError::SessionFailed)
            ));
            assert_eq!(
                writer.bytes.lock().expect("writer bytes").len(),
                written,
                "a later host request writes nothing"
            );
        }
    }

    /// One thread writes response frames the way the sink does (three writes
    /// under the writer lock) while another writes host requests. Every frame
    /// must survive intact, each side in its own order, and every host request
    /// must have left in a single write.
    #[test]
    fn host_requests_and_response_frames_do_not_interleave_under_contention() {
        const FRAMES: usize = 400;

        let recorder = ChunkRecorder::default();
        let session = WorkerResponseSession::new(recorder.clone(), 7, identity());
        let start = Arc::new(std::sync::Barrier::new(2));
        let responses = {
            let shared = Arc::clone(&session.shared);
            let start = Arc::clone(&start);

            std::thread::spawn(move || {
                start.wait();

                for index in 0..FRAMES {
                    emit(
                        &shared,
                        &WorkerResponseFrame::Body {
                            request_id: 7,
                            identity: identity(),
                            bytes: vec![b'x'; 300 + index % 50],
                        },
                    )
                    .expect("response frame");
                }
            })
        };
        let requests = {
            let shared = Arc::clone(&session.shared);
            let start = Arc::clone(&start);

            std::thread::spawn(move || {
                start.wait();

                for index in 0..FRAMES {
                    shared
                        .write_host_frame(
                            &host_request(7, identity(), index as u64 + 1, HostRequestKind::Status),
                            HOST_REQUEST_FRAME_LIMIT,
                            &active,
                        )
                        .expect("host request");
                }
            })
        };

        responses.join().expect("response writer");
        requests.join().expect("request writer");

        let mut bodies = 0_usize;
        let mut call_ids = Vec::new();

        for frame in recorder.frames() {
            match frame {
                WorkerResponseFrame::Body { bytes, .. } => {
                    assert_eq!(bytes, vec![b'x'; 300 + bodies % 50]);

                    bodies += 1;
                }
                WorkerResponseFrame::HostRequest { call_id, .. } => call_ids.push(call_id),
                other => panic!("unexpected {} frame", other.kind()),
            }
        }

        assert_eq!(bodies, FRAMES);
        assert_eq!(call_ids, (1..=FRAMES as u64).collect::<Vec<_>>());

        let whole_frames = recorder
            .chunks()
            .iter()
            .filter(|chunk| {
                chunk.len() > 4 && chunk[..4] == ((chunk.len() - 4) as u32).to_be_bytes()
            })
            .count();

        assert_eq!(whole_frames, FRAMES, "each host request is one write");
    }
}
