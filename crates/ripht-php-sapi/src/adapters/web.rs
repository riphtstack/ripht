//! [`WebRequest`] populates the CGI/1.1 inputs PHP derives its HTTP
//! superglobals from: `$_SERVER`, `$_GET`, `$_COOKIE`, and `php://input`.
//! `$_POST` is populated automatically by PHP when you pass a form or
//! multipart `Content-Type` header.
//!
//! # Examples
//!
//! ```rust,no_run
//! use ripht_php_sapi::{Engine, WebRequest};
//!
//! let ctx = WebRequest::get()
//!     .uri("/hello?name=Rust")
//!     .header("Accept", "application/json")
//!     .cookie("session", "abc123")
//!     .env("APP_ENV", "preview")
//!     .build("public/index.php")?;
//!
//! let result = Engine::execute(ctx)?;
//! println!("{} {}", result.status(), result.text());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::execution::{ExecutionContext, names};
use crate::sapi::ServerVars;

#[cfg(feature = "tracing")]
use tracing::debug;

/// Error returned when [`WebRequest`] cannot build an [`ExecutionContext`].
#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub enum WebRequestError {
    /// No PHP script exists at the given path.
    #[error("Script not found: {0}")]
    ScriptNotFound(PathBuf),
}

/// Error returned when a string cannot be parsed into a [`Method`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid HTTP method: {0}")]
pub struct InvalidMethod(String);

/// Common HTTP request methods supported directly by [`WebRequest`].
///
/// Requests constructed through [`WebRequest::from_http_parts`],
/// [`from_http_parts`], or [`from_http_request`] (enabled by the `http` feature)
/// also preserve arbitrary HTTP extension methods (such as WebDAV's `PROPFIND`)
/// as raw strings.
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
        match value
            .to_ascii_uppercase()
            .as_str()
        {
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

/// Builder for HTTP-style PHP requests.
///
/// Start with a method constructor such as [`WebRequest::get`] or
/// [`WebRequest::post`], chain methods like [`uri`](Self::uri),
/// [`header`](Self::header), [`cookie`](Self::cookie), [`body`](Self::body),
/// [`env`](Self::env), and [`ini`](Self::ini), then call [`build`](Self::build)
/// with the path to your PHP script or front controller.
///
/// Its [`Debug`](std::fmt::Debug) output holds names, the path, and the body's
/// length, never values, the host, or the query string.
#[derive(Clone)]
pub struct WebRequest {
    https: bool,
    body: Vec<u8>,
    server_port: u16,
    remote_port: u16,
    uri: Option<String>,
    remote_addr: String,
    server_addr: String,
    method: String,
    server_name: String,
    server_protocol: String,
    script_name: Option<String>,
    path_info: Option<String>,
    headers: Vec<(String, Vec<u8>)>,
    cookies: Vec<(String, String)>,
    document_root: Option<PathBuf>,
    env_vars: Vec<(String, String)>,
    ini_overrides: Vec<(String, String)>,
}

impl std::fmt::Debug for WebRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self
            .uri
            .as_deref()
            .map(path_of);

        formatter
            .debug_struct("WebRequest")
            .field("method", &self.method)
            .field("path", &path)
            .field("headers", &names(&self.headers))
            .field("cookies", &names(&self.cookies))
            .field("body_len", &self.body.len())
            .field("env_vars", &names(&self.env_vars))
            .field("ini_overrides", &names(&self.ini_overrides))
            .finish_non_exhaustive()
    }
}

impl WebRequest {
    fn with_method(method: String) -> Self {
        Self {
            uri: None,
            method,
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
            ini_overrides: Vec::new(),
        }
    }

    /// Creates a web request with the given HTTP method.
    #[must_use]
    pub fn new(method: Method) -> Self {
        Self::with_method(method.as_str().to_string())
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

    /// Sets the request URI (`$_SERVER['REQUEST_URI']`). Anything after `?`
    /// becomes `$_SERVER['QUERY_STRING']` and populates `$_GET`.
    #[must_use]
    pub fn uri(mut self, uri: impl Into<String>) -> Self {
        self.uri = Some(uri.into());
        self
    }

    /// Adds a request header, exposed to PHP as `$_SERVER['HTTP_<NAME>']`.
    ///
    /// `Content-Type` and `Content-Length` map to `CONTENT_TYPE` and
    /// `CONTENT_LENGTH` following CGI/1.1 rules, and the last value set for
    /// either counts. The values of any other repeated header are joined, with
    /// `; ` for `Cookie` and `, ` otherwise. `X_Name` gives the same variable as
    /// `X-Name`, so it is left out when the request has both. PHP receives each
    /// value's bytes unchanged. From `Authorization`, PHP also sets
    /// `PHP_AUTH_USER` and `PHP_AUTH_PW`, or `PHP_AUTH_DIGEST`.
    #[must_use]
    pub fn header(
        mut self,
        name: impl Into<String>,
        value: impl AsRef<[u8]>,
    ) -> Self {
        self.headers
            .push((name.into(), value.as_ref().to_vec()));
        self
    }

    /// Adds multiple request headers. See [`WebRequest::header`] for
    /// `$_SERVER` naming.
    #[must_use]
    pub fn headers<I, K, V>(mut self, iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: AsRef<[u8]>,
    {
        self.headers.extend(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.as_ref().to_vec())),
        );
        self
    }

    /// Adds a cookie delivered to PHP through the `Cookie` header and
    /// `$_COOKIE`, ahead of any `Cookie` [`header`](Self::header).
    #[must_use]
    pub fn cookie(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.cookies
            .push((name.into(), value.into()));
        self
    }

    /// Adds multiple cookies. See [`WebRequest::cookie`].
    #[must_use]
    pub fn cookies<I, K, V>(mut self, iter: I) -> Self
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

    /// Sets the raw request body read by PHP from `php://input`, replacing any
    /// previously set body.
    ///
    /// To populate `$_POST`, also set [`content_type`](Self::content_type) to
    /// `application/x-www-form-urlencoded` or `multipart/form-data`.
    #[must_use]
    pub fn body(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.body = bytes.into();
        self
    }

    /// Sets the `Content-Type` request header. Shorthand for
    /// [`WebRequest::header`].
    #[must_use]
    pub fn content_type(self, ct: impl Into<String>) -> Self {
        self.header("Content-Type", ct.into())
    }

    /// Sets `$_SERVER['SERVER_NAME']` (default: `"localhost"`).
    #[must_use]
    pub fn server_name(mut self, name: impl Into<String>) -> Self {
        self.server_name = name.into();
        self
    }

    /// Sets `$_SERVER['SERVER_PORT']` (default: `80`).
    #[must_use]
    pub fn server_port(mut self, port: u16) -> Self {
        self.server_port = port;
        self
    }

    /// Sets `$_SERVER['SERVER_PROTOCOL']` (default: `"HTTP/1.1"`).
    #[must_use]
    pub fn server_protocol(mut self, proto: impl Into<String>) -> Self {
        self.server_protocol = proto.into();
        self
    }

    /// Sets the client address reported in `$_SERVER['REMOTE_ADDR']`
    /// (default: `"127.0.0.1"`).
    #[must_use]
    pub fn remote_addr(mut self, addr: impl Into<String>) -> Self {
        self.remote_addr = addr.into();
        self
    }

    /// Sets the client port reported in `$_SERVER['REMOTE_PORT']` (default: `0`).
    #[must_use]
    pub fn remote_port(mut self, port: u16) -> Self {
        self.remote_port = port;
        self
    }

    /// Sets `$_SERVER['SERVER_ADDR']` (default: `"127.0.0.1"`).
    #[must_use]
    pub fn server_addr(mut self, addr: impl Into<String>) -> Self {
        self.server_addr = addr.into();
        self
    }

    /// Marks the request as HTTPS, setting `$_SERVER['HTTPS']` and
    /// `$_SERVER['REQUEST_SCHEME']`.
    #[must_use]
    pub fn https(mut self, enabled: bool) -> Self {
        self.https = enabled;
        self
    }

    /// Sets `$_SERVER['DOCUMENT_ROOT']`. Defaults to the parent directory of
    /// the script passed to [`build`](Self::build).
    #[must_use]
    pub fn document_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.document_root = Some(path.into());
        self
    }

    /// Overrides the URI-derived `$_SERVER['SCRIPT_NAME']` and
    /// `$_SERVER['PHP_SELF']` values (useful for front controllers like
    /// `/index.php`).
    #[must_use]
    pub fn script_name(mut self, name: impl Into<String>) -> Self {
        self.script_name = Some(name.into());
        self
    }

    /// Sets `$_SERVER['PATH_INFO']`; `PATH_TRANSLATED` is derived from it and
    /// `DOCUMENT_ROOT`.
    #[must_use]
    pub fn path_info(mut self, path: impl Into<String>) -> Self {
        self.path_info = Some(path.into());
        self
    }

    /// Adds an environment variable visible to PHP via `getenv()` and `$_ENV`.
    #[must_use]
    pub fn env(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.env_vars
            .push((key.into(), value.into()));

        self
    }

    /// Adds multiple environment variables. See [`WebRequest::env`].
    #[must_use]
    pub fn envs<I, K, V>(mut self, iter: I) -> Self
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

    /// Adds a per-request `php.ini` override applied for this request and
    /// restored afterwards.
    #[must_use]
    pub fn ini(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.ini_overrides
            .push((key.into(), value.into()));

        self
    }

    /// Adds multiple per-request `php.ini` overrides. See [`WebRequest::ini`].
    #[must_use]
    pub fn ini_overrides<I, K, V>(mut self, iter: I) -> Self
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

    /// Builds an [`ExecutionContext`] for running `script_path` as an HTTP
    /// request.
    ///
    /// Unset values get sensible defaults: the URI falls back to
    /// `/<script filename>`, `DOCUMENT_ROOT` falls back to the script's parent
    /// directory, and a non-empty body automatically gets a `Content-Length`
    /// header.
    ///
    /// A body without an explicit `Content-Type` defaults to
    /// `application/octet-stream`, which PHP does **not** parse into `$_POST`.
    /// Call [`content_type`](Self::content_type) with a form or multipart type
    /// when PHP should populate `$_POST`.
    ///
    /// The script runs in its own directory, as under PHP-FPM. That is the whole
    /// process's current directory until the script ends, before shutdown functions
    /// run, so use absolute paths in sinks, hooks, native functions and code on
    /// other threads. When the process could not enter its present directory again,
    /// the script runs there instead.
    ///
    /// # Errors
    ///
    /// Returns [`WebRequestError::ScriptNotFound`] if `script_path` does not
    /// exist.
    pub fn build(
        self,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, WebRequestError> {
        let method = self.method;

        #[cfg(feature = "tracing")]
        debug!(
            method = %method,
            path = ?self.uri.as_deref().map(path_of),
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
            if has_hyphen_spelling(name, &self.headers) {
                continue;
            }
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
            router: None,
            trace_patterns: None,
        })
    }
}

#[cfg(feature = "http")]
impl WebRequest {
    /// Creates a configurable [`WebRequest`] from [`http::request::Parts`] and
    /// a body byte vector.
    ///
    /// Preserves arbitrary HTTP methods (including extension methods such as
    /// `PROPFIND`) and lets you chain further overrides such as
    /// [`script_name`](Self::script_name) or [`env`](Self::env) before calling
    /// [`build`](Self::build). Header values keep their bytes, as described in
    /// [`header`](Self::header).
    #[must_use]
    pub fn from_http_parts(parts: http::request::Parts, body: Vec<u8>) -> Self {
        let mut request = Self::with_method(
            parts
                .method
                .as_str()
                .to_string(),
        );
        request.uri = Some(parts.uri.to_string());
        request.body = body;

        request.headers(
            parts
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
        )
    }
}

/// Whether `headers` also has `name`, which holds an underscore, with hyphens
/// alone. Both give one PHP variable, and a proxy that sets the usual spelling
/// may pass a client's other one on.
fn has_hyphen_spelling(name: &str, headers: &[(String, Vec<u8>)]) -> bool {
    name.contains('_') && {
        let hyphens = name.replace('_', "-");
        headers
            .iter()
            .any(|(other, _)| other.eq_ignore_ascii_case(&hyphens))
    }
}

fn parse_uri(uri: &str) -> (String, Option<String>) {
    match uri.find('?') {
        Some(pos) => (uri[..pos].to_string(), Some(uri[pos + 1..].to_string())),
        None => (uri.to_string(), None),
    }
}

/// The path of `uri` for logs, without the host, which can hold a password, as
/// in `http://user:password@host/path`.
fn path_of(uri: &str) -> &str {
    let end = uri
        .find(['?', '#'])
        .unwrap_or(uri.len());
    let uri = &uri[..end];

    if uri.starts_with('/') && !uri.starts_with("//") {
        return uri;
    }

    let host = uri
        .split_once("//")
        .map_or(uri, |(_, host)| host);

    host.find('/')
        .map_or("", |path| &host[path..])
}

#[cfg(feature = "http")]
mod http_compat {
    use super::*;

    /// Converts an [`http::Request`] directly into an [`ExecutionContext`] for
    /// `script_path`.
    ///
    /// Maps the HTTP method (including extension methods like `PROPFIND`) to
    /// `REQUEST_METHOD`, the URI and query to `REQUEST_URI` and `QUERY_STRING`,
    /// headers to `HTTP_*` server variables with their bytes unchanged, and the
    /// body to `php://input`. Repeated headers are joined as in
    /// [`WebRequest::header`].
    ///
    /// # Errors
    ///
    /// Returns [`WebRequestError::ScriptNotFound`] if `script_path` does not
    /// exist.
    pub fn from_http_request<B: AsRef<[u8]>>(
        req: http::Request<B>,
        script_path: impl AsRef<Path>,
    ) -> Result<ExecutionContext, WebRequestError> {
        let (parts, body) = req.into_parts();
        from_http_parts(parts, body.as_ref().to_vec(), script_path)
    }

    /// Converts pre-split [`http::request::Parts`] and a body directly into an
    /// [`ExecutionContext`].
    ///
    /// Equivalent to calling [`WebRequest::from_http_parts`] followed by
    /// [`WebRequest::build`]. See [`from_http_request`] for header and URI
    /// mapping details. Bodies without a `Content-Type` header default to
    /// `application/octet-stream`, which PHP does not parse into `$_POST`.
    ///
    /// # Errors
    ///
    /// Returns [`WebRequestError::ScriptNotFound`] if `script_path` does not
    /// exist.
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
mod tests {
    use super::*;
    use crate::php_script_path;

    fn server_var<'a>(
        context: &'a ExecutionContext,
        name: &str,
    ) -> Option<&'a str> {
        context
            .server_vars
            .iter()
            .find_map(|(key, value)| (key == name).then_some(value))
            .and_then(|value| std::str::from_utf8(value).ok())
    }

    #[test]
    fn debug_output_names_request_data_without_its_values() {
        let request = WebRequest::post()
            .uri("/reset?token=abc")
            .header("Authorization", "Bearer abc")
            .cookie("sid", "abc")
            .body("password=abc")
            .env("APP_KEY", "abc")
            .ini("session.save_path", "tcp://cache?auth=abc");

        assert_eq!(
            format!("{request:?}"),
            r#"WebRequest { method: "POST", path: Some("/reset"), headers: ["Authorization"], cookies: ["sid"], body_len: 12, env_vars: ["APP_KEY"], ini_overrides: ["session.save_path"], .. }"#
        );
    }

    #[test]
    fn debug_output_gives_only_the_path_of_the_uri() {
        for (uri, path) in [
            ("/a//b?token=abc", "/a//b"),
            ("/a#token=abc", "/a"),
            ("http://ana:abc@example.test/a?token=abc", "/a"),
            ("http://ana:abc@example.test?next=/b", ""),
            ("//ana:abc@example.test/a", "/a"),
            ("ana:abc@example.test:443", ""),
        ] {
            let request = WebRequest::get().uri(uri);

            assert!(
                format!("{request:?}")
                    .contains(&format!("path: Some({path:?}), ")),
                "{uri}: {request:?}"
            );
        }
    }

    #[test]
    fn a_method_name_is_read_in_ascii_only() {
        assert_eq!(Method::try_from("post"), Ok(Method::Post));
        assert!(Method::try_from("po\u{17f}t").is_err());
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
                .script_name("/index.php")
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

    #[test]
    fn repeated_headers_join_into_one_variable() {
        let context = WebRequest::get()
            .cookie("theme", "dark")
            .header("Cookie", "sid=1")
            .header("cookie", "lang=en")
            .header("X-Forwarded-For", "192.0.2.1")
            .header("X-Forwarded-For", "192.0.2.2")
            .header("Content-Type", "text/plain")
            .content_type("application/json")
            .build(php_script_path("hello.php"))
            .expect("web execution context");

        for (name, value) in [
            ("HTTP_COOKIE", "theme=dark; sid=1; lang=en"),
            ("HTTP_X_FORWARDED_FOR", "192.0.2.1, 192.0.2.2"),
        ] {
            let values: Vec<_> = context
                .server_vars()
                .filter(|(key, _)| *key == name)
                .collect();
            assert_eq!(values, [(name, value.as_bytes())]);
        }
        assert_eq!(
            context
                .server_vars
                .get_cookie(),
            Some(b"theme=dark; sid=1; lang=en".as_slice())
        );
        assert_eq!(
            context
                .server_vars
                .get_content_type(),
            Some(b"application/json".as_slice())
        );
    }

    #[test]
    fn a_header_spelled_with_hyphens_replaces_one_with_underscores() {
        for (headers, name, expected) in [
            (
                &[
                    ("X_Forwarded_For", "203.0.113.9"),
                    ("X-Forwarded-For", "192.0.2.1"),
                    ("x-forwarded-for", "192.0.2.2"),
                    ("x-forwarded_for", "203.0.113.9"),
                ][..],
                "HTTP_X_FORWARDED_FOR",
                "192.0.2.1, 192.0.2.2",
            ),
            (
                &[("X_Trace_Id", "a"), ("x_trace_id", "b")],
                "HTTP_X_TRACE_ID",
                "a, b",
            ),
            (
                &[
                    ("Content-Type", "text/plain"),
                    ("Content_Type", "text/html"),
                ],
                "CONTENT_TYPE",
                "text/plain",
            ),
        ] {
            let context = WebRequest::get()
                .headers(headers.iter().copied())
                .build(php_script_path("hello.php"))
                .expect("web execution context");
            let values: Vec<_> = context
                .server_vars()
                .filter(|(key, _)| *key == name)
                .collect();

            assert_eq!(values, [(name, expected.as_bytes())], "{headers:?}");
        }
    }

    #[cfg(feature = "http")]
    #[test]
    fn http_header_values_keep_their_bytes() {
        let mut request = http::Request::new(());
        for (name, value) in [
            ("referer", "https://example.test/café".as_bytes()),
            ("x-file", b"r\xe9sum\xe9.pdf"),
            ("cookie", b"a=1"),
            ("cookie", b"b=\xff"),
        ] {
            request.headers_mut().append(
                name,
                http::HeaderValue::from_bytes(value).expect("header value"),
            );
        }

        let context = from_http_request(
            request.map(|()| Vec::new()),
            php_script_path("hello.php"),
        )
        .expect("context from request");

        for (name, value) in [
            ("HTTP_REFERER", "https://example.test/café".as_bytes()),
            ("HTTP_X_FILE", b"r\xe9sum\xe9.pdf"),
            ("HTTP_COOKIE", b"a=1; b=\xff"),
        ] {
            assert!(
                context
                    .server_vars()
                    .any(|variable| variable == (name, value)),
                "{name}"
            );
        }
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
}
