//! Web request builder for HTTP-style execution.
//!
//! Provides the inputs PHP derives its superglobals from: server
//! variables for `$_SERVER`/`$_GET`/`$_COOKIE`, and the request body for
//! `php://input`. `$_POST` materializes only for form/multipart content
//! types.

use std::path::{Path, PathBuf};

use crate::execution::ExecutionContext;
use crate::sapi::ServerVars;

#[cfg(feature = "tracing")]
use tracing::debug;

/// Errors from building a web request.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum WebRequestError {
    /// No HTTP method was set on the request.
    MissingMethod,
    /// The HTTP method string was not a valid method.
    InvalidMethod(String),
    /// The script path did not exist on disk.
    ScriptNotFound(PathBuf),
}

impl std::fmt::Display for WebRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingMethod => write!(f, "HTTP method not specified"),
            Self::InvalidMethod(m) => write!(f, "Invalid HTTP method: {}", m),
            Self::ScriptNotFound(path) => {
                write!(f, "Script not found: {}", path.display())
            }
        }
    }
}

impl std::error::Error for WebRequestError {}

/// Error from converting a string into a [`Method`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidMethod(String);

impl std::fmt::Display for InvalidMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid HTTP method: {}", self.0)
    }
}

impl std::error::Error for InvalidMethod {}

/// HTTP request method.
///
/// The builder surface covers the common methods; requests arriving through
/// the `http` adapters carry extension methods (for example WebDAV's
/// `PROPFIND`) as raw strings without needing a variant here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Method {
    /// HTTP `GET`.
    Get,
    /// HTTP `POST`.
    Post,
    /// HTTP `PUT`.
    Put,
    /// HTTP `DELETE`.
    Delete,
    /// HTTP `PATCH`.
    Patch,
    /// HTTP `HEAD`.
    Head,
    /// HTTP `OPTIONS`.
    Options,
}

impl TryFrom<&str> for Method {
    type Error = InvalidMethod;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value.to_uppercase().as_str() {
            "GET" => Ok(Method::Get),
            "POST" => Ok(Method::Post),
            "PUT" => Ok(Method::Put),
            "DELETE" => Ok(Method::Delete),
            "PATCH" => Ok(Method::Patch),
            "HEAD" => Ok(Method::Head),
            "OPTIONS" => Ok(Method::Options),
            _ => Err(InvalidMethod(value.to_string())),
        }
    }
}

impl TryFrom<String> for Method {
    type Error = InvalidMethod;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Method::try_from(value.as_str())
    }
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Method {
    /// Returns the canonical uppercase method name, for example `"GET"`.
    pub fn as_str(&self) -> &'static str {
        match &self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            Method::Patch => "PATCH",
            Method::Head => "HEAD",
            Method::Options => "OPTIONS",
        }
    }
}

/// Builder for web-style PHP requests.
///
/// Use the `with_*` methods to configure headers, cookies, body, and server
/// info, then call `build()` to create an [`ExecutionContext`].
#[derive(Debug, Clone)]
pub struct WebRequest {
    https: bool,
    body: Vec<u8>,
    server_port: u16,
    remote_port: u16,
    uri: Option<String>,
    remote_addr: String,
    server_addr: String,
    method: Option<String>,
    server_name: String,
    server_protocol: String,
    script_name: Option<String>,
    path_info: Option<String>,
    headers: Vec<(String, String)>,
    cookies: Vec<(String, String)>,
    document_root: Option<PathBuf>,
    env_vars: Vec<(String, String)>,
    ini_overrides: Vec<(String, String)>,
}

impl Default for WebRequest {
    fn default() -> Self {
        Self {
            uri: None,
            method: None,
            server_name: "localhost".to_string(),
            server_port: 80,
            server_protocol: "HTTP/1.1".to_string(),
            remote_addr: "127.0.0.1".to_string(),
            remote_port: 0,
            server_addr: "127.0.0.1".to_string(),
            https: false,
            script_name: None,
            headers: Vec::new(),
            cookies: Vec::new(),
            body: Vec::new(),
            document_root: None,
            path_info: None,
            env_vars: Vec::new(),
            ini_overrides: vec![
                ("log_errors".to_string(), "1".to_string()),
                ("html_errors".to_string(), "0".to_string()),
                ("request_order".to_string(), "GP".to_string()),
                ("display_errors".to_string(), "1".to_string()),
                ("implicit_flush".to_string(), "0".to_string()),
                ("variables_order".to_string(), "EGPCS".to_string()),
                ("output_buffering".to_string(), "4096".to_string()),
            ],
        }
    }
}

impl WebRequest {
    /// Creates a web request with the given HTTP method.
    #[must_use]
    pub fn new(method: Method) -> Self {
        Self {
            method: Some(method.as_str().to_string()),
            ..Default::default()
        }
    }

    /// Creates a `GET` request.
    #[must_use]
    pub fn get() -> Self {
        Self::new(Method::Get)
    }

    /// Creates a `POST` request.
    #[must_use]
    pub fn post() -> Self {
        Self::new(Method::Post)
    }

    /// Creates a `PUT` request.
    #[must_use]
    pub fn put() -> Self {
        Self::new(Method::Put)
    }

    /// Creates a `DELETE` request.
    #[must_use]
    pub fn delete() -> Self {
        Self::new(Method::Delete)
    }

    /// Creates a `PATCH` request.
    #[must_use]
    pub fn patch() -> Self {
        Self::new(Method::Patch)
    }

    /// Creates a `HEAD` request.
    #[must_use]
    pub fn head() -> Self {
        Self::new(Method::Head)
    }

    /// Creates an `OPTIONS` request.
    #[must_use]
    pub fn options() -> Self {
        Self::new(Method::Options)
    }

    /// Sets the request URI; anything after `?` becomes `QUERY_STRING`.
    #[must_use]
    pub fn with_uri(mut self, uri: impl Into<String>) -> Self {
        self.uri = Some(uri.into());
        self
    }

    /// Adds a request header, surfaced to PHP as `HTTP_<NAME>` in `$_SERVER`.
    ///
    /// `Content-Type` and `Content-Length` map to `CONTENT_TYPE`/`CONTENT_LENGTH`.
    #[must_use]
    pub fn with_header(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.headers
            .push((name.into(), value.into()));
        self
    }

    /// Adds multiple request headers; see [`WebRequest::with_header`] for `$_SERVER` naming.
    #[must_use]
    pub fn with_headers<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.headers.extend(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into())),
        );
        self
    }

    /// Adds a cookie, delivered to PHP through the `Cookie` header and `$_COOKIE`.
    #[must_use]
    pub fn with_cookie(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.cookies
            .push((name.into(), value.into()));
        self
    }

    /// Adds multiple cookies; see [`WebRequest::with_cookie`].
    #[must_use]
    pub fn with_cookies<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.cookies.extend(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into())),
        );
        self
    }

    /// Sets the raw request body, replacing any previously set body.
    #[must_use]
    pub fn with_body(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.body = bytes.into();
        self
    }

    /// Adds a `Content-Type` header; shorthand for [`WebRequest::with_header`].
    #[must_use]
    pub fn with_content_type(self, ct: impl Into<String>) -> Self {
        self.with_header("Content-Type", ct)
    }

    /// Adds a preassembled `Cookie` header string as an alternative to
    /// individual [`WebRequest::with_cookie`] pairs.
    #[must_use]
    pub fn with_raw_cookie_header(
        self,
        cookie_string: impl Into<String>,
    ) -> Self {
        self.with_header("Cookie", cookie_string)
    }

    /// Sets `$_SERVER['SERVER_NAME']` (default `localhost`).
    #[must_use]
    pub fn with_server_name(mut self, name: impl Into<String>) -> Self {
        self.server_name = name.into();
        self
    }

    /// Sets `$_SERVER['SERVER_PORT']` (default `80`).
    #[must_use]
    pub fn with_server_port(mut self, port: u16) -> Self {
        self.server_port = port;
        self
    }

    /// Sets `$_SERVER['SERVER_PROTOCOL']` (default `HTTP/1.1`).
    #[must_use]
    pub fn with_server_protocol(mut self, proto: impl Into<String>) -> Self {
        self.server_protocol = proto.into();
        self
    }

    /// Sets the client address reported as `$_SERVER['REMOTE_ADDR']`.
    #[must_use]
    pub fn with_remote_addr(mut self, addr: impl Into<String>) -> Self {
        self.remote_addr = addr.into();
        self
    }

    /// Sets the client port reported as `$_SERVER['REMOTE_PORT']`.
    #[must_use]
    pub fn with_remote_port(mut self, port: u16) -> Self {
        self.remote_port = port;
        self
    }

    /// Sets `$_SERVER['SERVER_ADDR']`.
    #[must_use]
    pub fn with_server_addr(mut self, addr: impl Into<String>) -> Self {
        self.server_addr = addr.into();
        self
    }

    /// Marks the request as HTTPS: sets `$_SERVER['HTTPS']` and the request scheme.
    #[must_use]
    pub fn with_https(mut self, enabled: bool) -> Self {
        self.https = enabled;
        self
    }

    /// Sets `$_SERVER['DOCUMENT_ROOT']`; defaults to the script's parent directory.
    #[must_use]
    pub fn with_document_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.document_root = Some(path.into());
        self
    }

    #[must_use]
    /// Overrides the URI-derived `SCRIPT_NAME` and `PHP_SELF` values.
    pub fn with_script_name(mut self, name: impl Into<String>) -> Self {
        self.script_name = Some(name.into());
        self
    }

    /// Sets `$_SERVER['PATH_INFO']`; `PATH_TRANSLATED` is derived from it and
    /// the document root.
    #[must_use]
    pub fn with_path_info(mut self, path: impl Into<String>) -> Self {
        self.path_info = Some(path.into());
        self
    }

    /// Adds an environment variable visible to the script.
    #[must_use]
    pub fn with_env(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.env_vars
            .push((key.into(), value.into()));

        self
    }

    /// Adds multiple environment variables; see [`WebRequest::with_env`].
    #[must_use]
    pub fn with_envs<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.env_vars.extend(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into())),
        );

        self
    }

    /// Adds a `php.ini` override applied for this request.
    #[must_use]
    pub fn with_ini(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.ini_overrides
            .push((key.into(), value.into()));

        self
    }

    /// Adds multiple `php.ini` overrides; see [`WebRequest::with_ini`].
    #[must_use]
    pub fn with_ini_overrides<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.ini_overrides.extend(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into())),
        );

        self
    }

    /// Builds an [`ExecutionContext`] for running `script_path` as a web request.
    ///
    /// Unset pieces get defaults: the URI falls back to `/<script filename>`,
    /// the document root to the script's parent directory, and
    /// `Content-Type`/`Content-Length` are filled in for a non-empty body.
    ///
    /// A body without an explicit Content-Type is sent as
    /// `application/octet-stream`, which PHP does **not** parse into
    /// `$_POST` — set a form/multipart Content-Type when you want `$_POST`.
    ///
    /// # Errors
    ///
    /// Returns [`WebRequestError::MissingMethod`] if no HTTP method was set,
    /// or [`WebRequestError::ScriptNotFound`] if `script_path` does not exist.
    pub fn build(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, WebRequestError> {
        let method = self
            .method
            .ok_or(WebRequestError::MissingMethod)?;

        #[cfg(feature = "tracing")]
        debug!(
            method = %method,
            uri = ?self.uri,
            "Building Web request"
        );

        let script_path = script_path
            .as_ref()
            .to_path_buf();

        if !script_path.exists() {
            return Err(WebRequestError::ScriptNotFound(script_path));
        }

        // `dunce` keeps the `\\?\` verbatim prefix out of `SCRIPT_FILENAME` on
        // Windows.
        let script_filename = dunce::canonicalize(&script_path)
            .unwrap_or_else(|_| script_path.clone());

        let uri = self.uri.unwrap_or_else(|| {
            format!(
                "/{}",
                script_filename
                    .file_name()
                    .map(|s| s
                        .to_string_lossy()
                        .into_owned())
                    .unwrap_or_default()
            )
        });

        let document_root = self
            .document_root
            .unwrap_or_else(|| {
                script_filename
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| PathBuf::from("/"))
            });

        let (path, query_string) = parse_uri(&uri);

        let mut vars = ServerVars::web_defaults();

        let script_name = self
            .script_name
            .as_deref()
            .unwrap_or(&path);

        vars.request_method(&method)
            .request_uri(&uri)
            .query_string(&query_string.unwrap_or_default())
            .script_filename(&script_filename)
            .script_name(script_name)
            .document_root(&document_root)
            .server_name(&self.server_name)
            .server_port(self.server_port)
            .server_addr(&self.server_addr)
            .remote_addr(&self.remote_addr)
            .remote_port(self.remote_port)
            .server_protocol(&self.server_protocol)
            .https(self.https);

        if let Some(ref path_info) = self.path_info {
            vars.path_info(path_info, &document_root);
        }

        if !self.cookies.is_empty() {
            let cookie_str = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>()
                .join("; ");

            vars.cookies(&cookie_str);
        }

        let mut has_content_type = false;
        let mut has_content_length = false;

        for (name, value) in &self.headers {
            if name.eq_ignore_ascii_case("Content-Type") {
                has_content_type = true;
            } else if name.eq_ignore_ascii_case("Content-Length") {
                has_content_length = true;
            }
            vars.http_header(name, value);
        }

        if !has_content_type && !self.body.is_empty() {
            vars.content_type("application/octet-stream");
        }

        if !has_content_length && !self.body.is_empty() {
            vars.content_length(self.body.len());
        }

        Ok(ExecutionContext {
            script_path,
            server_vars: vars,
            input: self.body,
            env_vars: self.env_vars,
            ini_overrides: self.ini_overrides,
            log_to_stderr: false,
        })
    }
}

#[cfg(feature = "http")]
impl WebRequest {
    /// Creates a configurable web request from validated HTTP parts and body.
    ///
    /// Header values that cannot be represented as text are omitted. Callers that
    /// require rejection or byte-preserving behavior must validate headers
    /// before calling this generic constructor.
    #[must_use]
    pub fn from_http_parts(parts: http::request::Parts, body: Vec<u8>) -> Self {
        let mut request = Self {
            method: Some(
                parts
                    .method
                    .as_str()
                    .to_string(),
            ),
            uri: Some(parts.uri.to_string()),
            body,
            ..Default::default()
        };

        for (name, value) in &parts.headers {
            if let Ok(value) = value.to_str() {
                request
                    .headers
                    .push((name.as_str().to_string(), value.to_string()));
            }
        }

        request
    }
}

fn parse_uri(uri: &str) -> (String, Option<String>) {
    match uri.find('?') {
        Some(pos) => (uri[..pos].to_string(), Some(uri[pos + 1..].to_string())),
        None => (uri.to_string(), None),
    }
}

#[cfg(feature = "http")]
mod http_compat {
    use super::*;

    /// Converts an [`http::Request`] into an [`ExecutionContext`] for `script_path`.
    ///
    /// The method (including extension methods such as `PROPFIND`) becomes
    /// `REQUEST_METHOD`, the URI becomes `REQUEST_URI` with its query split
    /// into `QUERY_STRING`, headers become `HTTP_*` server variables (values
    /// that are not valid text are dropped), and the body becomes PHP input.
    ///
    /// # Errors
    ///
    /// Returns [`WebRequestError::ScriptNotFound`] if `script_path` does not exist.
    pub fn from_http_request<B: AsRef<[u8]>>(
        req: http::Request<B>,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, WebRequestError> {
        let (parts, body) = req.into_parts();
        from_http_parts(parts, body.as_ref().to_vec(), script_path)
    }

    /// Converts pre-split [`http::request::Parts`] and a body into an
    /// [`ExecutionContext`]; equivalent to [`WebRequest::from_http_parts`]
    /// followed by [`WebRequest::build`]. See [`from_http_request`] for the
    /// header and URI mapping.
    ///
    /// Bodies without a Content-Type header become
    /// `application/octet-stream` — PHP will not populate `$_POST` for
    /// them.
    ///
    /// # Errors
    ///
    /// Returns [`WebRequestError::ScriptNotFound`] if `script_path` does not exist.
    pub fn from_http_parts(
        parts: http::request::Parts,
        body: Vec<u8>,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, WebRequestError> {
        WebRequest::from_http_parts(parts, body).build(script_path)
    }
}

#[cfg(feature = "http")]
pub use http_compat::{from_http_parts, from_http_request};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    fn php_script_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/php_scripts")
            .join(name)
    }

    fn server_var<'a>(
        context: &'a ExecutionContext,
        name: &str,
    ) -> Option<&'a str> {
        context
            .server_vars
            .iter()
            .find_map(|(key, value)| (key == name).then_some(value.as_str()))
    }

    #[cfg(feature = "http")]
    #[test]
    fn http_parts_builder_preserves_method_and_allows_script_name_override() {
        let request = http::Request::builder()
            .method("PROPFIND")
            .uri("/collection/item?depth=1")
            .header("x-request-id", "request-7")
            .body(())
            .expect("HTTP request");
        let (parts, _) = request.into_parts();

        let context =
            WebRequest::from_http_parts(parts, b"request body".to_vec())
                .with_script_name("/index.php")
                .build(php_script_path("hello.php"))
                .expect("web execution context");

        assert_eq!(server_var(&context, "REQUEST_METHOD"), Some("PROPFIND"));
        assert_eq!(
            server_var(&context, "REQUEST_URI"),
            Some("/collection/item?depth=1")
        );
        assert_eq!(server_var(&context, "QUERY_STRING"), Some("depth=1"));
        assert_eq!(server_var(&context, "SCRIPT_NAME"), Some("/index.php"));
        assert_eq!(server_var(&context, "PHP_SELF"), Some("/index.php"));
        assert_eq!(
            server_var(&context, "HTTP_X_REQUEST_ID"),
            Some("request-7")
        );
        assert_eq!(context.input, b"request body");
    }

    #[cfg(feature = "http")]
    #[test]
    fn free_http_constructors_delegate_without_narrowing_method() {
        let request = http::Request::builder()
            .method("MKCOL")
            .uri("/collection")
            .body(Vec::<u8>::new())
            .expect("HTTP request");
        let (parts, body) = request.into_parts();
        let from_parts =
            from_http_parts(parts, body, php_script_path("hello.php"))
                .expect("context from parts");

        let request = http::Request::builder()
            .method("MKCOL")
            .uri("/collection")
            .body(Vec::<u8>::new())
            .expect("HTTP request");
        let from_request =
            from_http_request(request, php_script_path("hello.php"))
                .expect("context from request");

        assert_eq!(server_var(&from_parts, "REQUEST_METHOD"), Some("MKCOL"));
        assert_eq!(server_var(&from_request, "REQUEST_METHOD"), Some("MKCOL"));
    }

    #[test]
    fn test_web_request_sets_log_to_stderr_false() {
        let script_path = php_script_path("hello.php");
        let ctx = WebRequest::get()
            .build(&script_path)
            .expect("failed to build Web request");

        assert!(
            !ctx.log_to_stderr,
            "Web request should set log_to_stderr to false"
        );
    }

    pub(crate) fn test_web_execution_captures_messages() {
        use crate::RiphtSapi;

        let script_path = php_script_path("error_log_test.php");

        let ctx = WebRequest::get()
            .build(&script_path)
            .expect("failed to build Web request");

        let result = RiphtSapi::execute(ctx).expect("execution should succeed");

        assert!(
            result
                .all_messages()
                .any(|_| true),
            "Web execution should capture error_log messages"
        );

        assert!(
            result
                .all_messages()
                .any(|m| m
                    .message
                    .contains("Test error log message")),
            "Should contain the error_log message"
        );
    }
}
