//! Per-request state passed between Rust and PHP's embed SAPI callbacks.
//!
//! While a PHP script executes, PHP stores a pointer to a boxed
//! [`ServerContext`] in `SG(server_context)`. SAPI callbacks read incoming
//! request metadata from it (`$_SERVER`, `$_GET` query string, `$_COOKIE`
//! header, raw request body for `php://input` and `$_POST`, per-request
//! `getenv()` entries, and INI overrides) and write outgoing response data back
//! to it (HTTP status code, `header()` values, response body chunks, flush
//! notifications, diagnostics, and function traces).

use std::any::Any;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::CString;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::execution::{
    AbortReason, ExecutionContext, ExecutionControl, ExecutionMessage,
    ExecutionReport, ExecutionResult, RequestState, ResponseHeader,
    ResponseSink, SinkResult,
};
use crate::sapi::ServerVarsCString;
use crate::sapi::response::{BufferedResponseSink, ResponseLifecycle};
use crate::sapi::working_directory::WorkingDirectory;

/// Bytes a buffered response reserves up front, and has free after it grows.
const OUTPUT_BUFFER_CAPACITY: usize = 64 * 1024;
const OUTPUT_BUFFER_GROWTH: usize = 4;

/// What a request hands PHP as C strings, converted before the request
/// starts.
pub(crate) struct RequestCStrings {
    /// The file PHP reads the script's facts from.
    pub path_translated: CString,
    /// Prepared `$_SERVER` entries and `SG(request_info)` C strings.
    pub vars: ServerVarsCString,
    /// Per-request environment `(name, value)` pairs served to PHP's `getenv()`.
    pub env_vars: Vec<(CString, CString)>,
    /// Per-request INI `(directive, value)` overrides applied before execution.
    pub ini_overrides: Vec<(CString, CString)>,
}

type FlushCallback = Box<dyn FnMut()>;

/// Why delivery stopped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RefusalCause {
    /// The sink returned [`SinkResult::Closed`] or the host marked the
    /// request's control closed.
    ClientClosed,
    /// The sink returned [`SinkResult::Abort`].
    SinkFailed,
}

/// How PHP reacts to a refused write or flush; the values
/// `ripht_sapi_take_delivery_refusal` returns to `csrc/ripht_bailout.c`.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum DeliveryRefusal {
    /// A CLI request's output was refused, for any cause: php-cli's failed
    /// stdout write.
    Cli = 1,
    /// A web request's client closed before its response finished: php-fpm's
    /// failed write to the web server.
    ClientClosed = 2,
}

enum ResponseTarget {
    Buffered(BufferedResponseSink),
    Host(Box<dyn ResponseSink>),
}

impl ResponseTarget {
    fn buffered(capacity: usize) -> Self {
        Self::Buffered(BufferedResponseSink::with_capacity(capacity))
    }

    fn host(sink: Box<dyn ResponseSink>) -> Self {
        Self::Host(sink)
    }

    /// Makes room in a buffered response for `additional` more bytes.
    fn make_room(&mut self, additional: usize) {
        let Self::Buffered(sink) = self else {
            return;
        };
        let required = sink.len() + additional;

        if required > sink.capacity() {
            let grown = sink
                .capacity()
                .saturating_mul(OUTPUT_BUFFER_GROWTH)
                .max(required + OUTPUT_BUFFER_CAPACITY);

            sink.reserve(grown - sink.len());
        }
    }

    fn take_output(&mut self) -> Vec<u8> {
        match self {
            Self::Buffered(sink) => sink.take_output(),
            Self::Host(_) => Vec::new(),
        }
    }
}

impl ResponseSink for ResponseTarget {
    fn send_headers(
        &mut self,
        status: u16,
        headers: &[ResponseHeader],
    ) -> SinkResult {
        match self {
            Self::Buffered(sink) => sink.send_headers(status, headers),
            Self::Host(sink) => sink.send_headers(status, headers),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        match self {
            Self::Buffered(sink) => sink.write(bytes),
            Self::Host(sink) => sink.write(bytes),
        }
    }

    fn flush(&mut self) -> SinkResult {
        match self {
            Self::Buffered(sink) => sink.flush(),
            Self::Host(sink) => sink.flush(),
        }
    }

    fn finish(&mut self) -> SinkResult {
        match self {
            Self::Buffered(sink) => sink.finish(),
            Self::Host(sink) => sink.finish(),
        }
    }

    fn decline(&mut self) {
        match self {
            Self::Buffered(sink) => sink.decline(),
            Self::Host(sink) => sink.decline(),
        }
    }

    fn abort(&mut self, reason: AbortReason) {
        match self {
            Self::Buffered(sink) => sink.abort(reason),
            Self::Host(sink) => sink.abort(reason),
        }
    }
}

/// The host code that receives a response.
struct Receiver {
    sink: ResponseTarget,
    /// Runs whenever PHP flushes output, as `flush()` does.
    flush_callback: Option<FlushCallback>,
}

/// One step of delivering a response, in the order PHP takes them.
enum DeliveryStep<'a> {
    Headers,
    Body(Cow<'a, [u8]>),
    Flush,
    /// A router declined the request, and no script follows it.
    Decline,
    Finish {
        early: bool,
    },
}

impl DeliveryStep<'_> {
    fn into_owned(self) -> DeliveryStep<'static> {
        match self {
            Self::Headers => DeliveryStep::Headers,
            Self::Body(bytes) => {
                DeliveryStep::Body(Cow::Owned(bytes.into_owned()))
            }
            Self::Flush => DeliveryStep::Flush,
            Self::Decline => DeliveryStep::Decline,
            Self::Finish { early } => DeliveryStep::Finish { early },
        }
    }

    /// The name a panic in this step is recorded under.
    fn site(&self) -> &'static str {
        match self {
            Self::Headers => "ripht_sapi_send_headers",
            Self::Body(_) => "ripht_sapi_ub_write",
            Self::Flush => "ripht_sapi_flush",
            Self::Decline => "decline_response",
            Self::Finish { .. } => "finish_current_request",
        }
    }
}

/// Per-request state stored in PHP's `SG(server_context)` during script
/// execution.
///
/// PHP's embed SAPI callbacks read incoming request data from this struct
/// (`$_SERVER`, `$_GET`, `$_COOKIE`, raw request body for `php://input` and
/// `$_POST`, per-request environment variables, and INI overrides) and write
/// outgoing response data back (HTTP status, `header()` values, echoed output,
/// flushes, log messages, and optional function traces).
///
/// # Interior mutability
///
/// One callback can start inside another: a sink that changes a setting makes
/// PHP warn, the script's error handler echoes, and that write arrives while
/// the sink's own call still runs. So while a request runs only shared
/// references to its context exist, and what callbacks change is in a [`Cell`]
/// or [`RefCell`]. Host code runs while `receiver` is borrowed: a step that
/// arrives then waits in `waiting`, and runs once the call in progress ends.
pub struct ServerContext {
    /// The file PHP reads the script's facts from (`getlastmod()`,
    /// `getmyinode()`, `get_current_user()`), for
    /// `SG(request_info).path_translated`.
    pub path_translated: CString,
    /// The directory the process was in when a web request began. `None` for a
    /// CLI request, or when the process could not enter that directory again.
    working_directory: Option<WorkingDirectory>,
    status_code: Cell<u16>,
    response: ResponseLifecycle,
    receiver: RefCell<Receiver>,
    waiting: RefCell<VecDeque<DeliveryStep<'static>>>,
    control: Arc<ExecutionControl>,
    /// Host values natives read for this request. Taken and dropped by request
    /// teardown, so they never outlive the request even if the context does.
    request_state: RequestState,
    post_finish_started_at: Cell<Option<Instant>>,
    /// Raw request body bytes served incrementally to PHP via `read_post`
    /// (backing `php://input`, `$_POST`, and multipart `$_FILES` parsing).
    pub post_data: Vec<u8>,
    post_position: Cell<usize>,
    /// PHP errors, warnings, notices, and `error_log()` messages captured
    /// during this request.
    pub messages: RefCell<Vec<ExecutionMessage>>,
    messages_left_out: Cell<u64>,
    /// Whether the host receives the response while PHP runs. Such a request
    /// holds a limited number of messages.
    streamed: bool,
    /// The request's call tree, drained at teardown when the tracer is
    /// registered. Held here so all three result-construction sites read one
    /// field rather than each reaching for the engine.
    pub trace: Option<crate::execution::FunctionTrace>,
    /// Prepared `$_SERVER` entries and C-string request metadata
    /// (`REQUEST_METHOD`, `QUERY_STRING`, `CONTENT_TYPE`, `HTTP_COOKIE`, and
    /// CLI `$argv`).
    pub vars: Option<ServerVarsCString>,
    /// Per-request environment `(name, value)` pairs returned to PHP's
    /// `getenv()` callback.
    pub env_vars: Vec<(CString, CString)>,
    /// Per-request INI `(directive, value)` overrides applied before the PHP
    /// script starts.
    pub ini_overrides: Vec<(CString, CString)>,
    /// HTTP response headers collected from PHP's `header()` calls before
    /// headers are finalized and sent.
    pub response_headers: RefCell<Vec<ResponseHeader>>,
    /// Whether PHP log messages are also written to process stderr in addition
    /// to being captured in [`Self::messages`].
    pub log_to_stderr: bool,
    /// Optional router script configuration for built-in-server-style routing.
    pub router: Option<crate::ScriptRouter>,
    /// Set to `true` when a configured router script returned `false`,
    /// signaling that the host should serve the static file directly.
    pub router_declined: Cell<bool>,
    callback_panics: RefCell<Vec<&'static str>>,
    /// Delivery stopped in a way PHP reacts to, and PHP has not been told.
    delivery_refusal: Cell<Option<DeliveryRefusal>>,
}

impl Default for ServerContext {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerContext {
    /// Creates a new buffered `ServerContext` with HTTP status `200`, default
    /// output buffer sizing, and no request metadata attached yet.
    pub fn new() -> Self {
        Self::with_response_target(
            ResponseTarget::buffered(OUTPUT_BUFFER_CAPACITY),
            Arc::new(ExecutionControl::default()),
            RequestState::default(),
        )
    }

    pub(crate) fn with_response_sink(sink: Box<dyn ResponseSink>) -> Self {
        Self::with_response_sink_and_options(
            sink,
            Arc::new(ExecutionControl::default()),
            RequestState::default(),
        )
    }

    pub(crate) fn with_response_sink_and_options(
        sink: Box<dyn ResponseSink>,
        control: Arc<ExecutionControl>,
        request_state: RequestState,
    ) -> Self {
        Self::with_response_target(
            ResponseTarget::host(sink),
            control,
            request_state,
        )
    }

    fn with_response_target(
        sink: ResponseTarget,
        control: Arc<ExecutionControl>,
        request_state: RequestState,
    ) -> Self {
        Self {
            messages_left_out: Cell::new(0),
            streamed: matches!(sink, ResponseTarget::Host(_)),
            path_translated: CString::default(),
            working_directory: None,
            post_data: Vec::new(),
            post_position: Cell::new(0),
            status_code: Cell::new(200),
            response: ResponseLifecycle::default(),
            receiver: RefCell::new(Receiver {
                sink,
                flush_callback: None,
            }),
            waiting: RefCell::default(),
            control,
            request_state,
            post_finish_started_at: Cell::new(None),
            messages: RefCell::new(Vec::with_capacity(8)),
            trace: None,
            vars: None,
            env_vars: Vec::new(),
            ini_overrides: Vec::new(),
            response_headers: RefCell::new(Vec::with_capacity(16)),
            log_to_stderr: false,
            router: None,
            router_declined: Cell::new(false),
            callback_panics: RefCell::default(),
            delivery_refusal: Cell::new(None),
        }
    }

    /// Returns the current HTTP response status code (defaults to `200` until
    /// PHP sets another code via `http_response_code()` or a status header).
    pub fn status_code(&self) -> u16 {
        self.status_code.get()
    }

    /// Returns a pointer to the NUL-terminated `CONTENT_TYPE` string for
    /// `SG(request_info).content_type`, or null if unset.
    pub fn content_type_ptr(&self) -> *const std::ffi::c_char {
        self.vars
            .as_ref()
            .map(|v| v.content_type_ptr())
            .unwrap_or(std::ptr::null())
    }

    /// Returns a pointer to the NUL-terminated `QUERY_STRING` string for
    /// `SG(request_info).query_string` (`$_GET`), or null if unset.
    pub fn query_string_ptr(&self) -> *mut std::ffi::c_char {
        self.vars
            .as_ref()
            .map(|v| v.query_string_ptr())
            .unwrap_or(std::ptr::null_mut())
    }

    /// Returns a pointer to the NUL-terminated `HTTP_COOKIE` header value for
    /// PHP's `read_cookies` callback (`$_COOKIE`), or null if unset.
    pub fn cookie_data_ptr(&self) -> *mut std::ffi::c_char {
        self.vars
            .as_ref()
            .map(|v| v.cookie_ptr())
            .unwrap_or(std::ptr::null_mut())
    }

    /// Returns a pointer to a web request's NUL-terminated `HTTP_AUTHORIZATION`
    /// value, or null if unset.
    pub fn authorization_ptr(&self) -> *const std::ffi::c_char {
        self.vars
            .as_ref()
            .map_or(std::ptr::null(), |vars| vars.authorization_ptr())
    }

    /// Returns a pointer to the NUL-terminated `REQUEST_METHOD` string for
    /// `SG(request_info).request_method`, defaulting to `"GET"` when unset.
    pub fn request_method_ptr(&self) -> *const std::ffi::c_char {
        self.vars
            .as_ref()
            .map(|v| v.request_method_ptr())
            .unwrap_or(c"GET".as_ptr())
    }

    /// Returns the prepared `(name, value)` pairs registered into PHP's
    /// `$_SERVER` superglobal.
    pub fn server_vars(&self) -> &[(CString, Vec<u8>)] {
        self.vars
            .as_ref()
            .map(|v| v.vars.as_slice())
            .unwrap_or(&[])
    }

    /// Copies the next unread chunk of [`Self::post_data`] into `buffer`,
    /// advances the internal read cursor, and returns how many bytes were
    /// copied (`0` at end of body).
    ///
    /// Invoked by PHP's SAPI `read_post` callback to populate `php://input`,
    /// `$_POST`, and multipart file uploads in `$_FILES`.
    pub fn read_post(&self, buffer: &mut [u8]) -> usize {
        if buffer.is_empty() {
            return 0;
        }

        let pos = self.post_position.get();
        let remaining = self
            .post_data
            .len()
            .saturating_sub(pos);
        let to_copy = remaining.min(buffer.len());

        if to_copy > 0 {
            let end = pos + to_copy;
            buffer[..to_copy].copy_from_slice(&self.post_data[pos..end]);
            self.post_position.set(end);
        }

        to_copy
    }

    /// Puts the process in a web request's script directory, if it can come back.
    pub(crate) fn enter_script_directory(&self, directory: &Path) {
        if self
            .working_directory
            .is_some()
        {
            // PHP, too, runs a script whose directory it cannot enter.
            let _ = std::env::set_current_dir(directory);
        }
    }

    /// Puts the process back in the directory it was in before a web request.
    pub(crate) fn leave_script_directory(&self) -> io::Result<()> {
        self.working_directory
            .as_ref()
            .map_or(Ok(()), WorkingDirectory::enter)
    }

    /// Runs `step`, then the steps PHP took inside it. Returns whether the
    /// host accepted it; a step that has to wait counts as accepted.
    fn deliver(&self, step: DeliveryStep<'_>) -> bool {
        let Ok(mut receiver) = self.receiver.try_borrow_mut() else {
            self.waiting
                .borrow_mut()
                .push_back(step.into_owned());
            return true;
        };
        // A host call that panicked left its waiting steps behind.
        self.run_waiting(&mut receiver);
        let accepted = self.run_step(&mut receiver, step);
        self.run_waiting(&mut receiver);

        accepted
    }

    /// Runs every waiting step. A step that panics is recorded, and the next
    /// one still runs.
    fn run_waiting(&self, receiver: &mut Receiver) {
        loop {
            let waiting = self
                .waiting
                .borrow_mut()
                .pop_front();
            let Some(step) = waiting else {
                return;
            };
            let site = step.site();
            super::forget_panic_or_else(
                catch_unwind(AssertUnwindSafe(|| {
                    self.run_step(receiver, step);
                })),
                || self.record_callback_panic(site),
            );
        }
    }

    fn run_step(
        &self,
        receiver: &mut Receiver,
        step: DeliveryStep<'_>,
    ) -> bool {
        let Receiver {
            sink,
            flush_callback,
        } = receiver;

        match step {
            DeliveryStep::Decline => {
                sink.decline();
                true
            }
            _ if self.stop_delivery_if_controlled(sink)
                || !self.response.is_open() =>
            {
                false
            }
            DeliveryStep::Headers => {
                // First, so no header is added to the list the sink reads.
                if !self
                    .response
                    .finalize_headers()
                {
                    return false;
                }
                let result = sink.send_headers(
                    self.status_code(),
                    &self.response_headers.borrow(),
                );
                self.apply_sink_result(sink, result)
            }
            DeliveryStep::Body(bytes) => {
                sink.make_room(bytes.len());
                let result = sink.write(&bytes);
                self.apply_sink_result(sink, result)
            }
            DeliveryStep::Flush => {
                let result = sink.flush();
                let flushed = self.apply_sink_result(sink, result);
                if flushed && let Some(callback) = flush_callback {
                    callback();
                }
                flushed
            }
            DeliveryStep::Finish { early } => {
                let result = sink.finish();
                if !self.apply_sink_result(sink, result) {
                    return false;
                }
                if early {
                    self.post_finish_started_at
                        .set(Some(Instant::now()));
                }
                self.response.finish(early)
            }
        }
    }

    /// Appends PHP output bytes (from `echo`, `print`, etc.) to the active
    /// buffered or streaming response sink.
    ///
    /// Respects request deadlines, host cancellation, and client disconnect
    /// state. Returns the number of bytes reported to PHP as written.
    pub fn write_output(&self, data: &[u8]) -> usize {
        self.deliver(DeliveryStep::Body(Cow::Borrowed(data)));

        data.len()
    }

    /// How PHP reacts to the delivery refused since the last call, if at all.
    /// Clears the refusal.
    pub(crate) fn take_delivery_refusal(&self) -> Option<DeliveryRefusal> {
        self.delivery_refusal.take()
    }

    /// Records a refusal PHP reacts to. A web request reacts only to its
    /// client closing while the response is still open: once it finished or
    /// was aborted, a late close changes nothing PHP sees.
    fn refuse_delivery(&self, cause: RefusalCause) {
        if self.is_cli() {
            self.delivery_refusal
                .set(Some(DeliveryRefusal::Cli));
        } else if cause == RefusalCause::ClientClosed
            && !self.response.is_finished()
            && !self.response.aborted()
        {
            self.delivery_refusal
                .set(Some(DeliveryRefusal::ClientClosed));
        }
    }

    /// `SG(request_info).argc` and `argv` for this request; none for a web
    /// request.
    pub fn request_argv(
        &self,
    ) -> (std::ffi::c_int, *mut *mut std::ffi::c_char) {
        self.vars
            .as_ref()
            .map_or((0, std::ptr::null_mut()), ServerVarsCString::request_argv)
    }

    /// Built by [`CliRequest`](crate::CliRequest): php-cli's behavior applies.
    pub fn is_cli(&self) -> bool {
        self.vars
            .as_ref()
            .is_some_and(|vars| vars.cli)
    }

    /// Appends a response header emitted by PHP (`header()`).
    ///
    /// Ignored once headers have been finalized and sent.
    pub fn add_header(&self, header: ResponseHeader) {
        if self
            .response
            .headers_finalized()
        {
            return;
        }

        self.response_headers
            .borrow_mut()
            .push(header);
    }

    /// Starts collecting the final header set with HTTP status `code`,
    /// clearing any earlier uncommitted headers.
    ///
    /// Returns `false` if headers have already been finalized.
    pub fn start_headers(&self, code: u16) -> bool {
        if self
            .response
            .headers_finalized()
        {
            return false;
        }

        self.set_status(code);
        self.response_headers
            .borrow_mut()
            .clear();
        true
    }

    pub(crate) fn headers_finalized(&self) -> bool {
        self.response
            .headers_finalized()
    }

    /// Sends the HTTP status code and accumulated response headers to the
    /// response sink and prevents further header mutations.
    ///
    /// Returns `true` when the sink accepted them, or `false` if they were
    /// already finalized or delivery stopped.
    pub fn finalize_headers(&self) -> bool {
        self.deliver(DeliveryStep::Headers)
    }

    /// Updates the HTTP response status code (for example from PHP's
    /// `http_response_code()` or a `Status:` / `HTTP/` response header).
    pub fn set_status(&self, code: u16) {
        self.status_code.set(code);
    }

    /// Appends a PHP diagnostic or `error_log()` entry to [`Self::messages`].
    /// A streamed request that logs without end keeps its first and its last
    /// ones.
    pub fn add_message(&self, mut message: ExecutionMessage) {
        let mut messages = self.messages.borrow_mut();

        if self.streamed {
            message.shorten();

            if messages.len() == ExecutionMessage::STREAMED_LIMIT {
                messages.remove(ExecutionMessage::STREAMED_LIMIT / 2);
                self.messages_left_out
                    .set(self.messages_left_out.get() + 1);
            }
        }
        messages.push(message);
    }

    /// Records a SAPI callback whose body panicked. Sites are the static
    /// callback names in `callbacks.rs`; the list surfaces through
    /// [`ExecutionResult`] and [`ExecutionReport`] so hosts can tell a
    /// poisoned request from a clean one.
    pub(crate) fn record_callback_panic(&self, site: &'static str) {
        self.callback_panics
            .borrow_mut()
            .push(site);
    }

    pub(crate) fn take_callback_panics(&mut self) -> Vec<&'static str> {
        self.callback_panics.take()
    }

    /// Registers a callback to invoke whenever PHP flushes output (such as
    /// through `flush()`).
    pub fn set_flush_callback<F: FnMut() + 'static>(&mut self, callback: F) {
        self.receiver
            .get_mut()
            .flush_callback = Some(Box::new(callback));
    }

    /// Flushes the response sink, then runs the flush callback, unless
    /// response delivery has stopped or finished.
    pub fn flush(&self) {
        self.deliver(DeliveryStep::Flush);
    }

    /// Completes normal response delivery and finishes the underlying sink.
    ///
    /// Returns `true` if this call transitioned the response to finished.
    pub fn finalize_response(&self) -> bool {
        self.deliver(DeliveryStep::Finish { early: false })
    }

    /// Finishes response delivery to the client before the PHP script exits
    /// (backing `fastcgi_finish_request()`), allowing the script to continue
    /// post-response work while the client is already done.
    ///
    /// Returns `true` if this call transitioned the response to finished, or
    /// will once the sink's call in progress ends.
    pub fn finalize_response_early(&self) -> bool {
        self.deliver(DeliveryStep::Finish { early: true })
    }

    /// Tells the sink a router declined the request with no script after it.
    pub(crate) fn decline_response(&self) {
        self.deliver(DeliveryStep::Decline);
    }

    /// Drains and returns the buffered response body bytes.
    ///
    /// Returns an empty `Vec` when a streaming host [`ResponseSink`] was used
    /// because output chunks were already delivered directly to that sink.
    pub fn take_response_output(&mut self) -> Vec<u8> {
        self.receiver
            .get_mut()
            .sink
            .take_output()
    }

    fn abort_response(&self, sink: &mut ResponseTarget, reason: AbortReason) {
        if self.response.abort(reason) {
            sink.abort(reason);
        }
    }

    fn mark_client_closed(&self, sink: &mut ResponseTarget) {
        self.control
            .mark_client_closed();

        if self
            .response
            .mark_client_closed()
        {
            sink.abort(AbortReason::ClientClosed);
        }
    }

    pub(crate) fn request_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.request_state.get::<T>()
    }

    pub(crate) fn take_request_state(&mut self) -> RequestState {
        std::mem::take(&mut self.request_state)
    }

    pub(crate) fn can_finish_response(&self) -> bool {
        self.response.is_open()
    }

    /// Stops delivery when the host canceled the request, its deadline passed
    /// or its client is gone.
    pub(crate) fn observe_control_state(&self) {
        self.stop_delivery_if_controlled(
            &mut self
                .receiver
                .borrow_mut()
                .sink,
        );
    }

    pub(crate) fn finalized_early(&self) -> bool {
        self.response
            .finalized_early()
    }

    pub(crate) fn aborted(&self) -> bool {
        self.response.aborted()
    }

    pub(crate) fn abort_reason(&self) -> Option<AbortReason> {
        self.response.abort_reason()
    }

    pub(crate) fn report_abort_reason(&self) -> Option<AbortReason> {
        self.abort_reason()
            .or_else(|| self.control.abort_reason())
    }

    pub(crate) fn report_aborted(&self) -> bool {
        self.aborted()
            || self
                .control
                .abort_reason()
                .is_some()
    }

    pub(crate) fn client_closed(&self) -> bool {
        self.response.client_closed()
            || self
                .control
                .is_client_closed()
    }

    pub(crate) fn timed_out(&self) -> bool {
        self.control
            .is_deadline_exceeded()
    }

    pub(crate) fn post_finish_duration(&self) -> Option<Duration> {
        if !self.finalized_early() {
            return None;
        }

        self.post_finish_started_at
            .get()
            .map(|started_at| started_at.elapsed())
    }

    fn stop_delivery_if_controlled(&self, sink: &mut ResponseTarget) -> bool {
        if self
            .control
            .expire_if_past(Instant::now())
        {
            self.abort_response(sink, AbortReason::DeadlineExceeded);
            return true;
        }

        if self.control.is_canceled() {
            self.abort_response(sink, AbortReason::HostAbort);
            return true;
        }

        if self
            .control
            .is_client_closed()
        {
            self.refuse_delivery(RefusalCause::ClientClosed);
            self.mark_client_closed(sink);
            return true;
        }

        false
    }

    fn apply_sink_result(
        &self,
        sink: &mut ResponseTarget,
        result: SinkResult,
    ) -> bool {
        match result {
            SinkResult::Continue => true,
            SinkResult::Closed => {
                self.refuse_delivery(RefusalCause::ClientClosed);
                self.mark_client_closed(sink);
                false
            }
            SinkResult::Abort => {
                self.refuse_delivery(RefusalCause::SinkFailed);
                self.abort_response(sink, AbortReason::SinkFailure);
                false
            }
        }
    }

    /// Looks up a per-request environment variable by exact byte `key` for
    /// PHP's `getenv()` SAPI callback, returning a pointer to its
    /// NUL-terminated value if set on this request.
    pub fn get_env(&self, key: &[u8]) -> Option<*const std::ffi::c_char> {
        self.env_vars
            .iter()
            .find(|(k, _)| k.as_bytes() == key)
            .map(|(_, v)| v.as_ptr())
    }

    /// Consumes this request context and builds an [`ExecutionResult`] carrying
    /// the HTTP status code, PHP exit status, response `body`, collected
    /// headers, messages, optional function trace, router-declined flag, and
    /// any callback panics.
    pub fn into_result(
        mut self,
        exit_status: i32,
        body: Vec<u8>,
    ) -> ExecutionResult {
        let callback_panics = self.take_callback_panics();
        let trace = self.trace.take();

        let mut result = ExecutionResult::new(
            self.status_code.get(),
            exit_status,
            body,
            self.response_headers
                .into_inner(),
            self.messages.into_inner(),
        );
        result.set_callback_panics(callback_panics);
        result.set_trace(trace);
        result.set_router_declined(self.router_declined.get());
        result
    }

    /// Consumes this request context and builds an [`ExecutionReport`]
    /// summarizing a sink-backed request's outcome (status, exit status,
    /// early-finish, abort/timeout/disconnect flags, messages, trace, and any
    /// callback panics).
    pub fn into_report(
        mut self,
        exit_status: i32,
        succeeded: bool,
    ) -> ExecutionReport {
        ExecutionReport {
            trace: self.trace.take(),
            status_code: self.status_code.get(),
            exit_status,
            succeeded,
            finalized_early: self.finalized_early(),
            aborted: self.report_aborted(),
            client_closed: self.client_closed(),
            timed_out: self.timed_out(),
            post_finish_duration: self.post_finish_duration(),
            abort_reason: self.report_abort_reason(),
            messages: self.messages.into_inner(),
            messages_left_out: self.messages_left_out.get(),
            callback_panics: self
                .callback_panics
                .into_inner(),
        }
    }

    /// A buffered request for `ctx`, whose C strings are `strings`.
    pub(crate) fn from_context(
        ctx: ExecutionContext,
        strings: RequestCStrings,
    ) -> Box<ServerContext> {
        let mut server_ctx = Box::new(ServerContext::new());
        server_ctx.apply_context(ctx, strings);
        server_ctx
    }

    pub(crate) fn from_context_with_sink(
        ctx: ExecutionContext,
        strings: RequestCStrings,
        sink: Box<dyn ResponseSink>,
    ) -> Box<ServerContext> {
        let mut server_ctx = Box::new(ServerContext::with_response_sink(sink));
        server_ctx.apply_context(ctx, strings);
        server_ctx
    }

    pub(crate) fn from_context_with_sink_and_options(
        ctx: ExecutionContext,
        strings: RequestCStrings,
        sink: Box<dyn ResponseSink>,
        control: Arc<ExecutionControl>,
        request_state: RequestState,
    ) -> Box<ServerContext> {
        let mut server_ctx =
            Box::new(ServerContext::with_response_sink_and_options(
                sink,
                control,
                request_state,
            ));
        server_ctx.apply_context(ctx, strings);
        server_ctx
    }

    fn apply_context(
        &mut self,
        ctx: ExecutionContext,
        strings: RequestCStrings,
    ) {
        self.path_translated = strings.path_translated;
        self.post_data = ctx.input;
        self.log_to_stderr = ctx.log_to_stderr;
        self.router = ctx.router;
        self.vars = Some(strings.vars);
        if !self.is_cli() {
            self.working_directory = WorkingDirectory::current().ok();
        }
        self.env_vars = strings.env_vars;
        self.ini_overrides = strings.ini_overrides;
    }
}
