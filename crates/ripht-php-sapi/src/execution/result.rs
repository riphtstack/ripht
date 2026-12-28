use super::header::ResponseHeader;
use super::message::ExecutionMessage;

/// Completed response from a PHP execution: HTTP status, headers, body, exit
/// status, diagnostics, and optional function trace.
///
/// Returned by [`Engine::execute`](crate::Engine::execute),
/// [`Engine::execute_streaming`](crate::Engine::execute_streaming) (with an
/// empty body because chunks were passed to your callback), and
/// [`Engine::execute_with_hooks`](crate::Engine::execute_with_hooks) (body
/// empty if your hook returned [`OutputAction::Done`](crate::OutputAction::Done)).
///
/// # PHP errors return as values
///
/// A PHP fatal error, uncaught exception, or non-zero `exit()` does **not**
/// return a Rust `Err` — it comes back inside `ExecutionResult`. An uncaught
/// fatal changes an unsent `200` status to `500` (whether `display_errors` is
/// on or off; if headers were already sent or the script chose another status,
/// that status stays), sets [`exit_status`](Self::exit_status) to `255`, and
/// records the error in [`errors`](Self::errors). To catch warnings in tests
/// too, check `result.messages().any(|m| m.is_warning_or_worse())`.
///
/// # Reading the response body
///
/// | Method | Returns | Behavior |
/// |---|---|---|
/// | [`body`](Self::body) | `&[u8]` | borrows raw bytes with zero copy |
/// | [`into_body`](Self::into_body) | `Vec<u8>` | moves the buffer out |
/// | [`text`](Self::text) | `String` | owned lossy UTF-8 conversion |
/// | [`try_text`](Self::try_text) | `Result<&str, Utf8Error>` | borrows strict UTF-8 |
#[must_use]
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    status: u16,
    exit_status: i32,
    body: Vec<u8>,
    headers: Vec<ResponseHeader>,
    messages: Vec<ExecutionMessage>,
    callback_panics: Vec<&'static str>,
    /// Per-function call tree drained at request teardown when tracing is registered.
    trace: Option<super::FunctionTrace>,
    /// Whether the request's router script returned `false`.
    router_declined: bool,
}

impl ExecutionResult {
    /// Creates an [`ExecutionResult`] manually (mostly useful in tests; normal
    /// callers receive results from [`Engine`](crate::Engine)).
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

    /// Borrows the raw response body bytes.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Consumes the result and returns the owned response body bytes.
    pub fn into_body(self) -> Vec<u8> {
        self.body
    }

    /// Decodes the response body as UTF-8, replacing invalid byte sequences
    /// with `U+FFFD`.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Borrows the response body as strict UTF-8.
    ///
    /// # Errors
    ///
    /// Returns [`std::str::Utf8Error`] if the body contains invalid UTF-8.
    pub fn try_text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.body)
    }

    /// Returns the HTTP status code PHP produced (`200` by default, `500` on
    /// an uncaught fatal error before headers were sent).
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Returns PHP's exit status: `0` for normal completion, the value passed
    /// to `exit($n)`, or `255` after a fatal error.
    pub fn exit_status(&self) -> i32 {
        self.exit_status
    }

    /// Returns `true` if any captured diagnostic reached [`SyslogLevel::Error`](crate::SyslogLevel::Error)
    /// severity or worse.
    ///
    /// Note that `error_log()` messages arrive at [`SyslogLevel::Notice`](crate::SyslogLevel::Notice) and
    /// do not make this return `true`.
    pub fn has_errors(&self) -> bool {
        self.messages
            .iter()
            .any(|m| m.is_error())
    }

    /// Iterates over captured diagnostics at [`SyslogLevel::Error`](crate::SyslogLevel::Error) severity
    /// or worse.
    pub fn errors(&self) -> impl Iterator<Item = &ExecutionMessage> {
        self.messages
            .iter()
            .filter(|m| m.is_error())
    }

    /// Iterates over every PHP diagnostic (errors, warnings, notices, and
    /// `error_log()` calls) captured during the request.
    pub fn messages(&self) -> impl Iterator<Item = &ExecutionMessage> {
        self.messages.iter()
    }

    /// Lists SAPI callback names whose Rust bodies panicked during this
    /// request and were contained before crossing back into C.
    ///
    /// Empty for a clean request; non-empty means the response may be
    /// incomplete.
    pub fn callback_panics(&self) -> &[&'static str] {
        &self.callback_panics
    }

    /// Borrows the request's per-function call tree when the engine started
    /// with [`SapiConfig::function_tracing`](crate::SapiConfig::function_tracing).
    ///
    /// `Some` means tracing is enabled on the engine; its
    /// [`nodes()`](crate::FunctionTrace::nodes) slice is empty if no called
    /// functions matched your [`TracePatterns`](crate::TracePatterns).
    #[must_use]
    pub fn trace(&self) -> Option<&super::FunctionTrace> {
        self.trace.as_ref()
    }

    /// Moves the call tree out of this result, leaving `None` behind.
    ///
    /// Prefer moving over cloning when forwarding large traces.
    pub fn take_trace(&mut self) -> Option<super::FunctionTrace> {
        self.trace.take()
    }

    /// Returns `true` when the request's [`ScriptRouter`](crate::ScriptRouter)
    /// returned `false` to decline the request.
    pub fn is_router_declined(&self) -> bool {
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

    /// Iterates over all response headers in the order PHP sent them.
    pub fn headers(&self) -> impl Iterator<Item = &ResponseHeader> {
        self.headers.iter()
    }

    /// Returns the first header value matching `name` (ASCII case-insensitive)
    /// as text ([`ResponseHeader::value`]).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| {
                h.name()
                    .eq_ignore_ascii_case(name)
            })
            .map(|h| h.value())
    }

    /// Iterates over all header values matching `name` (ASCII case-insensitive)
    /// as text, useful for multi-value headers such as `Set-Cookie`.
    pub fn header_values<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(|h| {
                h.name()
                    .eq_ignore_ascii_case(name)
            })
            .map(|h| h.value())
    }

    /// Returns `true` when [`status`](Self::status) is in `200..300`.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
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
    /// Converts this result into an [`http::Response<Vec<u8>>`] carrying the
    /// HTTP status code, headers, and body bytes.
    ///
    /// A header the `http` crate refuses, such as one with a space in its
    /// name, is left out; [`Self::headers`] lists every one.
    pub fn into_http_response(self) -> http::Response<Vec<u8>> {
        let mut response = http::Response::new(self.body);
        *response.status_mut() = http::StatusCode::from_u16(self.status)
            .unwrap_or(http::StatusCode::INTERNAL_SERVER_ERROR);

        for header in &self.headers {
            let name = http::HeaderName::from_bytes(header.name().as_bytes());
            let value = http::HeaderValue::from_bytes(header.value_bytes());
            if let (Ok(name), Ok(value)) = (name, value) {
                response
                    .headers_mut()
                    .append(name, value);
            }
        }

        response
    }
}

#[cfg(feature = "http")]
impl From<ExecutionResult> for http::Response<Vec<u8>> {
    fn from(res: ExecutionResult) -> Self {
        res.into_http_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_accessors_keep_body_bytes_and_header_order() {
        let body = vec![b'a', 0xff];
        let original = body.as_ptr();
        let headers = vec![
            ResponseHeader::new("Set-Cookie", "first=1"),
            ResponseHeader::new("set-cookie", "second=2"),
        ];
        let result = ExecutionResult::new(201, 0, body, headers, Vec::new());

        assert_eq!(result.status(), 201);
        assert_eq!(result.header("SET-COOKIE"), Some("first=1"));
        assert!(
            result
                .header_values("set-cookie")
                .eq(["first=1", "second=2"])
        );
        assert_eq!(result.headers().count(), 2);
        assert_eq!(result.messages().count(), 0);
        let bytes: &[u8] = result.body();
        assert_eq!(bytes.as_ptr(), original);
        assert!(result.try_text().is_err());
        assert_eq!(result.text(), "a\u{fffd}");
        let body = result.into_body();
        assert_eq!(body.as_ptr(), original);
    }

    #[cfg(feature = "http")]
    #[test]
    fn one_unusable_header_leaves_the_rest_of_the_response() {
        let headers = vec![
            ResponseHeader::new("Foo Bar", "x"),
            ResponseHeader::new("X-Split", "a\nb"),
            ResponseHeader::new("Content-Disposition", "filename=résumé.pdf"),
            ResponseHeader::new("Set-Cookie", "first=1"),
            ResponseHeader::new("Set-Cookie", "second=2"),
        ];
        let result = ExecutionResult::new(
            500,
            255,
            b"failed".to_vec(),
            headers,
            Vec::new(),
        );

        let response = result.into_http_response();

        assert_eq!(response.status(), 500);
        assert_eq!(response.body(), b"failed");
        assert_eq!(
            response.headers()["content-disposition"].as_bytes(),
            "filename=résumé.pdf".as_bytes()
        );
        assert!(
            response
                .headers()
                .get_all("set-cookie")
                .iter()
                .eq(["first=1", "second=2"])
        );
        assert_eq!(response.headers().len(), 3);
    }
}
