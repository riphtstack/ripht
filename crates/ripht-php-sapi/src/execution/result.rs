use super::header::ResponseHeader;
use super::message::{ExecutionMessage, SyslogLevel};

/// The completed response: status, headers, body, and diagnostics.
///
/// Returned by [`execute`](crate::RiphtSapi::execute),
/// [`execute_streaming`](crate::RiphtSapi::execute_streaming) (body
/// **empty** — the chunks went to your callback), and
/// [`execute_with_hooks`](crate::RiphtSapi::execute_with_hooks) (body
/// empty for chunks your hook consumed with `OutputAction::Done`).
///
/// A PHP-level failure is not a Rust error: check
/// [`exit_status`](Self::exit_status) / [`has_errors`](Self::has_errors).
///
/// # The four body accessors
///
/// | Method | Returns | Cost |
/// |---|---|---|
/// | [`body`](Self::body) | `Vec<u8>` | **clones** the body |
/// | [`take_body`](Self::take_body) | `Vec<u8>` | moves it out (result keeps an empty body) |
/// | [`body_string`](Self::body_string) | `String` | clones, lossy UTF-8 |
/// | [`body_str`](Self::body_str) | `&str` | borrows, strict UTF-8 |
#[must_use]
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    status: u16,
    exit_status: i32,
    body: Vec<u8>,
    headers: Vec<ResponseHeader>,
    messages: Vec<ExecutionMessage>,
    callback_panics: Vec<&'static str>,
    /// The request's call tree, drained at teardown when the tracer is
    /// registered.
    ///
    /// Private with accessors rather than a public field: `new` takes five
    /// positional arguments and is not `#[non_exhaustive]`, so a public field
    /// would break every caller. Same shape as `callback_panics`.
    trace: Option<super::FunctionTrace>,
    /// The request's router returned `false`.
    router_declined: bool,
}

impl ExecutionResult {
    /// Assembles a result; hosts normally receive one rather than build one.
    pub fn new(
        status: u16,
        exit_status: i32,
        body: Vec<u8>,
        headers: Vec<ResponseHeader>,
        messages: Vec<ExecutionMessage>,
    ) -> Self {
        Self {
            status,
            exit_status,
            body,
            headers,
            messages,
            callback_panics: Vec::new(),
            trace: None,
            router_declined: false,
        }
    }

    /// The body, **cloned**. Prefer [`body_str`](Self::body_str) to borrow
    /// or [`take_body`](Self::take_body) to move.
    pub fn body(&self) -> Vec<u8> {
        self.body.to_owned()
    }

    /// Moves the body out, leaving this result's body empty.
    pub fn take_body(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.body)
    }

    /// The body as an owned `String`, invalid UTF-8 replaced.
    pub fn body_string(&self) -> String {
        if self.body.is_empty() {
            return String::default();
        }

        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The body borrowed as `&str`; errors on invalid UTF-8.
    pub fn body_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.body)
    }

    /// HTTP status the script set (200 unless changed).
    pub fn status_code(&self) -> u16 {
        self.status
    }

    /// PHP exit status: 0 for success, the `exit($n)` value or 255 for a
    /// fatal error otherwise.
    pub fn exit_status(&self) -> i32 {
        self.exit_status
    }

    /// Whether any diagnostic reached `Error` severity. `error_log()`
    /// output does not count — it arrives at `Notice`.
    pub fn has_errors(&self) -> bool {
        self.messages
            .iter()
            .any(|m| m.is_error())
    }

    /// Whether any diagnostic is exactly `level`.
    pub fn has_message_level(&self, level: SyslogLevel) -> bool {
        self.messages
            .iter()
            .any(|m| m.level == level)
    }

    /// Diagnostics at `Error` severity or worse.
    pub fn errors(&self) -> impl Iterator<Item = &ExecutionMessage> {
        self.messages
            .iter()
            .filter(|m| m.is_error())
    }

    /// Every diagnostic captured during the request.
    pub fn all_messages(&self) -> impl Iterator<Item = &ExecutionMessage> {
        self.messages.iter()
    }

    /// SAPI callback sites whose bodies panicked during this request.
    /// Empty for a clean request; non-empty means the response may be
    /// partial even though the request completed.
    pub fn callback_panics(&self) -> &[&'static str] {
        &self.callback_panics
    }

    /// The request's call tree, present whenever the tracer is registered.
    ///
    /// `Some` says the engine can trace, not that anything was traced: a
    /// registered tracer attaches a tree to every request, empty when the
    /// selection matched nothing. Read
    /// [`nodes`](crate::FunctionTrace::nodes) for that question.
    #[must_use]
    pub fn trace(&self) -> Option<&super::FunctionTrace> {
        self.trace.as_ref()
    }

    /// Takes the call tree, leaving none behind.
    ///
    /// A tree can hold tens of thousands of nodes; a host that forwards it
    /// should move rather than clone.
    pub fn take_trace(&mut self) -> Option<super::FunctionTrace> {
        self.trace.take()
    }

    /// Whether the request's [`ScriptRouter`](crate::ScriptRouter) returned
    /// `false`. A host serves the file itself when the router's script did
    /// not run after it.
    pub fn router_declined(&self) -> bool {
        self.router_declined
    }

    pub(crate) fn set_router_declined(&mut self, declined: bool) {
        self.router_declined = declined;
    }

    pub(crate) fn set_trace(&mut self, trace: Option<super::FunctionTrace>) {
        self.trace = trace;
    }

    pub(crate) fn set_callback_panics(
        &mut self,
        callback_panics: Vec<&'static str>,
    ) {
        self.callback_panics = callback_panics;
    }

    /// Every response header, in the order PHP sent them.
    pub fn all_headers(&self) -> impl Iterator<Item = &ResponseHeader> {
        self.headers.iter()
    }

    /// First value for `name` (case-insensitive), if present.
    pub fn header_val(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| {
                h.name()
                    .eq_ignore_ascii_case(name)
            })
            .map(|h| h.value())
    }

    /// All values for `name` (case-insensitive).
    pub fn header_vals(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|h| {
                h.name()
                    .eq_ignore_ascii_case(name)
            })
            .map(|h| h.value())
            .collect()
    }

    /// Status is 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Status is 3xx.
    pub fn is_redirect(&self) -> bool {
        (300..400).contains(&self.status)
    }

    /// Status is 4xx.
    pub fn is_client_error(&self) -> bool {
        (400..500).contains(&self.status)
    }

    /// Status is 5xx.
    pub fn is_server_error(&self) -> bool {
        (500..600).contains(&self.status)
    }
}

impl Default for ExecutionResult {
    fn default() -> Self {
        Self {
            status: 200,
            exit_status: 0,
            body: Vec::new(),
            headers: Vec::new(),
            messages: Vec::new(),
            callback_panics: Vec::new(),
            trace: None,
            router_declined: false,
        }
    }
}

#[cfg(feature = "http")]
impl ExecutionResult {
    /// Converts into an `http::Response`, carrying status, headers, and
    /// body (`http` feature).
    pub fn into_http_response(self) -> http::Response<Vec<u8>> {
        let mut builder = http::Response::builder().status(self.status);

        for h in &self.headers {
            builder = builder.header(h.name(), h.value());
        }

        builder
            .body(self.body)
            .unwrap_or_else(|_| http::Response::new(Vec::new()))
    }
}

#[cfg(feature = "http")]
impl From<ExecutionResult> for http::Response<Vec<u8>> {
    fn from(res: ExecutionResult) -> Self {
        res.into_http_response()
    }
}
