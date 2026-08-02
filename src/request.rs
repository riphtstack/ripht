//! Versioned PHP worker request payload.
//!
//! [`PhpRequestFrame`] projects a resolved
//! [`DynamicRequest`](crate::DynamicRequest) into the stable, independently
//! versioned payload delivered to PHP workers.

use std::fmt;
use std::net::SocketAddr;

use axum::http::{Method, Uri, Version};
use serde::{Deserialize, Serialize};

use crate::DynamicRequest;

/// Current schema version for PHP request payloads.
pub const PHP_REQUEST_FRAME_VERSION: u32 = 2;

/// Network facts observed by the HTTP listener.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ConnectionMetadata {
    remote_addr: SocketAddr,
    local_addr: SocketAddr,
    tls: bool,
}

impl ConnectionMetadata {
    /// Creates connection metadata from listener-observed addresses.
    pub fn new(remote_addr: SocketAddr, local_addr: SocketAddr, tls: bool) -> Self {
        Self {
            remote_addr,
            local_addr,
            tls,
        }
    }

    /// Returns the connected peer address.
    pub fn remote_addr(self) -> SocketAddr {
        self.remote_addr
    }

    /// Returns the local listener address for this connection.
    pub fn local_addr(self) -> SocketAddr {
        self.local_addr
    }

    /// Returns whether the listener terminated TLS.
    pub fn tls(self) -> bool {
        self.tls
    }
}

/// Versioned worker payload containing HTTP and resolver facts for PHP mapping.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PhpRequestFrame {
    version: u32,
    method: String,
    protocol: String,
    request_uri: String,
    query_string: String,
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
    script_filename: String,
    script_name: String,
    path_info: String,
    document_root: String,
    authority: Option<String>,
    target_scheme: Option<String>,
    connection: Option<ConnectionMetadata>,
}

impl PhpRequestFrame {
    /// Projects a resolved dynamic request into the stable worker payload.
    ///
    /// # Errors
    ///
    /// - [`PhpRequestFrameError::UnsupportedHttpVersion`] — the HTTP version
    ///   has no CGI protocol name.
    /// - [`PhpRequestFrameError::NonUtf8ScriptFilename`] — the validated
    ///   script path is not UTF-8.
    /// - [`PhpRequestFrameError::InvalidDocumentRootBoundary`] — the
    ///   document-root boundary could not be projected to a path.
    /// - [`PhpRequestFrameError::NonUtf8DocumentRoot`] — the validated
    ///   document root is not UTF-8.
    pub fn try_from_dynamic(request: DynamicRequest) -> Result<Self, PhpRequestFrameError> {
        let DynamicRequest {
            plan,
            method,
            version,
            authority,
            target_scheme,
            connection,
            headers,
            body,
            ..
        } = request;
        let crate::PhpPlan {
            script_filename,
            script_name,
            path_info,
            document_root,
            request_uri,
            query_string,
        } = plan;
        let protocol = protocol_name(version)?;
        let script_filename = script_filename
            .unstrict()
            .into_os_string()
            .into_string()
            .map_err(|_| PhpRequestFrameError::NonUtf8ScriptFilename)?;
        let document_root = document_root
            .into_strictpath()
            .map_err(|_| PhpRequestFrameError::InvalidDocumentRootBoundary)?
            .unstrict()
            .into_os_string()
            .into_string()
            .map_err(|_| PhpRequestFrameError::NonUtf8DocumentRoot)?;
        let headers = request_headers(&headers);

        Ok(Self {
            version: PHP_REQUEST_FRAME_VERSION,
            method: method.as_str().to_string(),
            protocol: protocol.to_string(),
            request_uri,
            query_string,
            headers,
            body: body.to_vec(),
            script_filename,
            script_name,
            path_info,
            document_root,
            authority: authority.map(|authority| authority.to_string()),
            target_scheme: target_scheme.map(|scheme| scheme.to_string()),
            connection,
        })
    }

    /// Validates the independently versioned payload schema.
    ///
    /// # Errors
    ///
    /// - [`PhpRequestFrameError::Version`] — the payload schema is not
    ///   [`PHP_REQUEST_FRAME_VERSION`].
    /// - [`PhpRequestFrameError::InvalidMethod`] — the method is not a valid
    ///   HTTP token.
    /// - [`PhpRequestFrameError::InvalidRequestUri`] — the target is not
    ///   origin-form, or its query differs from `query_string`.
    /// - [`PhpRequestFrameError::InvalidProtocol`] — the protocol token is
    ///   not a known `HTTP/x.y` name.
    /// - [`PhpRequestFrameError::InvalidTargetScheme`] — a target scheme is
    ///   present and is neither `http` nor `https`.
    /// - [`PhpRequestFrameError::InvalidScriptName`] — the script name is
    ///   not an absolute URI path.
    /// - [`PhpRequestFrameError::InvalidPathInfo`] — non-empty path info is
    ///   not an absolute URI path.
    pub fn validate(&self) -> Result<(), PhpRequestFrameError> {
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
        if !valid_uri_path(&self.script_name) {
            return Err(PhpRequestFrameError::InvalidScriptName);
        }
        if !self.path_info.is_empty() && !valid_uri_path(&self.path_info) {
            return Err(PhpRequestFrameError::InvalidPathInfo);
        }

        Ok(())
    }

    /// Returns the payload schema version.
    pub fn version(&self) -> u32 {
        self.version
    }
    /// Returns the HTTP method token.
    pub fn method(&self) -> &str {
        &self.method
    }
    /// Returns the CGI-style HTTP protocol token.
    pub fn protocol(&self) -> &str {
        &self.protocol
    }
    /// Returns the resolver-selected path and query.
    pub fn request_uri(&self) -> &str {
        &self.request_uri
    }
    /// Returns the query component without its leading question mark.
    pub fn query_string(&self) -> &str {
        &self.query_string
    }
    /// Returns normalized names in lexical order with repeated values in insertion order.
    pub fn headers(&self) -> &[(String, Vec<u8>)] {
        &self.headers
    }
    /// Returns the complete request body.
    pub fn body(&self) -> &[u8] {
        &self.body
    }
    /// Returns the resolver-validated script filename.
    pub fn script_filename(&self) -> &str {
        &self.script_filename
    }
    /// Returns the resolver-selected URI script name.
    pub fn script_name(&self) -> &str {
        &self.script_name
    }
    /// Returns trailing path information.
    pub fn path_info(&self) -> &str {
        &self.path_info
    }
    /// Returns the resolver-validated document root.
    pub fn document_root(&self) -> &str {
        &self.document_root
    }
    /// Returns authority from an absolute-form target or HTTP/2+ control field.
    pub fn authority(&self) -> Option<&str> {
        self.authority.as_deref()
    }
    /// Returns scheme from an absolute-form target or HTTP/2+ control field.
    pub fn target_scheme(&self) -> Option<&str> {
        self.target_scheme.as_deref()
    }
    /// Returns listener-observed connection metadata when available.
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

fn request_headers(headers: &axum::http::HeaderMap) -> Vec<(String, Vec<u8>)> {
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

fn valid_uri_path(value: &str) -> bool {
    value.starts_with('/') && !value.contains(['?', '#'])
}

/// Failure to project a resolved request into the PHP worker payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PhpRequestFrameError {
    /// The payload schema is unsupported.
    Version {
        /// Locally supported schema version.
        expected: u32,
        /// Schema version carried by the payload.
        actual: u32,
    },
    /// The HTTP version has no CGI protocol representation.
    UnsupportedHttpVersion,
    /// The HTTP method token is invalid.
    InvalidMethod,
    /// The request target is not a consistent origin-form URI.
    InvalidRequestUri,
    /// The CGI HTTP protocol token is invalid.
    InvalidProtocol,
    /// The absolute-form request target uses an unsupported scheme.
    InvalidTargetScheme,
    /// The resolver-provided script name is not an absolute URI path.
    InvalidScriptName,
    /// The resolver-provided path info is not an absolute URI path.
    InvalidPathInfo,
    /// A validated script path cannot be represented on the wire.
    NonUtf8ScriptFilename,
    /// A validated document root cannot be represented on the wire.
    NonUtf8DocumentRoot,
    /// A validated document-root boundary could not be projected.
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
    use axum::http::{HeaderMap, HeaderValue};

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
        }
    }

    #[test]
    fn frame_round_trip_preserves_ordered_raw_facts() {
        let frame = sample_frame();
        let encoded = serde_json::to_vec(&frame).expect("encoded request frame");
        let decoded: PhpRequestFrame =
            serde_json::from_slice(&encoded).expect("decoded request frame");

        assert_eq!(decoded, frame);
        assert_eq!(decoded.headers()[0].1, b"first=1");
        assert_eq!(decoded.headers()[1].1, b"second=2");
        assert_eq!(decoded.target_scheme(), Some("http"));
        assert_eq!(decoded.connection(), frame.connection());
    }

    #[test]
    fn frame_rejects_an_unknown_schema_version() {
        let mut frame = sample_frame();
        frame.version += 1;

        assert_eq!(
            frame.validate(),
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
            frame.validate(),
            Err(PhpRequestFrameError::InvalidRequestUri)
        );

        let mut frame = sample_frame();
        frame.protocol = "HTTP/9".to_string();
        assert_eq!(frame.validate(), Err(PhpRequestFrameError::InvalidProtocol));

        let mut frame = sample_frame();
        frame.target_scheme = Some("ftp".to_string());
        assert_eq!(
            frame.validate(),
            Err(PhpRequestFrameError::InvalidTargetScheme)
        );

        let mut frame = sample_frame();
        frame.script_name = "index.php".to_string();
        assert_eq!(
            frame.validate(),
            Err(PhpRequestFrameError::InvalidScriptName)
        );

        let mut frame = sample_frame();
        frame.path_info = "users".to_string();
        assert_eq!(frame.validate(), Err(PhpRequestFrameError::InvalidPathInfo));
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
