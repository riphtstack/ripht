//! Concurrent PHP host runtime, worker-pool control, and response types.
//!
//! [`HostRuntime`] ties together request routing ([`ServeResolver`]), bounded
//! admission queueing, worker supervision, rolling reloads, held SSE streams,
//! and live [`HostFact`](crate::HostFact) publishing. Most servers construct it
//! indirectly through [`ServerBuilder`](crate::ServerBuilder), then interact
//! with the running host through [`HostControl`].

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::request::Parts;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use crate::access::{AccessObserver, ObserverLease, next_request_id};
use crate::host_call::HostCalls;
use crate::pool::{WorkerPool, WorkerStopReason};
use crate::runtime::{
    EncodedFrame, RuntimeError, WorkerCommand, WorkerRequestControl, encode_trace_configuration,
};
use crate::status::{HostSnapshotOrigin, HostSnapshotPublication, latest_snapshot, snapshot_after};
use crate::stream::StreamHub;
use crate::traced_slots::TraceSample;
use crate::{
    FactPublisher, FactSubscriber, HOST_FACT_CAPACITY, HostSnapshot, HostSnapshotChange,
    HostSnapshotCursor, HostSnapshotUnavailable, PoolConfig, RequestId, ServePlan, ServeRequest,
    ServeResolver, ShutdownRequest, ShutdownSnapshot, WorkerCount, WorkerState, fact_channel,
};
use ripht_php_protocol::{
    DEFAULT_FRAME_LIMIT, FrameBytes, ProtocolError, TraceFunctionTypes, WorkerIdentity,
    WorkerResponseFrame, ensure_worker_request_size_with_limit,
};

/// Reason a PHP response stopped before finishing normally.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub enum PhpAbortReason {
    /// The HTTP client disconnected before the response finished.
    ClientClosed,
    /// Writing response frames to the worker's output sink failed.
    SinkFailure,
    /// The host explicitly aborted the request (for example during shutdown).
    HostAbort,
    /// The request exceeded its configured timeout.
    DeadlineExceeded,
}

/// Severity level of a PHP error, warning, or notice emitted during a request.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub enum PhpMessageLevel {
    /// System is unusable.
    Emergency,
    /// Action must be taken immediately.
    Alert,
    /// Critical condition.
    Critical,
    /// Runtime error (such as a PHP fatal or uncaught exception).
    Error,
    /// Non-fatal PHP warning (`E_WARNING`).
    Warning,
    /// PHP notice (`E_NOTICE`).
    Notice,
    /// Informational message.
    Info,
    /// Debug-level message.
    Debug,
}

/// One diagnostic message emitted by PHP while running a request.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PhpExecutionMessage {
    /// Message severity.
    pub level: PhpMessageLevel,
    /// Message text emitted by PHP.
    pub message: String,
}

/// One recorded PHP function or method call inside a [`PhpTrace`].
///
/// The call's wall-clock start time is [`PhpTrace::started_unix_ns`] +
/// [`Self::started_ns`], and its duration is [`Self::elapsed_ns`] (inclusive of
/// child calls). The gap between one sibling's end and the next sibling's start
/// shows untraced work between them, which is directly usable by span exporters.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PhpTraceNode {
    /// Index of the nearest recorded caller in [`PhpTrace::nodes`], or `None` for a root call.
    pub parent: Option<u32>,
    /// Index into [`PhpTrace::names`] (use [`PhpTrace::name_of`] to look it up safely).
    pub name: u32,
    /// Inclusive wall-clock duration in nanoseconds, including nested calls.
    pub elapsed_ns: u64,
    /// Nesting depth from a root call (`0` for a top-level recorded call).
    pub depth: u32,
    /// Nanoseconds elapsed from [`PhpTrace::started_unix_ns`] when this call began.
    pub started_ns: u64,
}

impl PhpTraceNode {
    /// Creates a trace node starting `started_ns` after the trace began and
    /// lasting `elapsed_ns`, under `parent`.
    #[must_use]
    pub fn new(
        parent: Option<u32>,
        name: u32,
        depth: u32,
        started_ns: u64,
        elapsed_ns: u64,
    ) -> Self {
        Self {
            parent,
            name,
            elapsed_ns,
            depth,
            started_ns,
        }
    }
}

/// Function-call tree recorded for one PHP request without needing Xdebug.
///
/// Function names are stored once in [`Self::names`] and referenced by index
/// from [`Self::nodes`] so large traces (tens of thousands of calls across a
/// few hundred functions) stay compact. Use [`Self::name_of`] to resolve a
/// node's name.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PhpTrace {
    /// Distinct PHP function and `Class::method` names recorded in this trace.
    pub names: Vec<String>,
    /// Recorded calls in execution order; every node's parent appears before it.
    pub nodes: Vec<PhpTraceNode>,
    /// Number of calls skipped or trimmed due to trace limits (`0` means complete).
    pub dropped: u64,
    /// Unix timestamp in nanoseconds when the trace started; `0` if the worker's
    /// wall clock was unavailable.
    pub started_unix_ns: u64,
    /// Observed argument and return value types per function, populated when
    /// [`TracePatterns::capture_types`] is enabled.
    pub types: Vec<TraceFunctionTypes>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// Include/exclude patterns deciding which PHP functions traced workers record.
///
/// Each pattern matches a PHP function name, a `Class::method` name, or a
/// prefix ending in `*` (for example `"App\\*"`, `"PDO::*"`, `"curl_*"`).
/// Excludes take precedence over includes, and an empty selection disables
/// recording. Apply live without restarting workers via
/// [`HostControl::set_trace_patterns`] or at startup via
/// [`ServerBuilder::trace_patterns`](crate::ServerBuilder::trace_patterns).
///
/// # Examples
///
/// ```
/// use ripht_host::TracePatterns;
///
/// let selection = TracePatterns::from_lists(
///     vec!["App\\*".into(), "PDO::*".into(), "curl_*".into()],
///     vec!["App\\Internal\\*".into()],
/// )
/// .capture_types(true);
///
/// assert!(selection.captures_types());
/// assert!(!selection.is_empty());
/// ```
pub struct TracePatterns {
    include: Vec<String>,
    exclude: Vec<String>,
    capture_types: bool,
}

impl TracePatterns {
    /// Creates an empty pattern set that records nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates trace patterns from prebuilt `include` and `exclude` lists.
    #[must_use]
    pub fn from_lists(include: Vec<String>, exclude: Vec<String>) -> Self {
        Self {
            include,
            exclude,
            capture_types: false,
        }
    }

    /// Adds a pattern for functions or methods to record.
    #[must_use]
    pub fn include(mut self, pattern: impl Into<String>) -> Self {
        self.include.push(pattern.into());
        self
    }

    /// Adds a pattern for functions or methods to skip even if they match an
    /// include pattern.
    #[must_use]
    pub fn exclude(mut self, pattern: impl Into<String>) -> Self {
        self.exclude.push(pattern.into());
        self
    }

    /// Enables or disables recording argument and return types per function in
    /// [`PhpTrace::types`].
    ///
    /// Keeps the first eight argument positions (later arguments fold into the
    /// eighth) and up to four observed object class names per position.
    #[must_use]
    pub fn capture_types(mut self, capture: bool) -> Self {
        self.capture_types = capture;
        self
    }

    /// Returns `true` if argument and return types are recorded.
    #[must_use]
    pub fn captures_types(&self) -> bool {
        self.capture_types
    }

    /// Returns the function patterns selected for tracing.
    #[must_use]
    pub fn includes(&self) -> &[String] {
        &self.include
    }

    /// Returns the function patterns excluded from tracing (takes precedence over includes).
    #[must_use]
    pub fn excludes(&self) -> &[String] {
        &self.exclude
    }

    /// Returns `true` when both include and exclude lists are empty (clears tracing).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }
}

#[derive(Clone, Debug)]
pub(super) struct TraceConfiguration {
    pub(super) revision: u64,
    pub(super) patterns: TracePatterns,
}

impl TraceConfiguration {
    pub(super) fn new(revision: u64, patterns: TracePatterns) -> Result<Self, RuntimeError> {
        let configuration = Self { revision, patterns };
        // The largest representable identity gives every real worker an equal
        // or smaller frame. Validation therefore happens before this desired
        // revision can replace the current one.
        configuration.encoded_for(WorkerIdentity::new(
            u32::MAX,
            NonZeroU64::MAX,
            NonZeroU32::MAX,
        ))?;

        Ok(configuration)
    }

    pub(super) fn encoded_for(
        &self,
        identity: WorkerIdentity,
    ) -> Result<EncodedFrame, RuntimeError> {
        encode_trace_configuration(
            self.revision,
            identity,
            self.patterns.includes(),
            self.patterns.excludes(),
            self.patterns.captures_types(),
        )
    }
}

impl PhpTrace {
    /// A trace that began at `started_unix_ns`, with `dropped` calls it could
    /// not record.
    #[must_use]
    pub fn new(
        names: Vec<String>,
        nodes: Vec<PhpTraceNode>,
        dropped: u64,
        started_unix_ns: u64,
    ) -> Self {
        Self {
            names,
            nodes,
            dropped,
            started_unix_ns,
            types: Vec::new(),
        }
    }

    /// The trace with its functions' argument and return types.
    #[must_use]
    pub fn with_types(mut self, types: Vec<TraceFunctionTypes>) -> Self {
        self.types = types;
        self
    }

    /// The name of a node, or `"<unknown>"` if its index is out of range.
    #[must_use]
    pub fn name_of(&self, node: &PhpTraceNode) -> &str {
        self.names
            .get(node.name as usize)
            .map_or("<unknown>", String::as_str)
    }
}

/// Summary of a PHP script's execution, attached to [`RequestCompletion::php`](crate::RequestCompletion::php).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PhpExecutionReport {
    /// Final HTTP status code produced by PHP.
    pub status_code: u16,
    /// Exit code passed to PHP `exit()`/`die()`, or `0` on normal completion.
    pub exit_status: i32,
    /// `true` if PHP finished without a fatal error or engine failure.
    pub succeeded: bool,
    /// `true` if the script called `fastcgi_finish_request()` to flush the HTTP
    /// response early and keep running in the background.
    pub finalized_early: bool,
    /// `true` if script execution or response streaming was aborted.
    pub aborted: bool,
    /// `true` if the HTTP client disconnected during execution.
    pub client_closed: bool,
    /// `true` if execution was cut off by the request timeout.
    pub timed_out: bool,
    /// Nanoseconds spent executing PHP after `fastcgi_finish_request()` flushed the response.
    pub post_finish_duration_ns: Option<u64>,
    /// Why execution or response delivery aborted, if it did.
    pub abort_reason: Option<PhpAbortReason>,
    /// PHP errors, warnings, and notices emitted during the request, in order:
    /// the first 500 and the last 500, and up to 16 KiB of each.
    pub messages: Vec<PhpExecutionMessage>,
    /// How many messages between those are missing.
    pub messages_left_out: u64,
}

/// Validated event received from a PHP worker during one request.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum PhpResponseEvent {
    /// HTTP status code and response headers from PHP.
    Head {
        /// HTTP response status code.
        status: u16,
        /// Response headers in the order PHP emitted them, each value the bytes
        /// PHP sent.
        headers: Vec<(String, Vec<u8>)>,
    },
    /// One chunk of response body bytes written by PHP.
    Body {
        /// Raw body bytes.
        bytes: Vec<u8>,
    },
    /// Flush barrier triggered by PHP `flush()` on a streamed response.
    Flush,
    /// End of the HTTP response body (PHP may continue running after `fastcgi_finish_request()`).
    ResponseEnd,
    /// A development-server router script returned `false`, asking the host to
    /// serve the target file or error page directly.
    RouterDeclined,
    /// Response delivery stopped early before finishing normally.
    ResponseAbort {
        /// Why response delivery stopped.
        reason: PhpAbortReason,
    },
    /// Recorded PHP function-call tree for this request.
    ///
    /// Arrives after `ResponseEnd` or `ResponseAbort` and before `RequestDone`.
    Trace {
        /// The recorded call tree.
        trace: PhpTrace,
    },
    /// Final event emitted after PHP request shutdown (`RSHUTDOWN`) completes.
    RequestDone {
        /// Execution summary for the request.
        report: PhpExecutionReport,
    },
}

impl PhpResponseEvent {
    /// Projects one validated worker frame onto the adapter's event type.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::UnsupportedFrame`] for a frame the worker transport
    /// handles itself and never forwards.
    fn from_frame(frame: &WorkerResponseFrame) -> Result<Self, ProtocolError> {
        Ok(match frame {
            WorkerResponseFrame::TraceSelectionRefused { .. }
            | WorkerResponseFrame::HostRequest { .. }
            | WorkerResponseFrame::HostCall { .. }
            | WorkerResponseFrame::ChildrenReady { .. } => {
                return Err(ProtocolError::UnsupportedFrame { kind: frame.kind() });
            }
            WorkerResponseFrame::Head {
                status, headers, ..
            } => Self::Head {
                status: *status,
                headers: headers.clone(),
            },
            WorkerResponseFrame::Body { bytes, .. } => Self::Body {
                bytes: bytes.clone(),
            },
            WorkerResponseFrame::Flush { .. } => Self::Flush,
            WorkerResponseFrame::ResponseEnd { .. } => Self::ResponseEnd,
            WorkerResponseFrame::RouterDeclined { .. } => Self::RouterDeclined,
            WorkerResponseFrame::ResponseAbort { reason, .. } => Self::ResponseAbort {
                reason: PhpAbortReason::from_wire(*reason),
            },
            WorkerResponseFrame::Trace {
                names,
                nodes,
                dropped,
                started_unix_ns,
                types,
                ..
            } => Self::Trace {
                trace: PhpTrace {
                    names: names.clone(),
                    nodes: nodes
                        .iter()
                        .map(|node| {
                            PhpTraceNode::new(
                                node.parent,
                                node.name,
                                node.depth,
                                node.started_ns,
                                node.elapsed_ns,
                            )
                        })
                        .collect(),
                    dropped: *dropped,
                    started_unix_ns: *started_unix_ns,
                    types: types.clone(),
                },
            },
            WorkerResponseFrame::RequestDone { report, .. } => Self::RequestDone {
                report: PhpExecutionReport::from_wire(report),
            },
        })
    }
}

impl PhpAbortReason {
    pub(crate) fn from_wire(value: ripht_php_protocol::WorkerAbortReason) -> Self {
        match value {
            ripht_php_protocol::WorkerAbortReason::ClientClosed => Self::ClientClosed,
            ripht_php_protocol::WorkerAbortReason::SinkFailure => Self::SinkFailure,
            ripht_php_protocol::WorkerAbortReason::HostAbort => Self::HostAbort,
            ripht_php_protocol::WorkerAbortReason::DeadlineExceeded => Self::DeadlineExceeded,
        }
    }
}

impl PhpMessageLevel {
    pub(crate) fn from_wire(value: ripht_php_protocol::WorkerMessageLevel) -> Self {
        match value {
            ripht_php_protocol::WorkerMessageLevel::Emergency => Self::Emergency,
            ripht_php_protocol::WorkerMessageLevel::Alert => Self::Alert,
            ripht_php_protocol::WorkerMessageLevel::Critical => Self::Critical,
            ripht_php_protocol::WorkerMessageLevel::Error => Self::Error,
            ripht_php_protocol::WorkerMessageLevel::Warning => Self::Warning,
            ripht_php_protocol::WorkerMessageLevel::Notice => Self::Notice,
            ripht_php_protocol::WorkerMessageLevel::Info => Self::Info,
            ripht_php_protocol::WorkerMessageLevel::Debug => Self::Debug,
        }
    }
}

impl PhpExecutionReport {
    pub(crate) fn from_wire(value: &ripht_php_protocol::WorkerExecutionReport) -> Self {
        Self {
            status_code: value.status_code,
            exit_status: value.exit_status,
            succeeded: value.succeeded,
            finalized_early: value.finalized_early,
            aborted: value.aborted,
            client_closed: value.client_closed,
            timed_out: value.timed_out,
            post_finish_duration_ns: value.post_finish_duration_ns,
            abort_reason: value.abort_reason.map(PhpAbortReason::from_wire),
            messages: value
                .messages
                .iter()
                .map(|message| PhpExecutionMessage {
                    level: PhpMessageLevel::from_wire(message.level),
                    message: message.message.clone(),
                })
                .collect(),
            messages_left_out: value.messages_left_out,
        }
    }
}

/// Converts one incoming request into a worker payload and consumes its
/// [`PhpResponseEvent`] stream to build a response.
///
/// [`host_router`](crate::host_router) calls your adapter factory once per
/// dynamic request. The host always drives the adapter in this order:
///
/// ```text
/// project(request) -> payload           once
/// [control(sender)]                     once, only if accepts_control() is true
/// emit(&event)                          once per validated PHP response event
/// finish() -> response                  once, after RequestDone
/// ```
///
/// Events passed to [`Self::emit`] have already been validated for identity and
/// ordering: `Head`, zero or more `Body` / `Flush` events, `ResponseEnd` (or
/// `ResponseAbort`), an optional `Trace`, and finally `RequestDone`. For
/// standard PHP workers, `project` typically calls
/// [`project_request`](crate::project_request).
///
/// # Examples
///
/// ```
/// use ripht_host::{
///     DynamicRequest, FrameBytes, PhpResponseEvent, RuntimeAdapter, RuntimeError,
/// };
///
/// #[derive(serde::Serialize)]
/// struct Page {
///     path: String,
/// }
///
/// impl FrameBytes for Page {}
///
/// #[derive(Default)]
/// struct Collect(Vec<u8>);
///
/// impl RuntimeAdapter<DynamicRequest> for Collect {
///     type Payload = Page;
///     type Response = Vec<u8>;
///
///     fn project(&mut self, req: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
///         Ok(Page { path: req.path })
///     }
///     fn emit(&mut self, event: &PhpResponseEvent) -> Result<(), RuntimeError> {
///         if let PhpResponseEvent::Body { bytes } = event {
///             self.0.extend_from_slice(bytes);
///         }
///         Ok(())
///     }
///     fn finish(self) -> Result<Self::Response, RuntimeError> {
///         Ok(self.0)
///     }
/// }
/// # let mut adapter = Collect::default();
/// # adapter.emit(&PhpResponseEvent::Body { bytes: b"hi".to_vec() })?;
/// # assert_eq!(adapter.finish()?, b"hi");
/// # Ok::<(), RuntimeError>(())
/// ```
pub trait RuntimeAdapter<Request>: Sized {
    /// Payload sent to the worker for one request: its JSON, and the bytes
    /// [`FrameBytes`] names after it.
    type Payload: Serialize + FrameBytes;
    /// Output produced after PHP finishes the request.
    type Response;

    /// Converts a host request into the payload sent to the worker.
    fn project(&mut self, request: Request) -> Result<Self::Payload, RuntimeError>;

    /// Returns `true` if this adapter wants a [`WorkerRequestControl`] handle
    /// to send cooperative abort/disconnect signals while PHP runs.
    fn accepts_control(&self) -> bool {
        false
    }

    /// Receives the request's [`WorkerRequestControl`] handle when
    /// [`Self::accepts_control`] returns `true`.
    fn control(&mut self, _control: WorkerRequestControl) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Returns `true` if this adapter reports
    /// [`PhpExecutionReport::messages`] itself, so the host does not log them.
    fn reports_messages(&self) -> bool {
        false
    }

    /// Handles one validated [`PhpResponseEvent`] from the worker.
    fn emit(&mut self, event: &PhpResponseEvent) -> Result<(), RuntimeError>;

    /// Produces the final response after `RequestDone`.
    fn finish(self) -> Result<Self::Response, RuntimeError>;
}

/// Final result returned once a host finishes shutting down and reaping workers.
#[derive(Clone, Debug)]
pub struct ShutdownOutcome {
    /// Final [`ShutdownSnapshot`] in [`ShutdownPhase::Stopped`](crate::ShutdownPhase::Stopped).
    pub snapshot: ShutdownSnapshot,
    /// IDs of queued requests that were abandoned because shutdown was forced
    /// or hit its deadline.
    pub abandoned_request_ids: Vec<u64>,
}

/// Running PHP worker pool with request routing, bounded queueing, and supervision.
///
/// Most callers build and manage this through [`ServerBuilder`](crate::ServerBuilder).
/// Call [`Self::shutdown`] before exiting so every worker process is drained
/// and reaped cleanly; dropping the last runtime and [`HostControl`] handle
/// triggers best-effort forced cleanup on Tokio instead.
pub struct HostRuntime<I, P> {
    resolver: watch::Receiver<Arc<ServeResolver>>,
    admission: mpsc::UnboundedSender<AdmissionCommand<P>>,
    server_control: HostControl,
    host_port: HostRequestPort,
    capacity: Arc<AdmissionCapacity>,
    request_timeout: Duration,
    frame_limit: usize,
    background_failures: BackgroundFailures,
    maintenance: MaintenanceWake,
    request_ids: AtomicU64,
    trace_sample: TraceSample,
    _init: Arc<I>,
}

/// Cloneable control handle for observing, reloading, tracing, and stopping a running host.
///
/// Obtain one from [`RunningServer::control`](crate::RunningServer::control),
/// [`PhpPool::control`](crate::PhpPool::control), or [`HostRuntime::control`].
/// Because it is non-generic, it can be passed freely to background tasks,
/// signal handlers, admin endpoints, or telemetry subscribers.
///
/// With a `HostControl` you can:
///
/// - Read a live status snapshot ([`Self::snapshot`], [`Self::snapshot_after`]).
/// - Subscribe to request completions, PHP traces, and worker events ([`Self::subscribe_facts`]).
/// - Roll every worker to a fresh PHP generation with the listener open ([`Self::roll_workers`]).
/// - Update PHP function trace patterns live without restarting ([`Self::set_trace_patterns`]).
/// - Stop accepting traffic and drain or force-stop the pool ([`Self::request_shutdown`], [`Self::shutdown`], [`Self::wait_stopped`]).
#[derive(Clone)]
pub struct HostControl {
    control: mpsc::Sender<ControlCommand>,
    status: watch::Receiver<HostSnapshotPublication>,
    facts: FactPublisher,
    listener_stop: Arc<Mutex<Option<ListenerStop>>>,
    streams: StreamHub,
    drain: Arc<Drain>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ListenerStopReason {
    Control,
    Drop,
}

pub(crate) struct ListenerStop {
    listener: oneshot::Sender<()>,
    supervisor: oneshot::Sender<ListenerStopReason>,
}

#[derive(Clone)]
pub(crate) struct BackgroundFailures {
    count: Arc<AtomicU64>,
    maintenance: MaintenanceWake,
}

impl BackgroundFailures {
    const SEALED: u64 = 1 << 63;
    const COUNT_MASK: u64 = Self::SEALED - 1;

    fn new(maintenance: MaintenanceWake) -> Self {
        Self {
            count: Arc::new(AtomicU64::new(0)),
            maintenance,
        }
    }

    /// Records a failure before the terminal snapshot seals the aggregate.
    ///
    /// A late failure still belongs to its request-completion fact, but it
    /// cannot revise a snapshot that already declared itself terminal.
    pub(crate) fn record(&self) -> bool {
        let recorded = self
            .count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
                (state & Self::SEALED == 0).then(|| state.saturating_add(1).min(Self::COUNT_MASK))
            })
            .is_ok();
        if recorded {
            self.maintenance.notify();
        }
        recorded
    }

    pub(crate) fn count(&self) -> u64 {
        self.count.load(Ordering::SeqCst) & Self::COUNT_MASK
    }

    pub(crate) fn seal(&self) {
        let _ = self.count.fetch_or(Self::SEALED, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub(crate) struct MaintenanceWake {
    sender: mpsc::Sender<()>,
}

impl MaintenanceWake {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<()>) {
        let (sender, receiver) = mpsc::channel(1);

        (Self { sender }, receiver)
    }

    pub(crate) fn notify(&self) {
        match self.sender.try_send(()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
            Err(mpsc::error::TrySendError::Closed(())) => {}
        }
    }
}

pub(crate) struct AdmissionReservation {
    arrival: Arrival,
    permit: AdmissionPermit,
    deadline: tokio::time::Instant,
}

struct AdmissionCapacity {
    total: usize,
    limit: AtomicUsize,
    used: AtomicUsize,
}

impl AdmissionCapacity {
    fn new(total: usize) -> Arc<Self> {
        Arc::new(Self {
            total,
            limit: AtomicUsize::new(total),
            used: AtomicUsize::new(0),
        })
    }

    fn try_acquire(self: &Arc<Self>) -> Result<AdmissionPermit, RuntimeError> {
        loop {
            let used = self.used.load(Ordering::SeqCst);
            if used >= self.limit.load(Ordering::SeqCst) {
                return Err(RuntimeError::Admission(crate::AdmissionError::QueueFull));
            }
            let next = used + 1;
            if self
                .used
                .compare_exchange(used, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                continue;
            }
            if next <= self.limit.load(Ordering::SeqCst) {
                return Ok(AdmissionPermit {
                    capacity: Arc::clone(self),
                });
            }

            self.used.fetch_sub(1, Ordering::SeqCst);
            return Err(RuntimeError::Admission(crate::AdmissionError::QueueFull));
        }
    }

    fn reconcile(&self, unavailable_workers: usize) {
        self.limit.store(
            self.total.saturating_sub(unavailable_workers),
            Ordering::SeqCst,
        );
    }
}

struct AdmissionPermit {
    capacity: Arc<AdmissionCapacity>,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        let previous = self.capacity.used.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(previous > 0, "admission permit count underflow");
    }
}

/// Shared concurrent host handle used by Axum state.
pub type SharedHostRuntime<I, P> = Arc<HostRuntime<I, P>>;

impl<I, P> HostRuntime<I, P>
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
{
    /// Starts every configured slot and validates each worker handshake.
    ///
    /// `commands` supplies one [`WorkerCommand`](crate::WorkerCommand) per
    /// worker slot: its length **must equal** the pool's fixed worker
    /// count, or startup fails with
    /// [`RuntimeError::WorkerCommandCount`](crate::RuntimeError) before
    /// anything spawns. Each worker must complete its handshake within the
    /// pool's startup timeout; under [`ProcessModel::Fork`](crate::ProcessModel)
    /// the first worker's timeout also covers starting the template it forks
    /// from.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::MissingCommands`](crate::RuntimeError) for an empty
    /// command list, [`RuntimeError::TooManyCommands`](crate::RuntimeError)
    /// past `u32::MAX`, [`RuntimeError::WorkerCommandCount`](crate::RuntimeError)
    /// on the count mismatch; spawn, handshake, and protocol failures
    /// surface as their respective [`RuntimeError`](crate::RuntimeError)
    /// variants.
    pub async fn start(
        config: PoolConfig,
        commands: Vec<WorkerCommand>,
        init: I,
        resolver: ServeResolver,
    ) -> Result<Self, RuntimeError> {
        let (runtime, _startup_facts) =
            Self::start_with_facts(config, commands, init, resolver).await?;

        Ok(runtime)
    }

    /// Starts every configured worker slot and also returns a [`FactSubscriber`]
    /// that captures worker startup events.
    ///
    /// Subscriptions created later with [`HostControl::subscribe_facts`]
    /// start at the moment of subscription and do not replay startup events.
    ///
    /// # Errors
    ///
    /// Returns the same startup failures as [`Self::start`].
    pub async fn start_with_facts(
        config: PoolConfig,
        commands: Vec<WorkerCommand>,
        init: I,
        resolver: ServeResolver,
    ) -> Result<(Self, FactSubscriber), RuntimeError> {
        Self::start_with_facts_inner(config, commands, init, resolver, HostCalls::default(), None)
            .await
    }

    /// Starts as [`start_with_facts`](Self::start_with_facts) does, with the
    /// handlers the host runs for its workers' host calls.
    pub(crate) async fn start_with_facts_inner(
        config: PoolConfig,
        commands: Vec<WorkerCommand>,
        init: I,
        resolver: ServeResolver,
        mut host_calls: HostCalls,
        startup_cancel: Option<watch::Receiver<bool>>,
    ) -> Result<(Self, FactSubscriber), RuntimeError> {
        let command_count =
            u32::try_from(commands.len()).map_err(|_| RuntimeError::TooManyCommands)?;
        let count = NonZeroU32::new(command_count).ok_or(RuntimeError::MissingCommands)?;
        let pool = match config.workers() {
            WorkerCount::Fixed(expected) if expected == count => {
                WorkerPool::from_fixed(config.clone())?
            }
            WorkerCount::Fixed(expected) => {
                return Err(RuntimeError::WorkerCommandCount {
                    expected: expected.get(),
                    actual: count.get(),
                });
            }
            WorkerCount::Auto => WorkerPool::from_auto(config.clone(), || count)?,
        };
        #[cfg(unix)]
        let commands = match config.process_model() {
            crate::ProcessModel::Fork => crate::worker_template::fork_from_templates(commands),
            crate::ProcessModel::Exec => commands,
        };
        let commands = commands
            .into_iter()
            .enumerate()
            .map(|(slot, command)| (slot as u32, command))
            .collect::<BTreeMap<_, _>>();
        let init = Arc::new(init);
        let snapshot_origin = HostSnapshotOrigin::allocate();
        let (status_tx, status) = watch::channel(HostSnapshotPublication::Unavailable(
            HostSnapshotUnavailable::Incomplete,
        ));
        let total_capacity = (count.get() as usize)
            .checked_add(config.queue().get() as usize)
            .ok_or(RuntimeError::TooManyCommands)?;
        let capacity = AdmissionCapacity::new(total_capacity);
        let fact_capacity =
            NonZeroUsize::new(HOST_FACT_CAPACITY).expect("host fact capacity is nonzero");
        let (facts, startup_facts) = fact_channel(fact_capacity)
            .expect("the fixed host fact capacity is a supported power of two");
        let request_timeout = config.request_timeout();
        let shutdown_grace = config.shutdown_grace();
        let (admission, admission_rx) = mpsc::unbounded_channel();
        let (maintenance, maintenance_rx) = MaintenanceWake::channel();
        let background_failures = BackgroundFailures::new(maintenance.clone());
        let streams = StreamHub::new(maintenance.clone());
        let drain = Drain::new(maintenance.clone());
        let (control, control_rx) = mpsc::channel(8);
        let (ready_tx, ready_rx) = oneshot::channel();
        let (resolver_tx, resolver) = watch::channel(Arc::new(resolver));

        tokio::spawn(run_supervisor(
            Supervisor {
                config,
                pool,
                commands,
                resolver_tx,
                init: Arc::clone(&init),
                admission_rx,
                maintenance_rx,
                control_rx,
                status_tx,
                ready_tx,
                capacity: Arc::clone(&capacity),
                facts: facts.clone(),
                background_failures: background_failures.clone(),
                snapshot_origin,
                streams: streams.clone(),
                drain: Arc::clone(&drain),
            },
            startup_cancel,
        ));
        ready_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;
        let server_control = HostControl {
            control,
            status,
            facts: facts.clone(),
            listener_stop: Arc::new(Mutex::new(None)),
            streams,
            drain,
        };
        server_control.streams.serve_publish_call(&mut host_calls);
        let host_port = server_control.host_request_port(shutdown_grace, host_calls);

        Ok((
            Self {
                resolver,
                admission,
                server_control,
                host_port,
                capacity,
                request_timeout,
                frame_limit: DEFAULT_FRAME_LIMIT,
                background_failures,
                maintenance,
                request_ids: AtomicU64::new(0),
                trace_sample: TraceSample::default(),
                _init: init,
            },
            startup_facts,
        ))
    }

    /// Returns the [`HostControl`] that subscribes to facts, rolls workers and
    /// stops this host.
    #[must_use]
    pub fn control(&self) -> HostControl {
        self.server_control.clone()
    }

    /// Returns the hub that publishes to this host's held streams.
    ///
    /// Streams are held only by routers built with
    /// [`HostRouterConfig::held_streams`](crate::HostRouterConfig::held_streams);
    /// until one is, every publish returns `0`.
    #[must_use]
    pub fn streams(&self) -> StreamHub {
        self.server_control.streams()
    }

    /// Resolves a request without executing PHP or reading a static body.
    pub fn resolve(&self, request: &ServeRequest) -> ServePlan {
        let resolver = Arc::clone(&self.resolver.borrow());

        resolver.resolve(request)
    }

    /// Whether requests are served as php's development server serves them.
    pub fn is_development_server(&self) -> bool {
        self.resolver.borrow().is_development_server()
    }

    /// Projects, admits, dispatches, and completes one dynamic request.
    ///
    /// A caller that drops the future gives up the response. A request still
    /// in the queue then never starts. One a worker runs goes on to its end
    /// within the request timeout, except an event stream, which stops at its
    /// next output.
    pub async fn dispatch<Request, Adapter>(
        &self,
        request: Request,
        adapter: Adapter,
    ) -> Result<Adapter::Response, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P> + Send,
    {
        let request_id = self.next_request_id()?;
        let reservation = self.try_reserve(self.arrive()?)?;

        self.dispatch_reserved(request_id, reservation, request, adapter)
            .await
    }

    /// Replaces the trace selection applied at every worker's next request.
    ///
    /// The returned revision is monotonic for this host. A newly spawned or
    /// recycled worker receives the latest selection before it can serve. A
    /// successful delivery confirms that the complete frame was written to
    /// every live worker's input pipe. PHP applies the frame before the next
    /// request frame that follows it and reports a typed refusal at that
    /// request boundary when its observer was not armed.
    ///
    /// Selection validation failures preserve the preceding revision. A
    /// delivery failure leaves the new revision durable, removes every
    /// unconfirmed worker from service, and applies that revision to each
    /// replacement before it becomes available.
    pub async fn set_trace_patterns(&self, selection: TracePatterns) -> Result<u64, RuntimeError> {
        self.server_control.set_trace_patterns(selection).await
    }

    /// Replaces which requests traced workers record; every request until set.
    pub(crate) fn set_trace_sample(&mut self, sample: TraceSample) {
        self.trace_sample = sample;
    }

    pub(crate) fn samples(&self, request: &http::request::Parts) -> bool {
        self.trace_sample.samples(request)
    }

    fn next_request_id(&self) -> Result<RequestId, RuntimeError> {
        next_request_id(&self.request_ids)
    }

    /// Begins the access record of an HTTP request.
    pub(crate) fn observe(&self, request: &Parts) -> Result<AccessObserver, RuntimeError> {
        Ok(AccessObserver::new(
            self.next_request_id()?,
            request,
            self.server_control.fact_publisher(),
            self.server_control.drain.expect_record(),
        ))
    }

    /// Lets a request in at its head, unless the host stops.
    pub(crate) fn arrive(&self) -> Result<Arrival, RuntimeError> {
        self.server_control.drain.arrive()
    }

    /// Completes once a stop no longer waits for requests that have arrived.
    pub(crate) async fn arrivals_canceled(&self) {
        let mut status = self.server_control.status.clone();
        let _ = status
            .wait_for(|status| !matches!(status, HostSnapshotPublication::Snapshot(snapshot) if snapshot.phase().awaits_requests()))
            .await;
    }

    pub(crate) fn try_reserve(
        &self,
        arrival: Arrival,
    ) -> Result<AdmissionReservation, RuntimeError> {
        let snapshot = self
            .server_control
            .snapshot()
            .map_err(|_| RuntimeError::SupervisorClosed)?;
        if !snapshot.phase().awaits_requests() {
            return Err(RuntimeError::Admission(crate::AdmissionError::Draining));
        }
        if snapshot.workers().iter().all(|worker| {
            matches!(
                worker.state,
                WorkerState::Dead | WorkerState::Unavailable | WorkerState::Retrying
            )
        }) {
            return Err(RuntimeError::WorkerUnavailable);
        }
        reserve_admission(arrival, &self.capacity, self.request_timeout)
    }

    pub(crate) async fn dispatch_reserved<Request, Adapter>(
        &self,
        request_id: RequestId,
        reservation: AdmissionReservation,
        request: Request,
        adapter: Adapter,
    ) -> Result<Adapter::Response, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P> + Send,
    {
        let mut dispatch = self
            .begin_dispatch_reserved(
                request_id,
                reservation,
                request,
                adapter,
                DispatchOrigin::Direct,
            )
            .await?;
        while let Some(frame) = dispatch.next_frame().await {
            if let Err(operation) = dispatch.emit(&frame) {
                return Err(dispatch.abort_cleanup(operation).await);
            }
        }

        dispatch.finish().await
    }

    pub(crate) async fn begin_dispatch_reserved<Request, Adapter>(
        &self,
        request_id: RequestId,
        reservation: AdmissionReservation,
        request: Request,
        mut adapter: Adapter,
        origin: DispatchOrigin,
    ) -> Result<OwnedDispatch<Request, Adapter>, RuntimeError>
    where
        Adapter: RuntimeAdapter<Request, Payload = P> + Send,
    {
        let (require_control, observer, sampled) = match origin {
            DispatchOrigin::Direct => (false, None, true),
            DispatchOrigin::Http { observer, sampled } => (true, Some(observer), sampled),
        };
        if adapter.reports_messages()
            && let Some(observer) = &observer
        {
            observer.leave_messages_to_adapter();
        }
        let payload = adapter.project(request)?;
        validate_payload_size(&payload, self.frame_limit)?;
        let (frames_tx, frames_rx) = mpsc::channel(1);
        let frames = ResponseFrames {
            receiver: frames_rx,
            maintenance: self.maintenance.clone(),
        };
        let (completion_tx, completion_rx) = oneshot::channel();
        let wants_control = require_control || adapter.accepts_control();
        let (worker_control_tx, worker_control_rx) = if wants_control {
            let (sender, receiver) = oneshot::channel();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        let (cancel_tx, cancel_rx) = watch::channel(None);
        let (admitted_tx, admitted_rx) = oneshot::channel();
        let command = AdmissionCommand {
            request_id,
            _arrival: reservation.arrival,
            work: Work {
                payload,
                frames: frames_tx,
                cancel_tx: cancel_tx.clone(),
                canceled: cancel_rx,
                completion: completion_tx,
                worker_control: worker_control_tx,
                host_port: Some(self.host_port.clone()),
                observer: ObserverLease::new(observer.clone()),
                _permit: reservation.permit,
                deadline: reservation.deadline,
                sampled,
                trace: sampled,
            },
            admitted: admitted_tx,
        };

        self.admission
            .send(command)
            .map_err(|_| RuntimeError::SupervisorClosed)?;
        admitted_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)??;
        let mut control = None;
        if let Some(worker_control_rx) = worker_control_rx {
            let worker_control = match worker_control_rx.await {
                Ok(control) => control,
                Err(_) => {
                    completion_rx
                        .await
                        .map_err(|_| RuntimeError::SupervisorClosed)??;

                    return Err(RuntimeError::SupervisorClosed);
                }
            };
            if adapter.accepts_control()
                && let Err(operation) = adapter.control(worker_control.clone())
            {
                cancel_request(&cancel_tx, WorkerStopReason::ResponseRefused);
                let cleanup = completion_rx
                    .await
                    .map_err(|_| RuntimeError::SupervisorClosed);

                return match cleanup {
                    Ok(Ok(())) => Err(operation),
                    Ok(Err(cleanup)) | Err(cleanup) => Err(RuntimeError::Cleanup {
                        operation: Box::new(operation),
                        cleanup: Box::new(cleanup),
                    }),
                };
            }
            control = Some(worker_control);
        }
        Ok(OwnedDispatch {
            adapter: Some(adapter),
            frames,
            completion: Some(completion_rx),
            cancellation: cancel_tx,
            control,
            observer,
            _request: PhantomData,
            background_failures: self.background_failures.clone(),
        })
    }

    /// Returns the latest complete immutable snapshot without waiting on work.
    ///
    /// A committed terminal snapshot remains available after the supervisor
    /// exits. A nonterminal cached value is refused once its producer closes.
    ///
    /// # Errors
    ///
    /// Returns a typed reason when no complete current snapshot is available.
    pub fn snapshot(&self) -> Result<Arc<HostSnapshot>, HostSnapshotUnavailable> {
        self.server_control.snapshot()
    }

    /// Requests shutdown and waits until all exact child processes are reaped.
    pub async fn shutdown(
        &self,
        request: ShutdownRequest,
    ) -> Result<ShutdownOutcome, RuntimeError> {
        self.server_control.shutdown(request).await
    }
}

impl HostControl {
    /// Subscribes to facts published after this call.
    #[must_use]
    pub fn subscribe_facts(&self) -> FactSubscriber {
        self.facts.subscribe()
    }

    pub(crate) fn fact_publisher(&self) -> FactPublisher {
        self.facts.clone()
    }

    pub(crate) fn attach_listener_stop(
        &self,
        listener: oneshot::Sender<()>,
        supervisor: oneshot::Sender<ListenerStopReason>,
    ) {
        let mut listener_stop = self
            .listener_stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        assert!(listener_stop.is_none(), "server listener already attached");
        *listener_stop = Some(ListenerStop {
            listener,
            supervisor,
        });
    }

    pub(crate) fn stop_listener(&self, reason: ListenerStopReason) {
        stop_listener(&self.listener_stop, reason);
    }

    pub(crate) fn streams(&self) -> StreamHub {
        self.streams.clone()
    }

    pub(crate) fn drain(&self) -> &Drain {
        &self.drain
    }

    /// Builds the port that responds to this host's worker-initiated requests.
    ///
    /// The port holds only weak handles to the control channel and the
    /// listener stop. A strong sender in a port would keep the supervisor's
    /// control channel open for as long as a queued request lives, and the
    /// supervisor treats a closed channel as the signal that no handle can ask
    /// it for cleanup any more.
    ///
    /// `grace` is the pool's shutdown grace; a drain requested through the
    /// port uses it as the soft deadline and twice it as the hard deadline.
    /// `calls` are the handlers the port runs for host calls.
    pub(crate) fn host_request_port(&self, grace: Duration, calls: HostCalls) -> HostRequestPort {
        HostRequestPort::new(
            &self.control,
            &self.listener_stop,
            self.status.clone(),
            grace,
            calls,
        )
    }

    /// Replaces the trace selection applied at every worker's next request.
    ///
    /// The returned revision is monotonic for this host. A newly spawned or
    /// recycled worker receives the latest selection before it can serve.
    ///
    /// # Errors
    ///
    /// Returns a typed runtime error when validation or delivery fails, or
    /// when the supervisor is no longer available.
    pub async fn set_trace_patterns(&self, selection: TracePatterns) -> Result<u64, RuntimeError> {
        let (result, response) = oneshot::channel();

        self.control
            .send(ControlCommand::ConfigureTrace { selection, result })
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?;

        response.await.map_err(|_| RuntimeError::SupervisorClosed)?
    }

    /// Replaces every worker with a new generation while the listener keeps
    /// accepting, and returns once every slot serves one.
    ///
    /// Idle workers stop first; a busy worker finishes its request, then
    /// stops. Requests that find no idle worker queue as they otherwise would.
    /// Under [`ProcessModel::Fork`](crate::ProcessModel) a new template starts
    /// for every distinct worker command and reports ready before any worker
    /// stops, so replacements start with PHP's startup files, OPcache and
    /// preload read afresh. The worker command, its environment and the init
    /// payload stay as the host started them.
    ///
    /// A roll requested while another runs replaces the workers the first one
    /// already replaced as well, and both calls return when it completes.
    ///
    /// # Errors
    ///
    /// - [`RollError::NotRunning`](crate::RollError::NotRunning) — the host
    ///   is draining or stopped, or begins to during the roll.
    /// - [`RollError::ReplacementFailed`](crate::RollError::ReplacementFailed)
    ///   — a new template or replacement failed to start, a replacement ended
    ///   before its first request, or templates were lost during the roll. No
    ///   further worker stops.
    /// - [`RollError::Runtime`](crate::RollError::Runtime) — the supervisor is
    ///   gone.
    pub async fn roll_workers(
        &self,
        request: crate::RollRequest,
    ) -> Result<crate::RollOutcome, crate::RollError> {
        let closed = crate::RollError::Runtime(RuntimeError::SupervisorClosed);
        let (result, response) = oneshot::channel();

        if self
            .control
            .send(ControlCommand::RollWorkers { request, result })
            .await
            .is_err()
        {
            return Err(closed);
        }

        response.await.unwrap_or(Err(closed))
    }

    /// Returns the latest complete immutable snapshot without waiting on work.
    ///
    /// # Errors
    ///
    /// Returns a typed reason when no complete current snapshot is available.
    pub fn snapshot(&self) -> Result<Arc<HostSnapshot>, HostSnapshotUnavailable> {
        latest_snapshot(&self.status)
    }

    /// Reports whether the latest complete snapshot is newer than `cursor`.
    ///
    /// # Errors
    ///
    /// Returns [`HostSnapshotUnavailable::ForeignCursor`] when the cursor came
    /// from another host, [`HostSnapshotUnavailable::Stale`] when it is ahead,
    /// or the same unavailability reported by [`Self::snapshot`].
    pub fn snapshot_after(
        &self,
        cursor: &HostSnapshotCursor,
    ) -> Result<HostSnapshotChange, HostSnapshotUnavailable> {
        snapshot_after(&self.status, cursor)
    }

    /// Stops attached listener acceptance and begins or tightens shutdown.
    ///
    /// # Errors
    ///
    /// Returns a typed runtime error when the supervisor rejects the request
    /// or is no longer available.
    pub async fn request_shutdown(
        &self,
        request: ShutdownRequest,
    ) -> Result<ShutdownSnapshot, RuntimeError> {
        begin_shutdown(
            self.control.clone(),
            &self.listener_stop,
            request,
            ShutdownScope::Any,
        )
        .await
    }

    /// Waits until all exact child processes are reaped.
    ///
    /// # Errors
    ///
    /// Returns a typed runtime error when shutdown cleanup fails or the
    /// supervisor is no longer available.
    pub async fn wait_stopped(&self) -> Result<ShutdownOutcome, RuntimeError> {
        let (result_tx, result_rx) = oneshot::channel();

        self.control
            .send(ControlCommand::WaitStopped(result_tx))
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?;

        result_rx
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?
    }

    /// Requests shutdown and waits until all exact child processes are reaped.
    ///
    /// # Errors
    ///
    /// Returns a typed runtime error when shutdown cannot begin or cleanup
    /// fails.
    pub async fn shutdown(
        &self,
        request: ShutdownRequest,
    ) -> Result<ShutdownOutcome, RuntimeError> {
        self.request_shutdown(request).await?;
        self.wait_stopped().await
    }
}

fn stop_listener(listener_stop: &Mutex<Option<ListenerStop>>, reason: ListenerStopReason) {
    let stop = listener_stop
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    // The reason goes first: the server task reads a listener that has ended
    // with no reason waiting as a listener that stopped on its own.
    if let Some(stop) = stop {
        let _ = stop.supervisor.send(reason);
        let _ = stop.listener.send(());
    }
}

pub(crate) async fn startup_canceled(cancellation: Option<&mut watch::Receiver<bool>>) {
    if let Some(cancellation) = cancellation
        && cancellation.wait_for(|canceled| *canceled).await.is_ok()
    {
        return;
    }
    std::future::pending().await
}

/// Stops listener acceptance, then asks the supervisor to begin or tighten
/// shutdown and waits for its verdict.
///
/// The listener stops first and unconditionally, so a supervisor whose control
/// channel is congested still stops accepting connections. The send runs in a
/// detached task: a caller that gives up waiting does not withdraw the command.
/// `scope` decides whether the supervisor acts once shutdown has already begun.
async fn begin_shutdown(
    control: mpsc::Sender<ControlCommand>,
    listener_stop: &Mutex<Option<ListenerStop>>,
    request: ShutdownRequest,
    scope: ShutdownScope,
) -> Result<ShutdownSnapshot, RuntimeError> {
    stop_listener(listener_stop, ListenerStopReason::Control);

    let (result_tx, result_rx) = oneshot::channel();
    let (completion_tx, completion_rx) = oneshot::channel();
    tokio::spawn(async move {
        let result = async {
            control
                .send(ControlCommand::RequestShutdown {
                    request,
                    scope,
                    result: result_tx,
                })
                .await
                .map_err(|_| RuntimeError::SupervisorClosed)?;

            result_rx
                .await
                .map_err(|_| RuntimeError::SupervisorClosed)?
        }
        .await;
        let _ = completion_tx.send(result);
    });

    completion_rx
        .await
        .map_err(|_| RuntimeError::SupervisorClosed)?
}

fn validate_payload_size<T: Serialize + FrameBytes>(
    payload: &T,
    limit: usize,
) -> Result<(), RuntimeError> {
    match ensure_worker_request_size_with_limit(payload, limit) {
        Err(ProtocolError::FrameTooLarge { length, limit }) => {
            Err(RuntimeError::RequestPayloadTooLarge { length, limit })
        }
        Err(error) => Err(RuntimeError::from_wire_protocol(error)),
        Ok(()) => Ok(()),
    }
}

fn reserve_admission(
    arrival: Arrival,
    capacity: &Arc<AdmissionCapacity>,
    timeout: Duration,
) -> Result<AdmissionReservation, RuntimeError> {
    let permit = capacity.try_acquire()?;
    let deadline = tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or(RuntimeError::DeadlineOverflow(crate::TimeoutPhase::Request))?;

    Ok(AdmissionReservation {
        arrival,
        permit,
        deadline,
    })
}

/// Holds why the host cancels a request, once it does.
type Cancellation = watch::Sender<Option<WorkerStopReason>>;

/// Cancels a request, unless it is canceled already.
fn cancel_request(cancellation: &Cancellation, reason: WorkerStopReason) {
    cancellation.send_if_modified(|canceled| {
        let first = canceled.is_none();
        canceled.get_or_insert(reason);

        first
    });
}

/// The frames of one response. Dropping them before the request ends says that
/// its client left, which takes the request out of the queue.
struct ResponseFrames {
    receiver: mpsc::Receiver<WorkerResponseFrame>,
    maintenance: MaintenanceWake,
}

impl Drop for ResponseFrames {
    fn drop(&mut self) {
        if !self.receiver.is_closed() {
            self.receiver.close();
            self.maintenance.notify();
        }
    }
}

pub(crate) struct OwnedDispatch<Request, Adapter> {
    adapter: Option<Adapter>,
    frames: ResponseFrames,
    completion: Option<oneshot::Receiver<Result<(), RuntimeError>>>,
    cancellation: Cancellation,
    control: Option<WorkerRequestControl>,
    observer: Option<AccessObserver>,
    _request: PhantomData<fn(Request)>,
    background_failures: BackgroundFailures,
}

impl<Request, Adapter> OwnedDispatch<Request, Adapter>
where
    Adapter: RuntimeAdapter<Request>,
{
    pub(crate) async fn next_frame(&mut self) -> Option<WorkerResponseFrame> {
        self.frames.receiver.recv().await
    }

    pub(crate) fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        let event = match PhpResponseEvent::from_frame(frame) {
            Ok(event) => event,
            Err(error) => {
                let error = RuntimeError::from_wire_protocol(error);

                if let Some(observer) = &self.observer {
                    observer.mark_runtime_error(&error);
                }

                return Err(error);
            }
        };
        if let Some(observer) = &self.observer {
            observer.observe_php_event(&event);
        }
        let result = self
            .adapter
            .as_mut()
            .expect("owned dispatch adapter")
            .emit(&event);
        if let Err(error) = &result
            && let Some(observer) = &self.observer
        {
            observer.mark_runtime_error(error);
        }
        result
    }

    pub(crate) fn control(&self) -> Option<WorkerRequestControl> {
        self.control.clone()
    }

    /// The id in the request's access record.
    pub(crate) fn request_id(&self) -> Option<RequestId> {
        self.observer.as_ref().map(AccessObserver::request_id)
    }

    pub(crate) fn mark_runtime_error(&self, error: &RuntimeError) {
        if let Some(observer) = &self.observer {
            observer.mark_runtime_error(error);
        }
    }

    pub(crate) fn background_failures(&self) -> BackgroundFailures {
        self.background_failures.clone()
    }

    pub(crate) async fn finish(mut self) -> Result<Adapter::Response, RuntimeError> {
        if let Err(error) = self.await_completion().await {
            if let Some(observer) = &self.observer {
                observer.mark_runtime_error(&error);
                observer.mark_php_terminal();
            }
            return Err(error);
        }
        let result = self
            .adapter
            .take()
            .expect("owned dispatch adapter")
            .finish();
        if let Err(error) = &result
            && let Some(observer) = &self.observer
        {
            observer.mark_runtime_error(error);
        }
        if let Some(observer) = &self.observer {
            observer.mark_php_terminal();
        }
        result
    }

    pub(crate) async fn abort_cleanup(mut self, operation: RuntimeError) -> RuntimeError {
        cancel_request(&self.cancellation, WorkerStopReason::ResponseRefused);
        let result = match self.await_completion().await {
            Ok(()) => operation,
            Err(cleanup) => RuntimeError::Cleanup {
                operation: Box::new(operation),
                cleanup: Box::new(cleanup),
            },
        };
        if let Some(observer) = &self.observer {
            observer.mark_runtime_error(&result);
            observer.mark_php_terminal();
        }
        result
    }

    async fn await_completion(&mut self) -> Result<(), RuntimeError> {
        self.completion
            .take()
            .expect("owned dispatch completion")
            .await
            .map_err(|_| RuntimeError::SupervisorClosed)?
    }
}

struct Work<P> {
    payload: P,
    frames: mpsc::Sender<WorkerResponseFrame>,
    cancel_tx: Cancellation,
    canceled: watch::Receiver<Option<WorkerStopReason>>,
    completion: oneshot::Sender<Result<(), RuntimeError>>,
    worker_control: Option<oneshot::Sender<WorkerRequestControl>>,
    /// Responds to the worker's host requests; a request without one is refused
    /// with `NotSupported`.
    host_port: Option<HostRequestPort>,
    observer: ObserverLease,
    _permit: AdmissionPermit,
    deadline: tokio::time::Instant,
    /// Whether the host's sampling picked this request for a trace.
    sampled: bool,
    /// Whether the worker records this request's trace; set when the
    /// request is leased, from `sampled` and the slot's kind.
    trace: bool,
}

/// Where a dispatched request came from.
pub(crate) enum DispatchOrigin {
    /// A direct [`HostRuntime::dispatch`]: worker control only when the
    /// adapter asks for it, no access record, and always sampled.
    Direct,
    /// The HTTP layer: worker control, its access record, and its sampling
    /// decision.
    Http {
        observer: AccessObserver,
        sampled: bool,
    },
}

struct AdmissionCommand<P> {
    request_id: RequestId,
    _arrival: Arrival,
    work: Work<P>,
    admitted: oneshot::Sender<Result<u64, RuntimeError>>,
}

enum ShutdownCompletion {
    Success(ShutdownOutcome),
    Failure(Vec<(u32, String)>),
}

impl ShutdownCompletion {
    fn send(&self, waiter: oneshot::Sender<Result<ShutdownOutcome, RuntimeError>>) {
        let result = match self {
            Self::Success(outcome) => Ok(outcome.clone()),
            Self::Failure(failures) => Err(RuntimeError::StopFailures(failures.clone())),
        };
        let _ = waiter.send(result);
    }
}

mod drain;
mod request_port;
mod slot;
mod supervisor;

pub(crate) use drain::{Arrival, Drain, PendingRecord};
pub(crate) use request_port::HostRequestPort;
use supervisor::{ControlCommand, ShutdownScope, Supervisor, run_supervisor};

#[cfg(test)]
mod tests;
