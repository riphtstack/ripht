//! PHP-aware request access observation.
//!
//! The observer is deliberately private to the host. It records only bounded,
//! request-safe metadata and waits for HTTP delivery, PHP cleanup, and host
//! dispatch cleanup before emitting one structured completion event.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use axum::body::Body;
use http_body::{Body as HttpBody, Frame, SizeHint};
use tracing::Level;

use crate::{PhpAbortReason, PhpExecutionReport, PhpResponseEvent, RuntimeError};

const MAX_LOG_PATH_BYTES: usize = 4096;

/// Host-owned request identity shared with the worker frame envelope.
pub(crate) type RequestId = u64;

/// Allocates the next nonzero host request identifier.
pub(crate) fn next_request_id(counter: &AtomicU64) -> Result<RequestId, RuntimeError> {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
            current.checked_add(1)
        })
        .map(|current| current + 1)
        .map_err(|_| RuntimeError::RequestIdExhausted)
}

/// Route selected for the request.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RouteKind {
    Static,
    Status,
    FrontController,
    ScriptFile,
    Redirect,
    NotFound,
    MethodNotAllowed,
    NotAcceptable,
    BadRequest,
    Forbidden,
    RequestError,
}

impl RouteKind {
    fn as_str(self) -> &'static str {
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

    pub(crate) fn needs_php(self) -> bool {
        matches!(self, Self::FrontController | Self::ScriptFile)
    }
}

/// Controlled terminal outcome written to the access stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Completed,
    Rejected,
    ServerError,
    ClientClosed,
    Timeout,
    Cancelled,
    SinkFailure,
    WorkerError,
    ProjectionError,
    ResponseBufferExhausted,
    CleanupError,
}

impl Outcome {
    fn as_str(self) -> &'static str {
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
}

#[derive(Clone, Debug)]
struct PhpFields {
    success: bool,
    exit_status: i32,
    finalized_early: bool,
    aborted: bool,
    client_closed: bool,
    timed_out: bool,
    post_finish_us: Option<u64>,
    abort_reason: Option<&'static str>,
    message_count: usize,
}

impl From<&PhpExecutionReport> for PhpFields {
    fn from(report: &PhpExecutionReport) -> Self {
        Self {
            success: report.php_success,
            exit_status: report.exit_status,
            finalized_early: report.finalized_early,
            aborted: report.aborted,
            client_closed: report.client_closed,
            timed_out: report.timed_out,
            post_finish_us: report.post_finish_duration_ns.map(|value| value / 1_000),
            abort_reason: report.abort_reason.map(abort_reason_name),
            message_count: report.messages.len(),
        }
    }
}

fn abort_reason_name(reason: PhpAbortReason) -> &'static str {
    match reason {
        PhpAbortReason::ClientClosed => "client_closed",
        PhpAbortReason::SinkFailure => "sink_failure",
        PhpAbortReason::HostAbort => "host_abort",
        PhpAbortReason::DeadlineExceeded => "deadline_exceeded",
    }
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, Debug)]
enum Failure {
    Rejected,
    ServerError,
    ClientClosed,
    Timeout,
    Cancelled,
    SinkFailure,
    WorkerError,
    ProjectionError,
    ResponseBufferExhausted,
    CleanupError,
}

impl Failure {
    fn outcome(self) -> Outcome {
        match self {
            Self::Rejected => Outcome::Rejected,
            Self::ServerError => Outcome::ServerError,
            Self::ClientClosed => Outcome::ClientClosed,
            Self::Timeout => Outcome::Timeout,
            Self::Cancelled => Outcome::Cancelled,
            Self::SinkFailure => Outcome::SinkFailure,
            Self::WorkerError => Outcome::WorkerError,
            Self::ProjectionError => Outcome::ProjectionError,
            Self::ResponseBufferExhausted => Outcome::ResponseBufferExhausted,
            Self::CleanupError => Outcome::CleanupError,
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Rejected => 1,
            Self::Cancelled => 2,
            Self::ClientClosed => 3,
            Self::WorkerError => 4,
            Self::ProjectionError => 5,
            Self::ResponseBufferExhausted => 6,
            Self::ServerError => 6,
            Self::SinkFailure => 7,
            Self::CleanupError => 8,
            Self::Timeout => 9,
        }
    }
}

struct AccessState {
    request_id: RequestId,
    method: String,
    path: String,
    started: Instant,
    route: Mutex<RouteKind>,
    status: AtomicU16,
    response_bytes: AtomicU64,
    body_terminal: AtomicBool,
    client_closed: AtomicBool,
    php_terminal: AtomicBool,
    dispatch_terminal: AtomicBool,
    response_finalized: AtomicBool,
    abandoned: AtomicBool,
    php: Mutex<Option<PhpFields>>,
    /// The request's call tree, when the worker recorded one. Held beside the
    /// PHP fields so it is emitted with the same correlation id as the access
    /// event rather than through a channel of its own.
    trace: Mutex<Option<crate::host::PhpTrace>>,
    failure: Mutex<Option<Failure>>,
    emitted: AtomicBool,
}

/// Cloneable handle carried by HTTP and worker completion paths.
#[derive(Clone)]
pub(crate) struct AccessObserver(Arc<AccessState>);

impl AccessObserver {
    pub(crate) fn new(request_id: RequestId, method: &str, path: &str) -> Self {
        Self(Arc::new(AccessState {
            request_id,
            method: method.to_string(),
            path: safe_path(path),
            started: Instant::now(),
            route: Mutex::new(RouteKind::RequestError),
            status: AtomicU16::new(0),
            response_bytes: AtomicU64::new(0),
            body_terminal: AtomicBool::new(false),
            client_closed: AtomicBool::new(false),
            php_terminal: AtomicBool::new(true),
            dispatch_terminal: AtomicBool::new(false),
            response_finalized: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            php: Mutex::new(None),
            trace: Mutex::new(None),
            failure: Mutex::new(None),
            emitted: AtomicBool::new(false),
        }))
    }

    pub(crate) fn set_route(&self, route: RouteKind) {
        *lock(&self.0.route) = route;
        self.0
            .php_terminal
            .store(!route.needs_php(), Ordering::Release);
    }

    pub(crate) fn set_status(&self, status: u16) {
        self.0.status.store(status, Ordering::Release);
    }

    pub(crate) fn mark_rejected(&self) {
        self.record_failure(Failure::Rejected);
    }

    pub(crate) fn mark_server_error(&self) {
        self.record_failure(Failure::ServerError);
    }

    pub(crate) fn mark_runtime_error(&self, error: &RuntimeError) {
        let failure = match error {
            RuntimeError::RequestTimeout => Failure::Timeout,
            RuntimeError::RequestCancelled => Failure::Cancelled,
            RuntimeError::ResponseProjection(_) | RuntimeError::RequestFrame(_) => {
                Failure::ProjectionError
            }
            RuntimeError::ResponseBufferExhausted => Failure::ResponseBufferExhausted,
            RuntimeError::Cleanup { .. }
            | RuntimeError::StartupCleanup { .. }
            | RuntimeError::StopFailures(_)
            | RuntimeError::SpawnCleanup(_) => Failure::CleanupError,
            RuntimeError::Admission(_) | RuntimeError::NoIdleWorker => Failure::Rejected,
            _ => Failure::WorkerError,
        };
        self.record_failure(failure);
    }

    pub(crate) fn observe_php_event(&self, event: &PhpResponseEvent) {
        match event {
            PhpResponseEvent::Head { status, .. } => self.set_status(*status),
            PhpResponseEvent::Trace { trace } => {
                *lock(&self.0.trace) = Some(trace.clone());
            }
            PhpResponseEvent::ResponseAbort { reason } => {
                self.record_failure(match reason {
                    PhpAbortReason::ClientClosed => Failure::ClientClosed,
                    PhpAbortReason::SinkFailure => Failure::SinkFailure,
                    PhpAbortReason::DeadlineExceeded => Failure::Timeout,
                    PhpAbortReason::HostAbort => Failure::Cancelled,
                });
            }
            PhpResponseEvent::RequestDone { report, .. } => {
                if report.timed_out {
                    self.record_failure(Failure::Timeout);
                } else if report.abort_reason == Some(PhpAbortReason::SinkFailure) {
                    self.record_failure(Failure::SinkFailure);
                } else if report.client_closed {
                    self.record_failure(Failure::ClientClosed);
                } else if report.aborted {
                    self.record_failure(Failure::Cancelled);
                }
                *lock(&self.0.php) = Some(PhpFields::from(report));
            }
            PhpResponseEvent::Body { .. }
            | PhpResponseEvent::Flush
            | PhpResponseEvent::ResponseEnd { .. } => {}
        }
    }

    pub(crate) fn mark_php_terminal(&self) {
        self.0.php_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn mark_dispatch_terminal(&self, error: Option<&RuntimeError>) {
        if let Some(error) = error {
            self.mark_runtime_error(error);
        }
        self.0.dispatch_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    fn mark_abandoned(&self) {
        self.record_failure(Failure::Cancelled);
        self.0.abandoned.store(true, Ordering::Release);
        self.0.body_terminal.store(true, Ordering::Release);
        self.0.php_terminal.store(true, Ordering::Release);
        self.0.dispatch_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn mark_response_finalized(&self) {
        self.0.response_finalized.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn add_response_bytes(&self, bytes: usize) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        let _ =
            self.0
                .response_bytes
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                    Some(current.saturating_add(bytes))
                });
    }

    pub(crate) fn mark_body_complete(&self) {
        self.0.body_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn mark_body_dropped(&self) {
        self.0.client_closed.store(true, Ordering::Release);
        self.record_failure(Failure::ClientClosed);
        self.0.body_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn mark_body_error(&self) {
        self.record_failure(Failure::WorkerError);
        self.0.body_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    fn record_failure(&self, failure: Failure) {
        let mut current = lock(&self.0.failure);
        if current.is_none_or(|existing| failure.rank() > existing.rank()) {
            *current = Some(failure);
        }
    }

    fn try_emit(&self) {
        if !self.0.body_terminal.load(Ordering::Acquire)
            || !self.0.php_terminal.load(Ordering::Acquire)
            || !self.0.dispatch_terminal.load(Ordering::Acquire)
            || (!self.0.response_finalized.load(Ordering::Acquire)
                && !self.0.abandoned.load(Ordering::Acquire))
            || self.0.emitted.load(Ordering::Acquire)
        {
            return;
        }
        if self
            .0
            .emitted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let route = *lock(&self.0.route);
        let failure = *lock(&self.0.failure);
        let outcome = failure.map_or(Outcome::Completed, Failure::outcome);
        let status = match self.0.status.load(Ordering::Acquire) {
            0 => 500,
            status => status,
        };
        let duration_us = u64::try_from(self.0.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let response_bytes = self.0.response_bytes.load(Ordering::Relaxed);
        let client_closed = self.0.client_closed.load(Ordering::Acquire);
        let php = lock(&self.0.php).clone();

        // Emitted before the access event so a reader sees the tree and then the
        // line that summarises the request it belongs to. Same subscriber, same
        // `--log-format` profiles, same correlation id — a trace is not a
        // separate output channel.
        if let Some(trace) = lock(&self.0.trace).take() {
            let rendered = render_trace(&trace);
            tracing::event!(
                target: "ripht::trace",
                Level::INFO,
                schema = "ripht.trace",
                schema_version = 1_u32,
                event = "request.trace",
                request_id = self.0.request_id,
                nodes = trace.nodes.len(),
                distinct = trace.names.len(),
                dropped = trace.dropped,
                truncated = trace.dropped > 0,
                tree = %rendered,
            );
        }

        match php {
            Some(php) => tracing::event!(
                target: "ripht::access",
                Level::INFO,
                schema = "ripht.access",
                schema_version = 1_u32,
                event = "request.complete",
                request_id = self.0.request_id,
                method = %self.0.method,
                path = %self.0.path,
                route_kind = route.as_str(),
                status,
                duration_us,
                response_bytes,
                outcome = outcome.as_str(),
                php_success = php.success,
                php_exit_status = php.exit_status,
                php_finalized_early = php.finalized_early,
                php_aborted = php.aborted,
                php_client_closed = php.client_closed || client_closed,
                php_timed_out = php.timed_out,
                php_post_finish_us = php.post_finish_us,
                php_abort_reason = php.abort_reason,
                php_message_count = php.message_count,
            ),
            None => tracing::event!(
                target: "ripht::access",
                Level::INFO,
                schema = "ripht.access",
                schema_version = 1_u32,
                event = "request.complete",
                request_id = self.0.request_id,
                method = %self.0.method,
                path = %self.0.path,
                route_kind = route.as_str(),
                status,
                duration_us,
                response_bytes,
                outcome = outcome.as_str(),
            ),
        }
    }
}

impl Drop for AccessObserver {
    fn drop(&mut self) {
        if Arc::strong_count(&self.0) == 1
            && self.0.dispatch_terminal.load(Ordering::Acquire)
            && !self.0.emitted.load(Ordering::Acquire)
        {
            self.mark_abandoned();
        }
    }
}

/// Internal observer ownership carried through queued work until dispatch
/// cleanup reaches the supervisor.
pub(crate) struct ObserverLease(Option<AccessObserver>);

impl ObserverLease {
    pub(crate) fn new(observer: Option<AccessObserver>) -> Self {
        Self(observer)
    }

    pub(crate) fn into_observer(mut self) -> Option<AccessObserver> {
        self.0.take()
    }
}

impl Drop for ObserverLease {
    fn drop(&mut self) {
        if let Some(observer) = self.0.take() {
            observer.mark_dispatch_terminal(Some(&RuntimeError::RequestCancelled));
        }
    }
}

/// Wraps one Axum response body and records bytes plus terminal delivery.
pub(crate) struct ObservedBody {
    inner: Body,
    observer: AccessObserver,
    terminal: bool,
}

impl ObservedBody {
    pub(crate) fn new(inner: Body, observer: AccessObserver) -> Self {
        Self {
            inner,
            observer,
            terminal: false,
        }
    }
}

impl HttpBody for ObservedBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match std::pin::Pin::new(&mut self.inner).poll_frame(context) {
            std::task::Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    self.observer.add_response_bytes(data.len());
                }
                std::task::Poll::Ready(Some(Ok(frame)))
            }
            std::task::Poll::Ready(Some(Err(error))) => {
                self.terminal = true;
                self.observer.mark_body_error();
                std::task::Poll::Ready(Some(Err(error)))
            }
            std::task::Poll::Ready(None) => {
                self.terminal = true;
                self.observer.mark_body_complete();
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for ObservedBody {
    fn drop(&mut self) {
        if !self.terminal {
            if self.inner.is_end_stream() {
                self.terminal = true;
                self.observer.mark_body_complete();
            } else {
                self.observer.mark_body_dropped();
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl fmt::Display for RouteKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn safe_path(path: &str) -> String {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    let path = path.split_once('#').map_or(path, |(path, _)| path);
    let mut safe = String::with_capacity(path.len().min(MAX_LOG_PATH_BYTES));
    for character in path.chars() {
        let character = if character.is_control() {
            '\u{fffd}'
        } else {
            character
        };
        if safe.len() + character.len_utf8() + '…'.len_utf8() > MAX_LOG_PATH_BYTES {
            safe.push('…');
            break;
        }
        safe.push(character);
    }
    safe
}

/// Renders a call tree as indented lines.
///
/// One field rather than one event per node: a request can record tens of
/// thousands of calls, and a subscriber that has to correlate that many events
/// to rebuild a tree is doing work the emitter already did.
///
/// Depth-limited and node-limited on purpose. A tree that does not fit a
/// terminal is not a diagnostic, and the elided count is reported rather than
/// silently omitted.
fn render_trace(trace: &crate::host::PhpTrace) -> String {
    const MAX_LINES: usize = 200;
    const MAX_DEPTH: u32 = 8;

    let mut rendered = String::new();
    let mut shown = 0_usize;

    for node in &trace.nodes {
        if node.depth > MAX_DEPTH {
            continue;
        }
        if shown >= MAX_LINES {
            rendered.push_str(&format!("\n… {} more nodes", trace.nodes.len() - shown));
            break;
        }
        if shown > 0 {
            rendered.push('\n');
        }
        rendered.push_str(&format!(
            "{:>10.3}ms {}{}",
            node.elapsed_ns as f64 / 1_000_000.0,
            "  ".repeat(node.depth as usize),
            trace.name_of(node)
        ));
        shown += 1;
    }
    rendered
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};

    use http_body_util::BodyExt;
    use tracing::Subscriber;
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::registry::LookupSpan;

    use crate::{PhpExecutionMessage, PhpMessageLevel};

    use super::*;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

    impl<S> Layer<S> for Capture
    where
        S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    {
        fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
            let mut fields = BTreeMap::new();
            event.record(&mut FieldCapture(&mut fields));
            self.0.lock().expect("capture lock").push(fields);
        }
    }

    struct FieldCapture<'a>(&'a mut BTreeMap<String, String>);

    impl Visit for FieldCapture<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_i64(&mut self, field: &Field, value: i64) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }

    fn capture_event(observer: AccessObserver) -> Vec<BTreeMap<String, String>> {
        let capture = Capture::default();
        let events = Arc::clone(&capture.0);
        let subscriber = tracing_subscriber::registry().with(capture);
        tracing::subscriber::with_default(subscriber, || {
            observer.mark_response_finalized();
            observer.mark_dispatch_terminal(None);
            observer.mark_body_complete();
        });
        Arc::try_unwrap(events)
            .expect("capture references released")
            .into_inner()
            .expect("capture lock")
    }

    #[test]
    fn request_ids_are_nonzero_and_fail_closed_on_overflow() {
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(next_request_id(&counter).expect("last id"), u64::MAX);
        assert!(matches!(
            next_request_id(&counter),
            Err(RuntimeError::RequestIdExhausted)
        ));
    }

    #[test]
    fn path_logging_removes_query_fragment_and_bounds_control_data() {
        let safe = safe_path("/safe?token=secret#fragment\n");
        assert!(!safe.contains("secret"));
        assert!(!safe.contains('\n'));

        let safe = safe_path(&format!("/{}", "x".repeat(5000)));
        assert!(safe.len() <= MAX_LOG_PATH_BYTES);
        assert!(safe.ends_with('…'));
    }

    #[test]
    fn response_buffer_exhaustion_has_a_distinct_failure_outcome() {
        let observer = AccessObserver::new(11, "GET", "/buffered");

        observer.mark_runtime_error(&RuntimeError::ResponseBufferExhausted);

        assert!(matches!(
            *lock(&observer.0.failure),
            Some(Failure::ResponseBufferExhausted)
        ));
        assert_eq!(
            Failure::ResponseBufferExhausted.outcome(),
            Outcome::ResponseBufferExhausted
        );
    }

    #[test]
    fn static_completion_emits_one_allowlisted_event() {
        let observer = AccessObserver::new(7, "GET", "/asset?token=secret");
        observer.set_route(RouteKind::Static);
        observer.set_status(200);
        observer.add_response_bytes(12);
        let events = capture_event(observer.clone());
        observer.mark_body_complete();

        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].get("event"),
            Some(&"request.complete".to_string())
        );
        assert_eq!(events[0].get("request_id"), Some(&"7".to_string()));
        assert_eq!(events[0].get("path"), Some(&"/asset".to_string()));
        assert_eq!(events[0].get("response_bytes"), Some(&"12".to_string()));
        assert!(!events[0].contains_key("php_success"));
    }

    #[test]
    fn response_completion_waits_for_dispatch_cleanup() {
        let observer = AccessObserver::new(9, "GET", "/asset");
        observer.set_route(RouteKind::Static);
        observer.set_status(200);
        let capture = Capture::default();
        let events = Arc::clone(&capture.0);
        let subscriber = tracing_subscriber::registry().with(capture);

        tracing::subscriber::with_default(subscriber, || {
            observer.mark_response_finalized();
            observer.mark_body_complete();
            assert!(events.lock().expect("capture lock").is_empty());
            observer.mark_dispatch_terminal(None);
        });

        assert_eq!(events.lock().expect("capture lock").len(), 1);
    }

    #[test]
    fn sink_failure_remains_distinct_from_client_close() {
        let observer = AccessObserver::new(10, "GET", "/stream");
        observer.set_route(RouteKind::FrontController);
        observer.observe_php_event(&PhpResponseEvent::ResponseAbort {
            reason: PhpAbortReason::SinkFailure,
        });
        observer.observe_php_event(&PhpResponseEvent::RequestDone {
            report: PhpExecutionReport {
                status_code: 200,
                exit_status: 0,
                php_success: false,
                finalized_early: false,
                aborted: true,
                client_closed: false,
                timed_out: false,
                post_finish_duration_ns: None,
                abort_reason: Some(PhpAbortReason::SinkFailure),
                messages: Vec::new(),
            },
            shutdown: None,
        });
        observer.mark_php_terminal();

        let events = capture_event(observer);

        assert_eq!(events[0].get("outcome"), Some(&"sink_failure".to_string()));
    }

    #[tokio::test]
    async fn consuming_an_end_stream_body_is_complete() {
        let observer = AccessObserver::new(11, "HEAD", "/asset");
        observer.set_route(RouteKind::Static);
        observer.set_status(200);
        let capture = Capture::default();
        let events = Arc::clone(&capture.0);
        let subscriber = tracing_subscriber::registry().with(capture);

        let _default = tracing::subscriber::set_default(subscriber);
        observer.mark_response_finalized();
        observer.mark_dispatch_terminal(None);
        let mut body = ObservedBody::new(Body::empty(), observer.clone());
        assert!(body.frame().await.is_none());
        drop(body);

        let events = events.lock().expect("capture lock");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].get("outcome"), Some(&"completed".to_string()));
    }

    #[test]
    fn php_completion_preserves_report_without_message_text() {
        let observer = AccessObserver::new(8, "GET", "/");
        observer.set_route(RouteKind::FrontController);
        observer.observe_php_event(&PhpResponseEvent::Head {
            status: 201,
            headers: Vec::new(),
            shutdown: None,
        });
        observer.observe_php_event(&PhpResponseEvent::RequestDone {
            report: PhpExecutionReport {
                status_code: 201,
                exit_status: 0,
                php_success: true,
                finalized_early: true,
                aborted: false,
                client_closed: false,
                timed_out: false,
                post_finish_duration_ns: Some(2_500),
                abort_reason: None,
                messages: vec![PhpExecutionMessage {
                    level: PhpMessageLevel::Warning,
                    message: "secret=do-not-log".to_string(),
                }],
            },
            shutdown: None,
        });
        observer.mark_php_terminal();
        observer.set_status(201);
        let events = capture_event(observer.clone());
        observer.mark_body_complete();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].get("php_success"), Some(&"true".to_string()));
        assert_eq!(events[0].get("php_post_finish_us"), Some(&"2".to_string()));
        assert_eq!(events[0].get("php_message_count"), Some(&"1".to_string()));
        assert!(!events[0].values().any(|value| value.contains("secret")));
    }
}
