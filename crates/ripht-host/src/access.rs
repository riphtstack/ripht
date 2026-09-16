//! PHP-aware request access observation.
//!
//! The observer is deliberately private to the host. It records only bounded,
//! request-safe metadata and waits for HTTP delivery, PHP cleanup, and host
//! dispatch cleanup before emitting one structured completion event.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use axum::body::Body;
use http_body::{Body as HttpBody, Frame, SizeHint};
use tracing::Level;

use crate::{
    PhpAbortReason, PhpExecutionReport, PhpResponseEvent, PhpTrace, RequestCompletion, RequestId,
    RequestOutcome, RequestRoute, RequestTrace, RuntimeError,
};

const MAX_LOG_PATH_BYTES: usize = 4096;

/// Allocates the next nonzero host request identifier.
pub(crate) fn next_request_id(counter: &AtomicU64) -> Result<RequestId, RuntimeError> {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
            current.checked_add(1)
        })
        .map(|current| {
            RequestId::new(current + 1).expect("checked increment returns a nonzero request id")
        })
        .map_err(|_| RuntimeError::RequestIdExhausted)
}

fn abort_reason_name(reason: PhpAbortReason) -> &'static str {
    match reason {
        PhpAbortReason::ClientClosed => "client_closed",
        PhpAbortReason::SinkFailure => "sink_failure",
        PhpAbortReason::HostAbort => "host_abort",
        PhpAbortReason::DeadlineExceeded => "deadline_exceeded",
    }
}

struct AccessState {
    request_id: RequestId,
    method: String,
    path: String,
    started: Instant,
    route: Mutex<RequestRoute>,
    status: AtomicU16,
    response_bytes: AtomicU64,
    body_terminal: AtomicBool,
    client_closed: AtomicBool,
    php_terminal: AtomicBool,
    dispatch_terminal: AtomicBool,
    response_finalized: AtomicBool,
    abandoned: AtomicBool,
    php: Mutex<Option<PhpExecutionReport>>,
    /// The request's call tree, when the worker recorded one. Held beside the
    /// PHP fields so it is emitted with the same correlation id as the access
    /// event rather than through a channel of its own.
    trace: Mutex<Option<PhpTrace>>,
    failure: Mutex<Option<RequestOutcome>>,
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
            route: Mutex::new(RequestRoute::RequestError),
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

    pub(crate) fn set_route(&self, route: RequestRoute) {
        *lock(&self.0.route) = route;
        self.0
            .php_terminal
            .store(!route.needs_php(), Ordering::Release);
    }

    pub(crate) fn set_status(&self, status: u16) {
        self.0.status.store(status, Ordering::Release);
    }

    pub(crate) fn mark_rejected(&self) {
        self.record_failure(RequestOutcome::Rejected);
    }

    pub(crate) fn mark_server_error(&self) {
        self.record_failure(RequestOutcome::ServerError);
    }

    pub(crate) fn mark_runtime_error(&self, error: &RuntimeError) {
        let failure = match error {
            RuntimeError::RequestTimeout => RequestOutcome::Timeout,
            RuntimeError::RequestCancelled => RequestOutcome::Cancelled,
            RuntimeError::ResponseProjection(_) | RuntimeError::RequestFrame(_) => {
                RequestOutcome::ProjectionError
            }
            RuntimeError::ResponseBufferExhausted => RequestOutcome::ResponseBufferExhausted,
            RuntimeError::Cleanup { .. }
            | RuntimeError::StartupCleanup { .. }
            | RuntimeError::StopFailures(_)
            | RuntimeError::SpawnCleanup(_) => RequestOutcome::CleanupError,
            RuntimeError::Admission(_) | RuntimeError::NoIdleWorker => RequestOutcome::Rejected,
            _ => RequestOutcome::WorkerError,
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
                    PhpAbortReason::ClientClosed => RequestOutcome::ClientClosed,
                    PhpAbortReason::SinkFailure => RequestOutcome::SinkFailure,
                    PhpAbortReason::DeadlineExceeded => RequestOutcome::Timeout,
                    PhpAbortReason::HostAbort => RequestOutcome::Cancelled,
                });
            }
            PhpResponseEvent::RequestDone { report, .. } => {
                if report.timed_out {
                    self.record_failure(RequestOutcome::Timeout);
                } else if report.abort_reason == Some(PhpAbortReason::SinkFailure) {
                    self.record_failure(RequestOutcome::SinkFailure);
                } else if report.client_closed {
                    self.record_failure(RequestOutcome::ClientClosed);
                } else if report.aborted {
                    self.record_failure(RequestOutcome::Cancelled);
                }
                *lock(&self.0.php) = Some(report.clone());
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
        self.record_failure(RequestOutcome::Cancelled);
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
        self.record_failure(RequestOutcome::ClientClosed);
        self.0.body_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn mark_body_error(&self) {
        self.record_failure(RequestOutcome::WorkerError);
        self.0.body_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    fn record_failure(&self, failure: RequestOutcome) {
        let mut current = lock(&self.0.failure);
        if current.is_none_or(|existing| failure.rank() > existing.rank()) {
            *current = Some(failure);
        }
    }

    fn completion(&self) -> RequestCompletion {
        let php = lock(&self.0.php).clone();
        let client_closed = self.0.client_closed.load(Ordering::Acquire)
            || php.as_ref().is_some_and(|report| report.client_closed);

        RequestCompletion {
            request_id: self.0.request_id,
            method: self.0.method.clone(),
            path: self.0.path.clone(),
            route: *lock(&self.0.route),
            status_code: match self.0.status.load(Ordering::Acquire) {
                0 => 500,
                status => status,
            },
            duration_ns: u64::try_from(self.0.started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            response_bytes: self.0.response_bytes.load(Ordering::Relaxed),
            client_closed,
            outcome: (*lock(&self.0.failure)).unwrap_or(RequestOutcome::Completed),
            php,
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

        let completion = self.completion();

        // Emitted before the access event so a reader sees the tree and then the
        // line that summarises the request it belongs to. Same subscriber, same
        // `--log-format` profiles, same correlation id — a trace is not a
        // separate output channel.
        if let Some(trace) = lock(&self.0.trace).take() {
            emit_trace(&RequestTrace::new(self.0.request_id, trace));
        }

        emit_completion(&completion);
    }
}

fn emit_trace(request: &RequestTrace) {
    let trace = &request.trace;
    let rendered = render_trace(trace);
    tracing::event!(
        target: "ripht::trace",
        Level::INFO,
        schema = "ripht.trace",
        schema_version = 1_u32,
        event = "request.trace",
        request_id = request.request_id.get(),
        nodes = trace.nodes.len(),
        distinct = trace.names.len(),
        dropped = trace.dropped,
        truncated = trace.dropped > 0,
        tree = %rendered,
    );
}

fn emit_completion(completion: &RequestCompletion) {
    let duration_us = completion.duration_ns / 1_000;
    match &completion.php {
        Some(php) => tracing::event!(
            target: "ripht::access",
            Level::INFO,
            schema = "ripht.access",
            schema_version = 1_u32,
            event = "request.complete",
            request_id = completion.request_id.get(),
            method = %completion.method,
            path = %completion.path,
            route_kind = completion.route.as_str(),
            status = completion.status_code,
            duration_us,
            response_bytes = completion.response_bytes,
            outcome = completion.outcome.as_str(),
            php_success = php.php_success,
            php_exit_status = php.exit_status,
            php_finalized_early = php.finalized_early,
            php_aborted = php.aborted,
            php_client_closed = completion.client_closed,
            php_timed_out = php.timed_out,
            php_post_finish_us = php.post_finish_duration_ns.map(|value| value / 1_000),
            php_abort_reason = php.abort_reason.map(abort_reason_name),
            php_message_count = php.messages.len(),
        ),
        None => tracing::event!(
            target: "ripht::access",
            Level::INFO,
            schema = "ripht.access",
            schema_version = 1_u32,
            event = "request.complete",
            request_id = completion.request_id.get(),
            method = %completion.method,
            path = %completion.path,
            route_kind = completion.route.as_str(),
            status = completion.status_code,
            duration_us,
            response_bytes = completion.response_bytes,
            outcome = completion.outcome.as_str(),
        ),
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
fn render_trace(trace: &PhpTrace) -> String {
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
    use std::fmt;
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

    fn request_id(value: u64) -> RequestId {
        RequestId::new(value).expect("nonzero request id")
    }

    #[test]
    fn request_ids_are_nonzero_and_fail_closed_on_overflow() {
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(next_request_id(&counter).expect("last id").get(), u64::MAX);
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
        let observer = AccessObserver::new(request_id(11), "GET", "/buffered");

        observer.mark_runtime_error(&RuntimeError::ResponseBufferExhausted);

        assert!(matches!(
            *lock(&observer.0.failure),
            Some(RequestOutcome::ResponseBufferExhausted)
        ));
        assert_eq!(
            RequestOutcome::ResponseBufferExhausted.rank(),
            RequestOutcome::ServerError.rank()
        );
    }

    #[test]
    fn static_completion_emits_one_allowlisted_event() {
        let observer = AccessObserver::new(request_id(7), "GET", "/asset?token=secret");
        observer.set_route(RequestRoute::Static);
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
        let observer = AccessObserver::new(request_id(9), "GET", "/asset");
        observer.set_route(RequestRoute::Static);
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
        let observer = AccessObserver::new(request_id(10), "GET", "/stream");
        observer.set_route(RequestRoute::FrontController);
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

    #[test]
    fn php_client_close_is_normalized_into_the_request_completion() {
        let observer = AccessObserver::new(request_id(12), "GET", "/stream");
        observer.set_route(RequestRoute::FrontController);
        observer.observe_php_event(&PhpResponseEvent::RequestDone {
            report: PhpExecutionReport {
                status_code: 499,
                exit_status: 0,
                php_success: false,
                finalized_early: false,
                aborted: true,
                client_closed: true,
                timed_out: false,
                post_finish_duration_ns: None,
                abort_reason: Some(PhpAbortReason::ClientClosed),
                messages: Vec::new(),
            },
            shutdown: None,
        });

        let completion = observer.completion();

        assert!(completion.client_closed);
        assert_eq!(completion.outcome, RequestOutcome::ClientClosed);
        assert!(completion.php.expect("PHP report").client_closed);
    }

    #[tokio::test]
    async fn consuming_an_end_stream_body_is_complete() {
        let observer = AccessObserver::new(request_id(11), "HEAD", "/asset");
        observer.set_route(RequestRoute::Static);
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
        let observer = AccessObserver::new(request_id(8), "GET", "/");
        observer.set_route(RequestRoute::FrontController);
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
