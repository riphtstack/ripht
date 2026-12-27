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
use std::cell::Cell;
use std::ffi::CString;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::execution::{
    AbortReason, ExecutionContext, ExecutionControl, ExecutionMessage,
    ExecutionReport, ExecutionReportParts, ExecutionResult, RequestState,
    ResponseHeader, ResponseSink, SinkResult,
};
use crate::sapi::ServerVarsCString;
use crate::sapi::response::{BufferedResponseSink, ResponseLifecycle};

const MIN_BUFFER_SIZE: usize = 4096;
const DEFAULT_BUFFER_SIZE: usize = 65536;

/// What a request hands PHP as C strings, converted before the request
/// starts.
pub(crate) struct RequestCStrings {
    /// Prepared `$_SERVER` entries and `SG(request_info)` C strings.
    pub vars: ServerVarsCString,
    /// Per-request environment `(name, value)` pairs served to PHP's `getenv()`.
    pub env_vars: Vec<(CString, CString)>,
    /// Per-request INI `(directive, value)` overrides applied before execution.
    pub ini_overrides: Vec<(CString, CString)>,
}

/// Output buffer configuration. Set via `SAPI_INIT_BUF` and `SAPI_BUF_GROWTH` env vars.
#[derive(Clone, Copy)]
struct BufferPolicy {
    initial_cap: usize,
    strategy: Growth,
}

/// Buffer growth strategy when output exceeds capacity.
#[derive(Clone, Copy)]
enum Growth {
    X4,
    X2,
    Fixed(usize),
}

/// Read from the environment once; mirrors the process environment the engine starts in.
static BUFFER_POLICY: OnceLock<BufferPolicy> = OnceLock::new();

fn buffer_policy() -> &'static BufferPolicy {
    BUFFER_POLICY.get_or_init(|| {
        let initial_cap = std::env::var("SAPI_INIT_BUF")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n >= MIN_BUFFER_SIZE)
            .unwrap_or(DEFAULT_BUFFER_SIZE);

        let strategy = match std::env::var("SAPI_BUF_GROWTH")
            .ok()
            .as_deref()
        {
            Some("x2") | Some("X2") => Growth::X2,
            Some("fixed32k") => Growth::Fixed(32 * 1024),
            _ => Growth::X4,
        };

        BufferPolicy {
            initial_cap,
            strategy,
        }
    })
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

    fn capacity(&self) -> Option<usize> {
        match self {
            Self::Buffered(sink) => Some(sink.capacity()),
            Self::Host(_) => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Buffered(sink) => sink.len(),
            Self::Host(_) => 0,
        }
    }

    fn reserve(&mut self, additional: usize) {
        if let Self::Buffered(sink) = self {
            sink.reserve(additional);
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

    fn is_finished(&self) -> bool {
        match self {
            Self::Buffered(sink) => sink.is_finished(),
            Self::Host(sink) => sink.is_finished(),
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
/// # Interior Mutability
///
/// `status_code` and `post_position` use `Cell` because they're mutated via raw
/// pointers from FFI callbacks. Cell provides interior mutability without runtime
/// overhead, making the aliasing pattern well-defined per Rust's memory model.
pub struct ServerContext {
    status_code: Cell<u16>,
    response: ResponseLifecycle,
    sink: ResponseTarget,
    control: Arc<ExecutionControl>,
    /// Host values natives read for this request. Taken and dropped by request
    /// teardown, so they never outlive the request even if the context does.
    request_state: RequestState,
    post_finish_started_at: Option<Instant>,
    /// Raw request body bytes served incrementally to PHP via `read_post`
    /// (backing `php://input`, `$_POST`, and multipart `$_FILES` parsing).
    pub post_data: Vec<u8>,
    post_position: Cell<usize>,
    /// PHP errors, warnings, notices, and `error_log()` messages captured
    /// during this request.
    pub messages: Vec<ExecutionMessage>,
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
    pub response_headers: Vec<ResponseHeader>,
    /// Optional callback invoked when PHP flushes output (for example via
    /// `flush()`).
    pub flush_callback: Option<FlushCallback>,
    /// Whether PHP log messages are also written to process stderr in addition
    /// to being captured in [`Self::messages`].
    pub log_to_stderr: bool,
    /// Optional router script configuration for built-in-server-style routing.
    pub router: Option<crate::ScriptRouter>,
    /// Set to `true` when a configured router script returned `false`,
    /// signaling that the host should serve the static file directly.
    pub router_declined: bool,
    callback_panics: Vec<&'static str>,
    /// Delivery stopped in a way PHP reacts to, and PHP has not been told.
    delivery_refusal: Option<DeliveryRefusal>,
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
            ResponseTarget::buffered(buffer_policy().initial_cap),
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
            post_data: Vec::new(),
            post_position: Cell::new(0),
            status_code: Cell::new(200),
            response: ResponseLifecycle::default(),
            sink,
            control,
            request_state,
            post_finish_started_at: None,
            messages: Vec::with_capacity(8),
            trace: None,
            vars: None,
            env_vars: Vec::new(),
            ini_overrides: Vec::new(),
            response_headers: Vec::with_capacity(16),
            flush_callback: None,
            log_to_stderr: false,
            router: None,
            router_declined: false,
            callback_panics: Vec::new(),
            delivery_refusal: None,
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

    /// Appends PHP output bytes (from `echo`, `print`, etc.) to the active
    /// buffered or streaming response sink.
    ///
    /// Respects request deadlines, host cancellation, and client disconnect
    /// state, and grows buffered storage according to the configured buffer
    /// policy. Returns the number of bytes reported to PHP as written.
    pub fn write_output(&mut self, data: &[u8]) -> usize {
        if self.stop_delivery_if_controlled() {
            return data.len();
        }

        if !self.response.can_write() {
            return data.len();
        }

        let Some(actual_buffer_length) = self.sink.capacity() else {
            return self.write_to_sink(data);
        };

        let required_buffer_length = self.sink.len() + data.len();

        if required_buffer_length > actual_buffer_length {
            let policy = buffer_policy();

            let new_cap = match policy.strategy {
                Growth::X4 => actual_buffer_length
                    .saturating_mul(4)
                    .max(required_buffer_length + policy.initial_cap),
                Growth::X2 => actual_buffer_length
                    .saturating_mul(2)
                    .max(required_buffer_length + policy.initial_cap),
                Growth::Fixed(step) => {
                    let mut cap = actual_buffer_length;
                    while cap < required_buffer_length {
                        cap = cap.saturating_add(step);
                    }
                    cap
                }
            };

            self.sink
                .reserve(new_cap - self.sink.len());
        }

        self.write_to_sink(data)
    }

    fn write_to_sink(&mut self, data: &[u8]) -> usize {
        let result = self.sink.write(data);

        self.apply_sink_result(result);

        data.len()
    }

    /// How PHP reacts to the delivery refused since the last call, if at all.
    /// Clears the refusal.
    pub(crate) fn take_delivery_refusal(&mut self) -> Option<DeliveryRefusal> {
        self.delivery_refusal.take()
    }

    /// Records a refusal PHP reacts to. A web request reacts only to its
    /// client closing while the response is still open: once it finished or
    /// was aborted, a late close changes nothing PHP sees.
    fn refuse_delivery(&mut self, cause: RefusalCause) {
        if self.is_cli() {
            self.delivery_refusal = Some(DeliveryRefusal::Cli);
        } else if cause == RefusalCause::ClientClosed
            && !self.response.is_finished()
            && !self.response.aborted()
        {
            self.delivery_refusal = Some(DeliveryRefusal::ClientClosed);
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
    pub fn add_header(&mut self, header: ResponseHeader) {
        if self
            .response
            .headers_finalized()
        {
            return;
        }

        self.response_headers
            .push(header);
    }

    /// Starts collecting the final header set with HTTP status `code`,
    /// clearing any earlier uncommitted headers.
    ///
    /// Returns `false` if headers have already been finalized.
    pub fn start_headers(&mut self, code: u16) -> bool {
        if self
            .response
            .headers_finalized()
        {
            return false;
        }

        self.set_status(code);
        self.response_headers.clear();
        true
    }

    pub(crate) fn headers_finalized(&self) -> bool {
        self.response
            .headers_finalized()
    }

    /// Sends the HTTP status code and accumulated response headers to the
    /// response sink and prevents further header mutations.
    ///
    /// Returns `true` when headers transition to finalized on this call, or
    /// `false` if they were already finalized or delivery stopped.
    pub fn finalize_headers(&mut self) -> bool {
        if self.stop_delivery_if_controlled() {
            return false;
        }

        if self
            .response
            .headers_finalized()
        {
            return false;
        }

        let result = self
            .sink
            .send_headers(self.status_code(), &self.response_headers);

        if !self.apply_sink_result(result) {
            return false;
        }

        self.response
            .finalize_headers()
    }

    /// Updates the HTTP response status code (for example from PHP's
    /// `http_response_code()` or a `Status:` / `HTTP/` response header).
    pub fn set_status(&self, code: u16) {
        self.status_code.set(code);
    }

    /// Appends a PHP diagnostic or `error_log()` entry to [`Self::messages`].
    pub fn add_message(&mut self, message: ExecutionMessage) {
        self.messages.push(message);
    }

    /// Records a SAPI callback whose body panicked. Sites are the static
    /// callback names in `callbacks.rs`; the list surfaces through
    /// [`ExecutionResult`] and [`ExecutionReport`] so hosts can tell a
    /// poisoned request from a clean one.
    pub(crate) fn record_callback_panic(&mut self, site: &'static str) {
        self.callback_panics
            .push(site);
    }

    pub(crate) fn take_callback_panics(&mut self) -> Vec<&'static str> {
        std::mem::take(&mut self.callback_panics)
    }

    /// Registers a callback to invoke whenever PHP flushes output (such as
    /// through `flush()`).
    pub fn set_flush_callback<F: FnMut() + 'static>(&mut self, callback: F) {
        self.flush_callback = Some(Box::new(callback));
    }

    /// Flushes the response sink and runs [`Self::flush_callback`] if one is
    /// registered, unless response delivery has stopped or finished.
    pub fn flush(&mut self) {
        if self.stop_delivery_if_controlled() {
            return;
        }

        if !self.response.can_flush() {
            return;
        }

        let result = self.sink.flush();

        if !self.apply_sink_result(result) {
            return;
        }

        if let Some(ref mut callback) = self.flush_callback {
            callback();
        }
    }

    /// Completes normal response delivery and finishes the underlying sink.
    ///
    /// Returns `true` if this call transitioned the response to finished.
    pub fn finalize_response(&mut self) -> bool {
        self.finish_response(false)
    }

    /// Finishes response delivery to the client before the PHP script exits
    /// (backing `fastcgi_finish_request()`), allowing the script to continue
    /// post-response work while the client is already done.
    ///
    /// Returns `true` if this call transitioned the response to finished.
    pub fn finalize_response_early(&mut self) -> bool {
        self.finish_response(true)
    }

    /// Tells the sink a router declined the request with no script after it.
    pub(crate) fn decline_response(&mut self) {
        self.sink.decline();
    }

    fn finish_response(&mut self, finalized_early: bool) -> bool {
        if self.stop_delivery_if_controlled() {
            return false;
        }

        if !self.response.can_finish() {
            return false;
        }

        let result = self.sink.finish();

        if !self.apply_sink_result(result) {
            return false;
        }

        let finished = if finalized_early {
            self.response.finish_early()
        } else {
            self.response.finish()
        };

        if !finished {
            return false;
        }

        if finalized_early {
            self.post_finish_started_at = Some(Instant::now());
        }

        debug_assert!(self.sink.is_finished());

        true
    }

    /// Drains and returns the buffered response body bytes.
    ///
    /// Returns an empty `Vec` when a streaming host [`ResponseSink`] was used
    /// because output chunks were already delivered directly to that sink.
    pub fn take_response_output(&mut self) -> Vec<u8> {
        self.sink.take_output()
    }

    pub(crate) fn abort_response(&mut self, reason: AbortReason) -> bool {
        if !self.response.abort(reason) {
            return false;
        }

        self.sink.abort(reason);
        true
    }

    pub(crate) fn mark_client_closed(&mut self) -> bool {
        self.control
            .mark_client_closed();

        if !self
            .response
            .mark_client_closed()
        {
            return false;
        }

        self.sink
            .abort(AbortReason::ClientClosed);
        true
    }

    pub(crate) fn request_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.request_state.get::<T>()
    }

    pub(crate) fn take_request_state(&mut self) -> RequestState {
        std::mem::take(&mut self.request_state)
    }

    pub(crate) fn can_finish_response(&self) -> bool {
        self.response.can_finish()
    }

    pub(crate) fn observe_control_state(&mut self) -> bool {
        self.stop_delivery_if_controlled()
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
            .map(|started_at| started_at.elapsed())
    }

    fn stop_delivery_if_controlled(&mut self) -> bool {
        if self
            .control
            .deadline_exceeded(Instant::now())
        {
            self.abort_response(AbortReason::DeadlineExceeded);
            return true;
        }

        if self.control.is_cancelled() {
            self.abort_response(AbortReason::HostAbort);
            return true;
        }

        if self
            .control
            .is_client_closed()
        {
            self.refuse_delivery(RefusalCause::ClientClosed);
            self.mark_client_closed();
            return true;
        }

        false
    }

    fn apply_sink_result(&mut self, result: SinkResult) -> bool {
        match result {
            SinkResult::Continue => true,
            SinkResult::Closed => {
                self.refuse_delivery(RefusalCause::ClientClosed);
                self.mark_client_closed();
                false
            }
            SinkResult::Abort => {
                self.refuse_delivery(RefusalCause::SinkFailed);
                self.abort_response(AbortReason::SinkFailure);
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
            self.response_headers,
            self.messages,
        );
        result.set_callback_panics(callback_panics);
        result.set_trace(trace);
        result.set_router_declined(self.router_declined);
        result
    }

    /// Consumes this request context and builds an [`ExecutionReport`]
    /// summarizing a sink-backed request's outcome (status, exit status,
    /// early-finish, abort/timeout/disconnect flags, messages, trace, and any
    /// callback panics).
    pub fn into_report(
        mut self,
        exit_status: i32,
        php_success: bool,
    ) -> ExecutionReport {
        ExecutionReport::new(ExecutionReportParts {
            trace: self.trace.take(),
            status_code: self.status_code.get(),
            exit_status,
            php_success,
            finalized_early: self.finalized_early(),
            aborted: self.report_aborted(),
            client_closed: self.client_closed(),
            timed_out: self.timed_out(),
            post_finish_duration: self.post_finish_duration(),
            abort_reason: self.report_abort_reason(),
            messages: self.messages,
            callback_panics: self.callback_panics,
        })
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
        self.post_data = ctx.input;
        self.log_to_stderr = ctx.log_to_stderr;
        self.router = ctx.router;
        self.vars = Some(strings.vars);
        self.env_vars = strings.env_vars;
        self.ini_overrides = strings.ini_overrides;
    }
}
