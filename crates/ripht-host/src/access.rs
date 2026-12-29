//! Per-request access tracking for the HTTP host.
//!
//! Collects bounded, log-safe request metadata (method, sanitized path, route,
//! status code, duration, bytes sent, and optional PHP execution report and
//! call trace). Emits one [`RequestTrace`] (when tracing ran) followed by one
//! [`RequestCompletion`] only after the HTTP body finishes, PHP cleanup
//! completes, and supervisor dispatch cleanup finishes.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use crate::host::PendingRecord;
use crate::{
    FactPublisher, HostFact, PhpAbortReason, PhpExecutionReport, PhpMessageLevel, PhpResponseEvent,
    PhpTrace, RequestCompletion, RequestId, RequestOutcome, RequestRoute, RequestTrace,
    RuntimeError,
};
use axum::body::Body;
use axum::http::StatusCode;
use axum::http::request::Parts;
use http_body::{Body as HttpBody, Frame, SizeHint};
use ripht_php_protocol::WorkerResponseFrame;

const MAX_LOG_PATH_BYTES: usize = 4096;
/// The status nginx logs for a client that left before its response. No client
/// ever receives it.
const CLIENT_CLOSED_REQUEST: u16 = 499;

/// Allocates the next nonzero host request identifier.
pub(crate) fn next_request_id(counter: &AtomicU64) -> Result<RequestId, RuntimeError> {
    counter
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
            current.checked_add(1)
        })
        .map(|current| {
            RequestId::new(current + 1).expect("checked increment returns a nonzero request id")
        })
        .map_err(|_| RuntimeError::RequestIdExhausted)
}

/// Whether the server ended a client connection while requests were open on it.
#[derive(Clone, Default)]
pub(crate) struct ClosedByServer(Arc<AtomicBool>);

impl ClosedByServer {
    pub(crate) fn set(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn is_set(&self) -> bool {
        self.0.load(Ordering::Acquire)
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
    /// Whether the body broke off, which counts as the failure when nothing says
    /// why.
    body_failed: AtomicBool,
    client_closed: AtomicBool,
    closed_by_server: ClosedByServer,
    /// Whether the server ended the script, which PHP reports as a client that left.
    script_ended: AtomicBool,
    php_terminal: AtomicBool,
    dispatch_terminal: AtomicBool,
    response_finalized: AtomicBool,
    php: Mutex<Option<PhpExecutionReport>>,
    adapter_reports_messages: AtomicBool,
    /// The request's call tree, when the worker recorded one. Held beside the
    /// PHP fields so it is emitted with the same correlation id as the access
    /// event rather than through a channel of its own.
    trace: Mutex<Option<PhpTrace>>,
    failure: Mutex<Option<RequestOutcome>>,
    facts: FactPublisher,
    emitted: AtomicBool,
    _record: PendingRecord,
}

impl AccessState {
    fn record_failure(&self, failure: RequestOutcome) {
        let failure = match failure {
            RequestOutcome::ClientClosed if self.closed_by_server.is_set() => {
                RequestOutcome::Canceled
            }
            RequestOutcome::ClientClosed => {
                self.client_closed.store(true, Ordering::Release);

                failure
            }
            _ => failure,
        };
        let mut current = lock(&self.failure);
        if current.is_none_or(|existing| failure.rank() > existing.rank()) {
            *current = Some(failure);
        }
    }

    fn completion(&self) -> RequestCompletion {
        let route = *lock(&self.route);
        let unexplained = match self.body_failed.load(Ordering::Acquire) {
            false => RequestOutcome::Completed,
            true if route.needs_php() => RequestOutcome::WorkerError,
            true => RequestOutcome::ServerError,
        };

        RequestCompletion {
            request_id: self.request_id,
            method: self.method.clone(),
            path: self.path.clone(),
            route,
            status_code: self.status.load(Ordering::Acquire),
            duration_ns: u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            response_bytes: self.response_bytes.load(Ordering::Relaxed),
            client_closed: self.client_closed.load(Ordering::Acquire),
            outcome: (*lock(&self.failure)).unwrap_or(unexplained),
            php: lock(&self.php).clone(),
        }
    }

    /// Publishes the request's facts, the first time only.
    fn emit(&self) {
        if self.emitted.swap(true, Ordering::AcqRel) {
            return;
        }

        let completion = self.completion();

        if let Some(report) = &completion.php
            && !self.adapter_reports_messages.load(Ordering::Acquire)
        {
            self.log_messages(report);
        }

        // Published before completion so one subscriber can correlate and
        // render the tree without a second request-observation path.
        if let Some(trace) = lock(&self.trace).take() {
            let _outcome = self
                .facts
                .publish(HostFact::RequestTraced(RequestTrace::new(
                    self.request_id,
                    trace,
                )));
        }

        let _outcome = self.facts.publish(HostFact::RequestCompleted(completion));
    }

    /// Logs what PHP reported while it ran the request, one event a message.
    fn log_messages(&self, report: &PhpExecutionReport) {
        for message in &report.messages {
            macro_rules! log {
                ($level:ident) => {
                    tracing::event!(
                        target: "ripht::php",
                        tracing::Level::$level,
                        event = "php.message",
                        request_id = self.request_id.get(),
                        path = self.path,
                        "{}",
                        safe_message(&message.message)
                    )
                };
            }

            match message.level {
                PhpMessageLevel::Emergency
                | PhpMessageLevel::Alert
                | PhpMessageLevel::Critical
                | PhpMessageLevel::Error => log!(ERROR),
                PhpMessageLevel::Warning => log!(WARN),
                PhpMessageLevel::Notice | PhpMessageLevel::Info => log!(INFO),
                PhpMessageLevel::Debug => log!(DEBUG),
            }
        }

        if report.messages_left_out > 0 {
            tracing::warn!(
                target: "ripht::php",
                event = "php.messages_left_out",
                request_id = self.request_id.get(),
                path = self.path,
                left_out = report.messages_left_out,
                "{} messages between the first and last were left out",
                report.messages_left_out
            );
        }
    }
}

/// Records a request that never reached its end. One without a response lost its
/// client while it waited, unless the server closed the connection.
impl Drop for AccessState {
    fn drop(&mut self) {
        if *self.emitted.get_mut() {
            return;
        }
        if *self.response_finalized.get_mut() {
            self.record_failure(RequestOutcome::Canceled);
        } else {
            *self.status.get_mut() = if self.closed_by_server.is_set() {
                StatusCode::SERVICE_UNAVAILABLE.as_u16()
            } else {
                CLIENT_CLOSED_REQUEST
            };
            self.record_failure(RequestOutcome::ClientClosed);
        }
        self.emit();
    }
}

/// Cloneable handle carried by HTTP and worker completion paths.
#[derive(Clone)]
pub(crate) struct AccessObserver(Arc<AccessState>);

impl AccessObserver {
    pub(crate) fn new(
        request_id: RequestId,
        request: &Parts,
        facts: FactPublisher,
        record: PendingRecord,
    ) -> Self {
        Self(Arc::new(AccessState {
            request_id,
            method: request.method.to_string(),
            path: safe_path(request.uri.path()),
            started: Instant::now(),
            route: Mutex::new(RequestRoute::RequestError),
            status: AtomicU16::new(0),
            response_bytes: AtomicU64::new(0),
            body_terminal: AtomicBool::new(false),
            body_failed: AtomicBool::new(false),
            client_closed: AtomicBool::new(false),
            closed_by_server: request.extensions.get().cloned().unwrap_or_default(),
            script_ended: AtomicBool::new(false),
            php_terminal: AtomicBool::new(true),
            dispatch_terminal: AtomicBool::new(false),
            response_finalized: AtomicBool::new(false),
            php: Mutex::new(None),
            adapter_reports_messages: AtomicBool::new(false),
            trace: Mutex::new(None),
            failure: Mutex::new(None),
            facts,
            emitted: AtomicBool::new(false),
            _record: record,
        }))
    }

    pub(crate) fn request_id(&self) -> RequestId {
        self.0.request_id
    }

    /// The request's adapter reports PHP's messages, so the log does not.
    pub(crate) fn leave_messages_to_adapter(&self) {
        self.0
            .adapter_reports_messages
            .store(true, Ordering::Release);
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
            RuntimeError::RequestCanceled => RequestOutcome::Canceled,
            RuntimeError::ResponseProjection(_) | RuntimeError::RequestFrame(_) => {
                RequestOutcome::ProjectionError
            }
            RuntimeError::ResponseBufferExhausted => RequestOutcome::ResponseBufferExhausted,
            RuntimeError::Cleanup { .. }
            | RuntimeError::StopFailures(_)
            | RuntimeError::SpawnCleanup(_) => RequestOutcome::CleanupError,
            RuntimeError::Admission(_) | RuntimeError::RequestPayloadTooLarge { .. } => {
                RequestOutcome::Rejected
            }
            _ => RequestOutcome::WorkerError,
        };
        self.record_failure(failure);
    }

    /// Records what a worker's `frame` says about its request.
    ///
    /// The worker's side calls it, since nobody receives the frames of a client
    /// that left.
    pub(crate) fn observe_frame(&self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        if !matches!(frame, WorkerResponseFrame::Body { .. }) {
            let event =
                PhpResponseEvent::from_frame(frame).map_err(RuntimeError::from_wire_protocol)?;
            self.observe_php_event(&event);
        }

        Ok(())
    }

    fn observe_php_event(&self, event: &PhpResponseEvent) {
        match event {
            PhpResponseEvent::Head { status, .. } => self.set_status(*status),
            PhpResponseEvent::Trace { trace } => {
                *lock(&self.0.trace) = Some(trace.clone());
            }
            PhpResponseEvent::ResponseAbort { reason } => match reason {
                PhpAbortReason::ClientClosed => self.record_php_client_closed(),
                PhpAbortReason::SinkFailure => self.record_failure(RequestOutcome::SinkFailure),
                PhpAbortReason::DeadlineExceeded => self.record_failure(RequestOutcome::Timeout),
                PhpAbortReason::HostAbort => self.record_failure(RequestOutcome::Canceled),
            },
            PhpResponseEvent::RequestDone { report, .. } => {
                if report.client_closed {
                    self.record_php_client_closed();
                }
                if report.timed_out {
                    self.record_failure(RequestOutcome::Timeout);
                } else if report.abort_reason == Some(PhpAbortReason::SinkFailure) {
                    self.record_failure(RequestOutcome::SinkFailure);
                } else if report.aborted && !report.client_closed {
                    self.record_failure(RequestOutcome::Canceled);
                }
                *lock(&self.0.php) = Some(report.clone());
            }
            PhpResponseEvent::Body { .. }
            | PhpResponseEvent::Flush
            | PhpResponseEvent::ResponseEnd
            | PhpResponseEvent::RouterDeclined => {}
        }
    }

    fn record_php_client_closed(&self) {
        if !self.0.script_ended.load(Ordering::Acquire) {
            self.record_failure(RequestOutcome::ClientClosed);
        }
    }

    /// The server ends the script itself, by telling PHP that the client left.
    pub(crate) fn mark_script_ended(&self) {
        self.0.script_ended.store(true, Ordering::Release);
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

    /// No worker runs this PHP request, or none does any more.
    pub(crate) fn mark_not_running(&self) {
        self.mark_php_terminal();
        self.mark_dispatch_terminal(None);
    }

    pub(crate) fn mark_response_finalized(&self) {
        self.0.response_finalized.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn add_response_bytes(&self, bytes: usize) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        let _ = self
            .0
            .response_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(current.saturating_add(bytes))
            });
    }

    pub(crate) fn mark_body_complete(&self) {
        self.0.body_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn mark_body_dropped(&self) {
        self.record_failure(RequestOutcome::ClientClosed);
        self.0.body_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn mark_body_error(&self) {
        self.0.body_failed.store(true, Ordering::Release);
        self.0.body_terminal.store(true, Ordering::Release);
        self.try_emit();
    }

    pub(crate) fn record_failure(&self, failure: RequestOutcome) {
        self.0.record_failure(failure);
    }

    fn try_emit(&self) {
        if self.0.body_terminal.load(Ordering::Acquire)
            && self.0.php_terminal.load(Ordering::Acquire)
            && self.0.dispatch_terminal.load(Ordering::Acquire)
            && self.0.response_finalized.load(Ordering::Acquire)
        {
            self.0.emit();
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

    pub(crate) fn observer(&self) -> Option<&AccessObserver> {
        self.0.as_ref()
    }

    pub(crate) fn into_observer(mut self) -> Option<AccessObserver> {
        self.0.take()
    }
}

impl Drop for ObserverLease {
    fn drop(&mut self) {
        if let Some(observer) = self.0.take() {
            observer.mark_dispatch_terminal(Some(&RuntimeError::RequestCanceled));
        }
    }
}

/// Wraps one Axum response body and records bytes plus terminal delivery.
pub(crate) struct ObservedBody {
    inner: Body,
    observer: AccessObserver,
    /// Bytes of the declared `Content-Length` not sent yet. Hyper stops reading
    /// a body at that length, before the body itself reports its end.
    unsent: Option<u64>,
    terminal: bool,
}

impl ObservedBody {
    pub(crate) fn new(inner: Body, length: Option<u64>, observer: AccessObserver) -> Self {
        Self {
            inner,
            observer,
            unsent: length,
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
                    if let Some(unsent) = &mut self.unsent {
                        *unsent = unsent.saturating_sub(data.len() as u64);
                    }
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
                // A file that got shorter ends before its declared length.
                if self.unsent.is_some_and(|unsent| unsent > 0) {
                    self.observer.mark_body_error();
                } else {
                    self.observer.mark_body_complete();
                }
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.unsent == Some(0) || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for ObservedBody {
    fn drop(&mut self) {
        if !self.terminal {
            if self.is_end_stream() {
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

/// `message` without the control characters a terminal acts on. Its lines and
/// tabs stay.
fn safe_message(message: &str) -> String {
    message.replace("\r\n", "\n").replace(
        |c: char| c.is_control() && c != '\n' && c != '\t',
        "\u{fffd}",
    )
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

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::atomic::AtomicU64;

    use axum::http::Request;
    use http_body_util::BodyExt;
    use ripht_php_protocol::WorkerExecutionReport;
    use tracing_subscriber::layer::SubscriberExt;

    use crate::host::{Drain, MaintenanceWake};
    use crate::logged_events::LoggedEvents;
    use crate::{
        FactReceiveError, FactSubscriber, PhpExecutionMessage, PhpTraceNode, fact_channel,
    };

    use super::*;

    fn observer(
        request_id: RequestId,
        method: &str,
        path: &str,
    ) -> (AccessObserver, FactSubscriber) {
        observer_on(ClosedByServer::default(), request_id, method, path)
    }

    fn observer_on(
        connection: ClosedByServer,
        request_id: RequestId,
        method: &str,
        path: &str,
    ) -> (AccessObserver, FactSubscriber) {
        let drain = Drain::new(MaintenanceWake::channel().0);
        let (request, ()) = Request::builder()
            .method(method)
            .uri(path)
            .extension(connection)
            .body(())
            .expect("request")
            .into_parts();
        let (publisher, subscriber) =
            fact_channel(NonZeroUsize::new(16).expect("test capacity")).expect("test fact channel");
        (
            AccessObserver::new(request_id, &request, publisher, drain.expect_record()),
            subscriber,
        )
    }

    fn capture_completion(
        observer: &AccessObserver,
        subscriber: &mut FactSubscriber,
    ) -> RequestCompletion {
        observer.mark_response_finalized();
        observer.mark_dispatch_terminal(None);
        observer.mark_body_complete();
        match subscriber.try_receive().expect("completion fact") {
            HostFact::RequestCompleted(completion) => completion,
            fact => panic!("unexpected fact: {fact:?}"),
        }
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
        let (observer, _subscriber) = observer(request_id(11), "GET", "/buffered");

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
    fn a_request_too_large_for_a_worker_is_rejected() {
        let (observer, _subscriber) = observer(request_id(15), "POST", "/upload");

        observer.mark_runtime_error(&RuntimeError::RequestPayloadTooLarge {
            length: 2,
            limit: 1,
        });

        assert_eq!(*lock(&observer.0.failure), Some(RequestOutcome::Rejected));
    }

    #[test]
    fn static_completion_publishes_one_normalized_fact() {
        let (observer, mut subscriber) = observer(request_id(7), "GET", "/asset?token=secret");
        observer.set_route(RequestRoute::Static);
        observer.set_status(200);
        observer.add_response_bytes(12);
        let completion = capture_completion(&observer, &mut subscriber);

        assert_eq!(completion.request_id.get(), 7);
        assert_eq!(completion.path, "/asset");
        assert_eq!(completion.response_bytes, 12);
        assert!(completion.php.is_none());
        assert_eq!(subscriber.try_receive(), Err(FactReceiveError::Empty));
    }

    #[test]
    fn response_completion_waits_for_dispatch_cleanup() {
        let (observer, mut subscriber) = observer(request_id(9), "GET", "/asset");
        observer.set_route(RequestRoute::Static);
        observer.set_status(200);
        observer.mark_response_finalized();
        observer.mark_body_complete();
        assert_eq!(subscriber.try_receive(), Err(FactReceiveError::Empty));
        observer.mark_dispatch_terminal(None);
        assert!(matches!(
            subscriber.try_receive(),
            Ok(HostFact::RequestCompleted(_))
        ));
    }

    #[test]
    fn a_request_dropped_before_its_answer_is_recorded_once() {
        let (observer, mut subscriber) = observer(request_id(14), "GET", "/page");
        observer.set_route(RequestRoute::FrontController);
        observer.observe_php_event(&PhpResponseEvent::Head {
            status: 200,
            headers: Vec::new(),
        });
        let clone = observer.clone();
        drop(observer);
        assert_eq!(subscriber.try_receive(), Err(FactReceiveError::Empty));
        drop(clone);

        assert!(matches!(
            subscriber.try_receive(),
            Ok(HostFact::RequestCompleted(completion))
                if (completion.status_code, completion.client_closed, completion.outcome)
                    == (499, true, RequestOutcome::ClientClosed)
        ));
        assert_eq!(subscriber.try_receive(), Err(FactReceiveError::Closed));
    }

    #[test]
    fn the_server_closing_a_connection_is_not_the_client_leaving() {
        let ends = [
            // Before the response, while it is sent, and after the client left.
            (false, false, (503, false, RequestOutcome::Canceled)),
            (true, false, (200, false, RequestOutcome::Canceled)),
            (true, true, (200, true, RequestOutcome::ClientClosed)),
        ];

        for (responded, client_left_first, expected) in ends {
            let connection = ClosedByServer::default();
            let (observer, mut subscriber) =
                observer_on(connection.clone(), request_id(17), "GET", "/page");

            observer.set_route(RequestRoute::FrontController);
            observer.set_status(200);
            if responded {
                observer.mark_response_finalized();
            }
            if client_left_first {
                observer.mark_body_dropped();
            }
            connection.set();
            if responded {
                observer.mark_body_dropped();
            }
            observer.observe_php_event(&PhpResponseEvent::RequestDone {
                report: PhpExecutionReport {
                    status_code: 200,
                    exit_status: 0,
                    succeeded: false,
                    finalized_early: false,
                    aborted: true,
                    client_closed: true,
                    timed_out: false,
                    post_finish_duration_ns: None,
                    abort_reason: Some(PhpAbortReason::ClientClosed),
                    messages: Vec::new(),
                    messages_left_out: 0,
                },
            });
            drop(observer);

            let Ok(HostFact::RequestCompleted(completion)) = subscriber.try_receive() else {
                panic!("no completion");
            };

            assert_eq!(
                (
                    completion.status_code,
                    completion.client_closed,
                    completion.outcome
                ),
                expected
            );
        }
    }

    #[test]
    fn a_client_may_still_leave_once_the_server_ended_the_script() {
        let (observer, _facts) = observer(request_id(20), "GET", "/stream");

        observer.mark_rejected();
        observer.mark_script_ended();
        observer.observe_php_event(&PhpResponseEvent::ResponseAbort {
            reason: PhpAbortReason::ClientClosed,
        });
        assert_eq!(observer.0.completion().outcome, RequestOutcome::Rejected);

        observer.mark_body_dropped();
        let completion = observer.0.completion();
        assert_eq!(
            (completion.outcome, completion.client_closed),
            (RequestOutcome::ClientClosed, true)
        );
    }

    #[test]
    fn a_broken_body_counts_when_nothing_says_why() {
        let (unexplained, _facts) = observer(request_id(18), "GET", "/stream");
        let (canceled, _facts) = observer(request_id(19), "GET", "/stream");
        let (file, _facts) = observer(request_id(21), "GET", "/asset");

        unexplained.set_route(RequestRoute::FrontController);
        unexplained.mark_body_error();
        file.set_route(RequestRoute::Static);
        file.mark_body_error();
        canceled.mark_body_error();
        canceled.mark_dispatch_terminal(Some(&RuntimeError::RequestCanceled));

        assert_eq!(
            unexplained.0.completion().outcome,
            RequestOutcome::WorkerError
        );
        assert_eq!(file.0.completion().outcome, RequestOutcome::ServerError);
        assert_eq!(canceled.0.completion().outcome, RequestOutcome::Canceled);
    }

    #[test]
    fn an_answered_request_dropped_before_its_cleanup_is_canceled() {
        let (observer, mut subscriber) = observer(request_id(16), "GET", "/page");
        observer.set_route(RequestRoute::FrontController);
        observer.set_status(200);
        observer.mark_response_finalized();
        observer.mark_body_complete();
        drop(observer);

        assert!(matches!(
            subscriber.try_receive(),
            Ok(HostFact::RequestCompleted(completion))
                if (completion.status_code, completion.client_closed, completion.outcome)
                    == (200, false, RequestOutcome::Canceled)
        ));
    }

    #[test]
    fn sink_failure_remains_distinct_from_client_close() {
        let (observer, mut subscriber) = observer(request_id(10), "GET", "/stream");
        observer.set_route(RequestRoute::FrontController);
        observer.observe_php_event(&PhpResponseEvent::ResponseAbort {
            reason: PhpAbortReason::SinkFailure,
        });
        observer.observe_php_event(&PhpResponseEvent::RequestDone {
            report: PhpExecutionReport {
                status_code: 200,
                exit_status: 0,
                succeeded: false,
                finalized_early: false,
                aborted: true,
                client_closed: false,
                timed_out: false,
                post_finish_duration_ns: None,
                abort_reason: Some(PhpAbortReason::SinkFailure),
                messages: Vec::new(),
                messages_left_out: 0,
            },
        });
        observer.mark_php_terminal();

        let completion = capture_completion(&observer, &mut subscriber);

        assert_eq!(completion.outcome, RequestOutcome::SinkFailure);
    }

    #[test]
    fn php_client_close_is_normalized_into_the_request_completion() {
        let (observer, _subscriber) = observer(request_id(12), "GET", "/stream");
        observer.set_route(RequestRoute::FrontController);
        observer.observe_php_event(&PhpResponseEvent::RequestDone {
            report: PhpExecutionReport {
                status_code: 499,
                exit_status: 0,
                succeeded: false,
                finalized_early: false,
                aborted: true,
                client_closed: true,
                timed_out: false,
                post_finish_duration_ns: None,
                abort_reason: Some(PhpAbortReason::ClientClosed),
                messages: Vec::new(),
                messages_left_out: 0,
            },
        });

        let completion = observer.0.completion();

        assert!(completion.client_closed);
        assert_eq!(completion.outcome, RequestOutcome::ClientClosed);
        assert!(completion.php.expect("PHP report").client_closed);
    }

    #[tokio::test]
    async fn consuming_an_end_stream_body_is_complete() {
        let (observer, mut subscriber) = observer(request_id(11), "HEAD", "/asset");
        observer.set_route(RequestRoute::Static);
        observer.set_status(200);
        observer.mark_response_finalized();
        observer.mark_dispatch_terminal(None);
        let mut body = ObservedBody::new(Body::empty(), None, observer.clone());
        assert!(body.frame().await.is_none());
        drop(body);

        let HostFact::RequestCompleted(completion) =
            subscriber.try_receive().expect("completion fact")
        else {
            panic!("unexpected fact");
        };
        assert_eq!(completion.outcome, RequestOutcome::Completed);
    }

    #[test]
    fn a_completion_keeps_the_report_php_sent() {
        let (observer, mut subscriber) = observer(request_id(8), "GET", "/");
        observer.set_route(RequestRoute::FrontController);
        observer.observe_php_event(&PhpResponseEvent::Head {
            status: 201,
            headers: Vec::new(),
        });
        observer.observe_php_event(&PhpResponseEvent::RequestDone {
            report: PhpExecutionReport {
                status_code: 201,
                exit_status: 0,
                succeeded: true,
                finalized_early: true,
                aborted: false,
                client_closed: false,
                timed_out: false,
                post_finish_duration_ns: Some(2_500),
                abort_reason: None,
                messages: vec![PhpExecutionMessage {
                    level: PhpMessageLevel::Warning,
                    message: "Undefined variable $name".to_string(),
                }],
                messages_left_out: 0,
            },
        });
        observer.mark_php_terminal();
        observer.set_status(201);
        let completion = capture_completion(&observer, &mut subscriber);
        let php = completion.php.expect("PHP completion");

        assert!(php.succeeded);
        assert_eq!(php.post_finish_duration_ns, Some(2_500));
        assert_eq!(php.messages[0].message, "Undefined variable $name");
    }

    #[test]
    fn a_finished_request_logs_each_message_of_php() {
        let levels = [
            (PhpMessageLevel::Emergency, "ERROR"),
            (PhpMessageLevel::Alert, "ERROR"),
            (PhpMessageLevel::Critical, "ERROR"),
            (PhpMessageLevel::Error, "ERROR"),
            (PhpMessageLevel::Warning, "WARN"),
            (PhpMessageLevel::Notice, "INFO"),
            (PhpMessageLevel::Info, "INFO"),
            (PhpMessageLevel::Debug, "DEBUG"),
        ];

        let logged = logged_messages(levels.map(|(level, _)| (level, "no paper")), 7, |_| {});

        let mut expected = levels
            .map(|(_, level)| {
                format!("{level} ripht::php no paper event=php.message request_id=21 path=/print")
            })
            .to_vec();
        expected.push(
            "WARN ripht::php 7 messages between the first and last were left out \
             event=php.messages_left_out request_id=21 path=/print left_out=7"
                .to_string(),
        );
        assert_eq!(logged, expected);
    }

    #[test]
    fn a_logged_message_keeps_its_lines_but_controls_no_terminal() {
        let logged = logged_messages(
            [(
                PhpMessageLevel::Notice,
                "\u{1b}[2J\u{9b}1mone\r\n\ttwo\rthree\u{7}\u{0}",
            )],
            0,
            |_| {},
        );

        assert_eq!(
            logged,
            [
                "INFO ripht::php \u{fffd}[2J\u{fffd}1mone\n\ttwo\u{fffd}three\u{fffd}\u{fffd} \
                 event=php.message request_id=21 path=/print"
            ]
        );
    }

    #[test]
    fn messages_an_adapter_reports_are_not_logged() {
        let logged = logged_messages(
            [(PhpMessageLevel::Error, "no paper")],
            7,
            AccessObserver::leave_messages_to_adapter,
        );

        assert!(logged.is_empty(), "{logged:?}");
    }

    /// What `GET /print?token=secret` logs once PHP sent `messages`.
    fn logged_messages(
        messages: impl IntoIterator<Item = (PhpMessageLevel, &'static str)>,
        messages_left_out: u64,
        prepare: impl FnOnce(&AccessObserver),
    ) -> Vec<String> {
        let logged = LoggedEvents::default();
        let _subscriber =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(logged.clone()));
        let (observer, mut facts) = observer(request_id(21), "GET", "/print?token=secret");
        observer.set_route(RequestRoute::FrontController);
        observer.set_status(200);
        prepare(&observer);
        observer.observe_php_event(&PhpResponseEvent::RequestDone {
            report: PhpExecutionReport {
                messages: messages
                    .into_iter()
                    .map(|(level, message)| PhpExecutionMessage {
                        level,
                        message: message.to_string(),
                    })
                    .collect(),
                messages_left_out,
                ..PhpExecutionReport::from_wire(&WorkerExecutionReport::success(200))
            },
        });
        observer.mark_php_terminal();
        capture_completion(&observer, &mut facts);

        logged.lines()
    }

    #[test]
    fn request_trace_precedes_its_completion_fact() {
        let (observer, mut subscriber) = observer(request_id(13), "GET", "/trace");
        observer.set_route(RequestRoute::FrontController);
        observer.set_status(200);
        observer.observe_php_event(&PhpResponseEvent::Trace {
            trace: PhpTrace::new(
                vec!["App\\run".to_string()],
                vec![PhpTraceNode::new(None, 0, 0, 0, 10)],
                0,
                0,
            ),
        });
        observer.observe_php_event(&PhpResponseEvent::RequestDone {
            report: PhpExecutionReport {
                status_code: 200,
                exit_status: 0,
                succeeded: true,
                finalized_early: false,
                aborted: false,
                client_closed: false,
                timed_out: false,
                post_finish_duration_ns: None,
                abort_reason: None,
                messages: Vec::new(),
                messages_left_out: 0,
            },
        });
        observer.mark_php_terminal();
        observer.mark_response_finalized();
        observer.mark_dispatch_terminal(None);
        observer.mark_body_complete();

        assert!(matches!(
            subscriber.try_receive(),
            Ok(HostFact::RequestTraced(trace)) if trace.request_id.get() == 13
        ));
        assert!(matches!(
            subscriber.try_receive(),
            Ok(HostFact::RequestCompleted(completion)) if completion.request_id.get() == 13
        ));
    }
}
