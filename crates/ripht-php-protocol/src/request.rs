//! Versioned HTTP request payload sent from `ripht-host` to a PHP worker.
//!
//! [`PhpRequestFrame`] bundles the HTTP request (method, version, URI,
//! headers, body), the resolved PHP script paths (`SCRIPT_FILENAME`,
//! `SCRIPT_NAME`, `PATH_INFO`, `DOCUMENT_ROOT`), optional connection metadata,
//! and optional `php -S`-style development-server router settings into one
//! independently versioned payload (currently version
//! [`PHP_REQUEST_FRAME_VERSION`]).

use std::fmt;
use std::net::SocketAddr;
use std::path::Path;

use http::{HeaderMap, Method, Uri, Version};
use serde::{Deserialize, Serialize};

use crate::frame::FrameBytes;

/// Current schema version for [`PhpRequestFrame`] payloads (`4`).
pub const PHP_REQUEST_FRAME_VERSION: u32 = 4;

/// Client and listener socket metadata observed on an incoming HTTP connection.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ConnectionMetadata {
    remote_addr: SocketAddr,
    local_addr: SocketAddr,
    tls: bool,
}

impl ConnectionMetadata {
    /// Creates connection metadata from the remote peer address, local
    /// listener address, and whether TLS was terminated on this connection.
    pub fn new(remote_addr: SocketAddr, local_addr: SocketAddr, tls: bool) -> Self {
        Self {
            remote_addr,
            local_addr,
            tls,
        }
    }

    /// Returns the client's remote socket address (`REMOTE_ADDR` /
    /// `REMOTE_PORT`).
    pub fn remote_addr(self) -> SocketAddr {
        self.remote_addr
    }

    /// Returns the server's local socket address (`SERVER_ADDR` /
    /// `SERVER_PORT`).
    pub fn local_addr(self) -> SocketAddr {
        self.local_addr
    }

    /// Returns `true` if the listener terminated TLS for this connection.
    pub fn is_tls(self) -> bool {
        self.tls
    }
}

/// HTTP and resolved-script fields passed to
/// [`PhpRequestFrame::from_http_parts`].
pub struct PhpRequestParts<'a> {
    /// HTTP request method (for example, `GET` or `POST`).
    pub method: Method,
    /// HTTP protocol version (mapped to CGI `SERVER_PROTOCOL`).
    pub version: Version,
    /// Origin-form request target (`REQUEST_URI`, starting with `/`).
    pub request_uri: String,
    /// Query string without a leading `?` (`QUERY_STRING`); must match the
    /// query portion of `request_uri`.
    pub query_string: String,
    /// Incoming HTTP request headers.
    pub headers: &'a HeaderMap,
    /// Raw request body bytes.
    pub body: Vec<u8>,
    /// Absolute filesystem path of the PHP script to execute
    /// (`SCRIPT_FILENAME`).
    pub script_filename: String,
    /// URI path of the PHP script (`SCRIPT_NAME`, starting with `/`).
    pub script_name: String,
    /// Optional trailing URI path after the script (`PATH_INFO`, either empty
    /// or starting with `/`).
    pub path_info: String,
    /// Absolute filesystem path of the site's document root (`DOCUMENT_ROOT`).
    pub document_root: String,
    /// Request authority (`Host` / HTTP/2 `:authority`), when present.
    pub authority: Option<String>,
    /// Request URI scheme (`"http"` or `"https"`), when present.
    pub target_scheme: Option<String>,
    /// Listener connection addresses and TLS flag, when available.
    pub connection: Option<ConnectionMetadata>,
    /// Development-server routing options (`php -S` compatibility), when
    /// enabled.
    pub development_server: Option<PhpDevelopmentServer>,
}

/// Settings for serving a request with PHP's built-in development server
/// (`php -S`) semantics: `PHP_SELF` includes `PATH_INFO`, and an optional
/// router script can run first.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct PhpDevelopmentServer {
    /// Router script configuration when a router was supplied.
    pub router: Option<PhpRequestRouter>,
    /// Hostname reported as `SERVER_NAME`, when configured.
    pub server_name: Option<String>,
    /// Allows a PHP script inside the document root to be a symlink pointing
    /// outside the root, matching `php -S` behavior.
    pub links_leave_root: bool,
}

/// Router script settings (`php -S ADDR ROUTER`) for a single request.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PhpRequestRouter {
    /// Absolute path to the router script (may live outside `DOCUMENT_ROOT`).
    pub script: String,
    /// If `true`, execute the resolved PHP script when the router returns
    /// `false`; if `false`, send [`WorkerResponseFrame::RouterDeclined`](crate::WorkerResponseFrame::RouterDeclined)
    /// so the host serves the static file or fallback itself.
    pub runs_script_on_decline: bool,
    /// Whether the request URI resolved to an existing file on disk. When
    /// `false`, PHP reports the router path as `SCRIPT_FILENAME`.
    pub target_found: bool,
}

/// Validated, versioned HTTP request payload delivered to a PHP worker.
///
/// Built on the host with [`PhpRequestFrame::from_http_parts`] and validated
/// again on the worker with [`PhpRequestFrame::ensure_valid`] before mapping into
/// PHP `$_SERVER` variables and request input.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PhpRequestFrame {
    version: u32,
    method: String,
    protocol: String,
    request_uri: String,
    query_string: String,
    #[serde(with = "crate::header_values")]
    headers: Vec<(String, Vec<u8>)>,
    #[serde(skip)]
    body: Vec<u8>,
    script_filename: String,
    script_name: String,
    path_info: String,
    document_root: String,
    authority: Option<String>,
    target_scheme: Option<String>,
    connection: Option<ConnectionMetadata>,
    development_server: Option<PhpDevelopmentServer>,
}

impl FrameBytes for PhpRequestFrame {
    fn bytes(&self) -> &[u8] {
        &self.body
    }

    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        Some(&mut self.body)
    }
}

impl PhpRequestFrame {
    /// Builds and validates a [`PhpRequestFrame`] from HTTP and script-routing
    /// fields.
    ///
    /// Headers are sorted alphabetically by header name while preserving
    /// insertion order for repeated header names (such as multiple `Cookie`
    /// headers).
    ///
    /// # Errors
    ///
    /// Returns [`PhpRequestFrameError::UnsupportedHttpVersion`] if
    /// `parts.version` has no CGI `HTTP/x.y` name, or any validation error from
    /// [`PhpRequestFrame::ensure_valid`].
    pub fn from_http_parts(parts: PhpRequestParts<'_>) -> Result<Self, PhpRequestFrameError> {
        let frame = Self {
            version: PHP_REQUEST_FRAME_VERSION,
            method: parts.method.as_str().to_string(),
            protocol: protocol_name(parts.version)?.to_string(),
            request_uri: parts.request_uri,
            query_string: parts.query_string,
            headers: request_headers(parts.headers),
            body: parts.body,
            script_filename: parts.script_filename,
            script_name: parts.script_name,
            path_info: parts.path_info,
            document_root: parts.document_root,
            authority: parts.authority,
            target_scheme: parts.target_scheme,
            connection: parts.connection,
            development_server: parts.development_server,
        };
        frame.ensure_valid()?;
        Ok(frame)
    }

    /// Checks that this payload matches [`PHP_REQUEST_FRAME_VERSION`] and that
    /// its HTTP and path fields are mutually consistent.
    ///
    /// # Errors
    ///
    /// - [`PhpRequestFrameError::Version`] — `version` is not
    ///   [`PHP_REQUEST_FRAME_VERSION`].
    /// - [`PhpRequestFrameError::InvalidMethod`] — `method` is not a valid HTTP
    ///   method token.
    /// - [`PhpRequestFrameError::InvalidRequestUri`] — `request_uri` is not an
    ///   origin-form URI starting with `/`, or its query string disagrees with
    ///   `query_string`.
    /// - [`PhpRequestFrameError::InvalidProtocol`] — `protocol` is not one of
    ///   `HTTP/0.9`, `HTTP/1.0`, `HTTP/1.1`, `HTTP/2.0`, or `HTTP/3.0`.
    /// - [`PhpRequestFrameError::InvalidTargetScheme`] — `target_scheme` is
    ///   `Some` with a value other than `"http"` or `"https"`.
    /// - [`PhpRequestFrameError::InvalidScriptName`] — `script_name` does not
    ///   start with `/`.
    /// - [`PhpRequestFrameError::InvalidPathInfo`] — non-empty `path_info` does
    ///   not start with `/`.
    pub fn ensure_valid(&self) -> Result<(), PhpRequestFrameError> {
        if self.version != PHP_REQUEST_FRAME_VERSION {
            return Err(PhpRequestFrameError::Version {
                expected: PHP_REQUEST_FRAME_VERSION,
                actual: self.version,
            });
        }
        if Method::from_bytes(self.method.as_bytes()).is_err() {
            return Err(PhpRequestFrameError::InvalidMethod);
        }
        let uri = self
            .request_uri
            .parse::<Uri>()
            .map_err(|_| PhpRequestFrameError::InvalidRequestUri)?;
        if uri.scheme().is_some()
            || uri.authority().is_some()
            || !uri.path().starts_with('/')
            || uri.query().unwrap_or_default() != self.query_string
        {
            return Err(PhpRequestFrameError::InvalidRequestUri);
        }
        if !matches!(
            self.protocol.as_str(),
            "HTTP/0.9" | "HTTP/1.0" | "HTTP/1.1" | "HTTP/2.0" | "HTTP/3.0"
        ) {
            return Err(PhpRequestFrameError::InvalidProtocol);
        }
        if self
            .target_scheme
            .as_deref()
            .is_some_and(|scheme| !matches!(scheme, "http" | "https"))
        {
            return Err(PhpRequestFrameError::InvalidTargetScheme);
        }
        if !self.script_name.starts_with('/') {
            return Err(PhpRequestFrameError::InvalidScriptName);
        }
        if !self.path_info.is_empty() && !self.path_info.starts_with('/') {
            return Err(PhpRequestFrameError::InvalidPathInfo);
        }

        Ok(())
    }

    /// Returns the payload schema version.
    pub fn version(&self) -> u32 {
        self.version
    }
    /// Returns the HTTP method string (such as `"GET"` or `"POST"`).
    pub fn method(&self) -> &str {
        &self.method
    }
    /// Returns the CGI `SERVER_PROTOCOL` string (such as `"HTTP/1.1"`).
    pub fn protocol(&self) -> &str {
        &self.protocol
    }
    /// Returns the origin-form `REQUEST_URI` (path and optional `?query`).
    pub fn request_uri(&self) -> &str {
        &self.request_uri
    }
    /// Returns `QUERY_STRING` without a leading `?`.
    pub fn query_string(&self) -> &str {
        &self.query_string
    }
    /// Returns `(name, raw_bytes)` header pairs sorted by lowercase header name,
    /// preserving insertion order for repeated names.
    pub fn headers(&self) -> &[(String, Vec<u8>)] {
        &self.headers
    }
    /// Returns the raw request body bytes.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Takes the request body and leaves an empty one.
    pub fn take_body(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.body)
    }

    /// Returns the absolute PHP script path (`SCRIPT_FILENAME`).
    pub fn script_filename(&self) -> &str {
        &self.script_filename
    }
    /// Returns the URI script path (`SCRIPT_NAME`).
    pub fn script_name(&self) -> &str {
        &self.script_name
    }
    /// Returns trailing `PATH_INFO` (empty when absent).
    pub fn path_info(&self) -> &str {
        &self.path_info
    }
    /// Returns the absolute document root (`DOCUMENT_ROOT`).
    pub fn document_root(&self) -> &str {
        &self.document_root
    }
    /// Returns the request authority from an absolute-form target or HTTP/2+
    /// `:authority`, when present.
    pub fn authority(&self) -> Option<&str> {
        self.authority.as_deref()
    }
    /// Returns the request scheme (`"http"` or `"https"`), when present.
    pub fn target_scheme(&self) -> Option<&str> {
        self.target_scheme.as_deref()
    }
    /// Returns the `php -S` development-server settings, when enabled.
    pub fn development_server(&self) -> Option<&PhpDevelopmentServer> {
        self.development_server.as_ref()
    }
    /// Returns listener connection metadata, when available.
    pub fn connection(&self) -> Option<ConnectionMetadata> {
        self.connection
    }
}

fn protocol_name(version: Version) -> Result<&'static str, PhpRequestFrameError> {
    match version {
        Version::HTTP_09 => Ok("HTTP/0.9"),
        Version::HTTP_10 => Ok("HTTP/1.0"),
        Version::HTTP_11 => Ok("HTTP/1.1"),
        Version::HTTP_2 => Ok("HTTP/2.0"),
        Version::HTTP_3 => Ok("HTTP/3.0"),
        _ => Err(PhpRequestFrameError::UnsupportedHttpVersion),
    }
}

fn request_headers(headers: &HeaderMap) -> Vec<(String, Vec<u8>)> {
    let mut names = headers.keys().collect::<Vec<_>>();
    names.sort_unstable_by_key(|name| name.as_str());

    names
        .into_iter()
        .flat_map(|name| {
            headers
                .get_all(name)
                .iter()
                .map(move |value| (name.as_str().to_string(), value.as_bytes().to_vec()))
        })
        .collect()
}

/// Whether the file name in `path` ends in `.php`, in any letter case.
///
/// The host and the worker both ask here, so the worker accepts every script the
/// host sends it.
pub fn has_php_extension(path: &Path) -> bool {
    // `Path::extension` finds none in a file named `.php`.
    path.file_name()
        .and_then(|name| name.as_encoded_bytes().last_chunk())
        .is_some_and(|extension: &[u8; 4]| extension.eq_ignore_ascii_case(b".php"))
}

/// Error returned when building or validating a [`PhpRequestFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PhpRequestFrameError {
    /// The payload's `version` does not equal [`PHP_REQUEST_FRAME_VERSION`].
    Version {
        /// Schema version expected by this crate.
        expected: u32,
        /// Schema version found in the payload.
        actual: u32,
    },
    /// The `http::Version` has no standard `HTTP/x.y` CGI name.
    UnsupportedHttpVersion,
    /// `method` is not a valid HTTP method token.
    InvalidMethod,
    /// `request_uri` is not an origin-form URI starting with `/`, or its query
    /// differs from `query_string`.
    InvalidRequestUri,
    /// `protocol` is not a recognized `HTTP/x.y` string.
    InvalidProtocol,
    /// `target_scheme` is neither `"http"` nor `"https"`.
    InvalidTargetScheme,
    /// `script_name` does not start with `/`.
    InvalidScriptName,
    /// Non-empty `path_info` does not start with `/`.
    InvalidPathInfo,
    /// The resolved script path is not valid UTF-8 and cannot be serialized.
    NonUtf8ScriptFilename,
    /// The document root path is not valid UTF-8 and cannot be serialized.
    NonUtf8DocumentRoot,
    /// The resolved script path does not lie within the document root.
    InvalidDocumentRootBoundary,
}

impl fmt::Display for PhpRequestFrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version { expected, actual } => write!(
                formatter,
                "unsupported PHP request frame version {actual}; expected {expected}"
            ),
            Self::UnsupportedHttpVersion => formatter.write_str("unsupported HTTP version"),
            Self::InvalidMethod => formatter.write_str("invalid HTTP method token"),
            Self::InvalidRequestUri => {
                formatter.write_str("invalid or inconsistent origin-form request URI")
            }
            Self::InvalidProtocol => formatter.write_str("invalid HTTP protocol token"),
            Self::InvalidTargetScheme => {
                formatter.write_str("invalid absolute-form request target scheme")
            }
            Self::InvalidScriptName => formatter.write_str("invalid PHP script name"),
            Self::InvalidPathInfo => formatter.write_str("invalid PHP path info"),
            Self::NonUtf8ScriptFilename => {
                formatter.write_str("script filename is not valid UTF-8")
            }
            Self::NonUtf8DocumentRoot => formatter.write_str("document root is not valid UTF-8"),
            Self::InvalidDocumentRootBoundary => {
                formatter.write_str("document-root boundary could not be projected")
            }
        }
    }
}

impl std::error::Error for PhpRequestFrameError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{read_frame, write_frame};
    use http::{HeaderMap, HeaderValue};

    fn sample_frame() -> PhpRequestFrame {
        PhpRequestFrame {
            version: PHP_REQUEST_FRAME_VERSION,
            method: "POST".to_string(),
            protocol: "HTTP/1.1".to_string(),
            request_uri: "/items?active=1".to_string(),
            query_string: "active=1".to_string(),
            headers: vec![
                ("cookie".to_string(), b"first=1".to_vec()),
                ("cookie".to_string(), b"second=2".to_vec()),
            ],
            body: b"payload".to_vec(),
            script_filename: "/srv/app/public/index.php".to_string(),
            script_name: "/index.php".to_string(),
            path_info: "/items".to_string(),
            document_root: "/srv/app/public".to_string(),
            authority: Some("example.test:8080".to_string()),
            target_scheme: Some("http".to_string()),
            connection: Some(ConnectionMetadata::new(
                "127.0.0.1:49152".parse().expect("remote address"),
                "127.0.0.1:8080".parse().expect("local address"),
                false,
            )),
            development_server: None,
        }
    }

    #[test]
    fn a_php_extension_is_the_end_of_the_file_name_in_any_letter_case() {
        for path in ["index.php", "/srv/public/Index.PHP", "a.txt.pHp", ".php"] {
            assert!(has_php_extension(Path::new(path)), "{path}");
        }
        for path in [
            "",
            "/",
            "php",
            "index.php.",
            "index.php.txt",
            "index.phtml",
            "app.php/style.css",
        ] {
            assert!(!has_php_extension(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn frame_round_trip_preserves_ordered_raw_facts() {
        let mut frame = sample_frame();
        frame.development_server = Some(PhpDevelopmentServer {
            router: Some(PhpRequestRouter {
                script: "/srv/router.php".to_string(),
                runs_script_on_decline: true,
                target_found: false,
            }),
            server_name: Some("localhost".to_string()),
            links_leave_root: true,
        });
        frame.headers[1].1 = (0..=u8::MAX).collect();
        frame.body = (0..=u8::MAX).rev().collect();
        let mut wire = Vec::new();
        write_frame(&mut wire, &frame).expect("write request frame");
        let decoded: PhpRequestFrame = read_frame(&mut wire.as_slice())
            .expect("read request frame")
            .expect("request frame");

        assert_eq!(decoded, frame);
        assert_eq!(decoded.headers()[0].1, b"first=1");
        assert_eq!(
            serde_json::to_value(&frame).expect("request JSON")["headers"][0],
            serde_json::json!(["cookie", "first=1"])
        );
        assert!(wire.ends_with(frame.body()));
        assert_eq!(decoded.target_scheme(), Some("http"));
        assert_eq!(decoded.connection(), frame.connection());
    }

    #[test]
    fn frame_must_say_whether_links_may_leave_the_root() {
        let mut frame = sample_frame();
        frame.development_server = Some(PhpDevelopmentServer::default());
        let mut encoded = serde_json::to_value(&frame).expect("encoded request frame");
        encoded["development_server"]
            .as_object_mut()
            .expect("development server settings")
            .remove("links_leave_root");

        let refused = serde_json::from_value::<PhpRequestFrame>(encoded)
            .expect_err("the frame leaves the field out");

        assert_eq!(refused.to_string(), "missing field `links_leave_root`");
    }

    #[test]
    fn frame_rejects_an_unknown_schema_version() {
        let mut frame = sample_frame();
        frame.version += 1;

        assert_eq!(
            frame.ensure_valid(),
            Err(PhpRequestFrameError::Version {
                expected: PHP_REQUEST_FRAME_VERSION,
                actual: PHP_REQUEST_FRAME_VERSION + 1,
            })
        );
    }

    #[test]
    fn frame_rejects_request_and_resolver_fact_drift() {
        let mut frame = sample_frame();
        frame.query_string = "different=1".to_string();
        assert_eq!(
            frame.ensure_valid(),
            Err(PhpRequestFrameError::InvalidRequestUri)
        );

        let mut frame = sample_frame();
        frame.protocol = "HTTP/9".to_string();
        assert_eq!(
            frame.ensure_valid(),
            Err(PhpRequestFrameError::InvalidProtocol)
        );

        let mut frame = sample_frame();
        frame.target_scheme = Some("ftp".to_string());
        assert_eq!(
            frame.ensure_valid(),
            Err(PhpRequestFrameError::InvalidTargetScheme)
        );

        let mut frame = sample_frame();
        frame.script_name = "index.php".to_string();
        assert_eq!(
            frame.ensure_valid(),
            Err(PhpRequestFrameError::InvalidScriptName)
        );

        let mut frame = sample_frame();
        frame.path_info = "users".to_string();
        assert_eq!(
            frame.ensure_valid(),
            Err(PhpRequestFrameError::InvalidPathInfo)
        );
    }

    #[test]
    fn paths_may_have_a_decoded_question_mark_or_hash() {
        let mut frame = sample_frame();
        frame.script_name = "/why?.php".to_string();
        frame.path_info = "/users/#1?".to_string();

        assert_eq!(frame.ensure_valid(), Ok(()));
    }

    #[test]
    fn headers_are_name_sorted_with_repeated_values_in_insertion_order() {
        let mut headers = HeaderMap::new();
        headers.append("x-zeta", HeaderValue::from_static("last-name"));
        headers.append("x-alpha", HeaderValue::from_static("first-value"));
        headers.append(
            "x-alpha",
            HeaderValue::from_bytes(&[0x80]).expect("obs-text"),
        );

        assert_eq!(
            request_headers(&headers),
            [
                ("x-alpha".to_string(), b"first-value".to_vec()),
                ("x-alpha".to_string(), vec![0x80]),
                ("x-zeta".to_string(), b"last-name".to_vec()),
            ]
        );
    }

    #[test]
    fn every_supported_http_version_has_a_stable_cgi_name() {
        assert_eq!(protocol_name(Version::HTTP_09), Ok("HTTP/0.9"));
        assert_eq!(protocol_name(Version::HTTP_10), Ok("HTTP/1.0"));
        assert_eq!(protocol_name(Version::HTTP_11), Ok("HTTP/1.1"));
        assert_eq!(protocol_name(Version::HTTP_2), Ok("HTTP/2.0"));
        assert_eq!(protocol_name(Version::HTTP_3), Ok("HTTP/3.0"));
    }
}
