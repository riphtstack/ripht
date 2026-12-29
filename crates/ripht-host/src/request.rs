//! Converting an incoming HTTP [`DynamicRequest`] into the CGI-style payload
//! sent to a PHP worker process.
//!
//! [`project_request`] packages the HTTP method, URI, query string, headers,
//! body, client/server socket metadata, and resolved script paths into a
//! [`PhpRequestPayload`] so PHP sees standard `$_SERVER`, `$_GET`, `$_POST`,
//! `$_COOKIE`, and `$_FILES` superglobals.

use std::fmt;

use crate::DynamicRequest;

pub(crate) use ripht_php_protocol::{ConnectionMetadata, PhpRequestFrame, PhpRequestParts};
use ripht_php_protocol::{FrameBytes, PhpDevelopmentServer, PhpRequestRouter};

/// Serializable HTTP request payload sent from the host to a PHP worker.
///
/// Produced by [`project_request`] inside a [`RuntimeAdapter::project`](crate::RuntimeAdapter::project)
/// implementation.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(transparent)]
pub struct PhpRequestPayload(PhpRequestFrame);

impl FrameBytes for PhpRequestPayload {
    fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        self.0.bytes_mut()
    }
}

/// Error returned by [`project_request`] when an HTTP request cannot be
/// represented as a valid PHP worker request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestProjectionError {
    /// Request frame schema version is not supported by this host.
    Version {
        /// Schema version expected by the host.
        expected: u32,
        /// Schema version found on the frame.
        actual: u32,
    },
    /// HTTP version cannot be formatted as a CGI `SERVER_PROTOCOL` token.
    UnsupportedHttpVersion,
    /// HTTP method token is invalid.
    InvalidMethod,
    /// Request target is not a valid origin-form URI.
    InvalidRequestUri,
    /// CGI HTTP protocol string is invalid.
    InvalidProtocol,
    /// Absolute-form request URI used a scheme other than `http` or `https`.
    InvalidTargetScheme,
    /// Resolved `SCRIPT_NAME` is not an absolute URI path starting with `/`.
    InvalidScriptName,
    /// Resolved `PATH_INFO` is not an absolute URI path starting with `/`.
    InvalidPathInfo,
    /// Resolved `SCRIPT_FILENAME` contains non-UTF-8 bytes.
    NonUtf8ScriptFilename,
    /// Resolved `DOCUMENT_ROOT` contains non-UTF-8 bytes.
    NonUtf8DocumentRoot,
    /// Document-root path could not be converted for the worker payload.
    InvalidDocumentRootBoundary,
    /// Worker protocol reported an unrecognized request-validation error.
    Unclassified,
}

impl fmt::Display for RequestProjectionError {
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
            Self::Unclassified => {
                formatter.write_str("unclassified PHP request projection failure")
            }
        }
    }
}

impl std::error::Error for RequestProjectionError {}

impl RequestProjectionError {
    pub(crate) fn from_wire(error: ripht_php_protocol::PhpRequestFrameError) -> Self {
        use ripht_php_protocol::PhpRequestFrameError as WireError;

        match error {
            WireError::Version { expected, actual } => Self::Version { expected, actual },
            WireError::UnsupportedHttpVersion => Self::UnsupportedHttpVersion,
            WireError::InvalidMethod => Self::InvalidMethod,
            WireError::InvalidRequestUri => Self::InvalidRequestUri,
            WireError::InvalidProtocol => Self::InvalidProtocol,
            WireError::InvalidTargetScheme => Self::InvalidTargetScheme,
            WireError::InvalidScriptName => Self::InvalidScriptName,
            WireError::InvalidPathInfo => Self::InvalidPathInfo,
            WireError::NonUtf8ScriptFilename => Self::NonUtf8ScriptFilename,
            WireError::NonUtf8DocumentRoot => Self::NonUtf8DocumentRoot,
            WireError::InvalidDocumentRootBoundary => Self::InvalidDocumentRootBoundary,
            _ => Self::Unclassified,
        }
    }
}

fn development_server(
    plan: crate::DevelopmentPlan,
) -> Result<PhpDevelopmentServer, RequestProjectionError> {
    let router = plan
        .router
        .map(|router| {
            let runs_script_on_decline = router.runs_script_on_decline();
            let script = router
                .script
                .into_os_string()
                .into_string()
                .map_err(|_| RequestProjectionError::NonUtf8ScriptFilename)?;
            Ok(PhpRequestRouter {
                script,
                runs_script_on_decline,
                target_found: router.target_found,
            })
        })
        .transpose()?;
    Ok(PhpDevelopmentServer {
        router,
        server_name: plan.server_name,
        links_leave_root: plan.links_leave_root,
    })
}

/// Converts a resolved [`DynamicRequest`] into a [`PhpRequestPayload`] for a
/// PHP worker process.
///
/// # Errors
///
/// Returns [`RequestProjectionError`] if any URI component, HTTP version, or
/// filesystem path cannot be encoded cleanly for PHP.
pub fn project_request(
    request: DynamicRequest,
) -> Result<PhpRequestPayload, RequestProjectionError> {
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
        development,
    } = plan;
    let script_filename = script_filename
        .as_path()
        .to_str()
        .ok_or(RequestProjectionError::NonUtf8ScriptFilename)?
        .to_string();
    let document_root = document_root
        .into_strictpath()
        .map_err(|_| RequestProjectionError::InvalidDocumentRootBoundary)?
        .unstrict()
        .into_os_string()
        .into_string()
        .map_err(|_| RequestProjectionError::NonUtf8DocumentRoot)?;

    let connection = connection.map(|metadata| {
        ConnectionMetadata::new(
            metadata.remote_addr(),
            metadata.local_addr(),
            metadata.is_tls(),
        )
    });

    PhpRequestFrame::from_http_parts(PhpRequestParts {
        method,
        version,
        request_uri,
        query_string,
        headers: &headers,
        body: body.into(),
        script_filename,
        script_name,
        path_info,
        document_root,
        authority: authority.map(|value| value.to_string()),
        target_scheme: target_scheme.map(|value| value.to_string()),
        connection,
        development_server: development.map(development_server).transpose()?,
    })
    .map(PhpRequestPayload)
    .map_err(RequestProjectionError::from_wire)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::body::Bytes;
    use axum::http::{HeaderMap, Method, Version};
    use tempfile::tempdir;

    use super::*;
    use crate::{DynamicRequest, ResolverConfig, ServePlan, ServeRequest, ServeResolver};
    use ripht_php_protocol::PhpRequestFrameError;

    #[test]
    fn wire_projection_errors_keep_the_host_classification() {
        let cases = [
            (
                PhpRequestFrameError::Version {
                    expected: 2,
                    actual: 1,
                },
                RequestProjectionError::Version {
                    expected: 2,
                    actual: 1,
                },
            ),
            (
                PhpRequestFrameError::UnsupportedHttpVersion,
                RequestProjectionError::UnsupportedHttpVersion,
            ),
            (
                PhpRequestFrameError::InvalidMethod,
                RequestProjectionError::InvalidMethod,
            ),
            (
                PhpRequestFrameError::InvalidRequestUri,
                RequestProjectionError::InvalidRequestUri,
            ),
            (
                PhpRequestFrameError::InvalidProtocol,
                RequestProjectionError::InvalidProtocol,
            ),
            (
                PhpRequestFrameError::InvalidTargetScheme,
                RequestProjectionError::InvalidTargetScheme,
            ),
            (
                PhpRequestFrameError::InvalidScriptName,
                RequestProjectionError::InvalidScriptName,
            ),
            (
                PhpRequestFrameError::InvalidPathInfo,
                RequestProjectionError::InvalidPathInfo,
            ),
            (
                PhpRequestFrameError::NonUtf8ScriptFilename,
                RequestProjectionError::NonUtf8ScriptFilename,
            ),
            (
                PhpRequestFrameError::NonUtf8DocumentRoot,
                RequestProjectionError::NonUtf8DocumentRoot,
            ),
            (
                PhpRequestFrameError::InvalidDocumentRootBoundary,
                RequestProjectionError::InvalidDocumentRootBoundary,
            ),
        ];

        for (wire_error, host_error) in cases {
            assert_eq!(RequestProjectionError::from_wire(wire_error), host_error);
        }
    }

    #[test]
    fn project_request_serializes_the_host_plan_into_the_php_payload() {
        let directory = tempdir().unwrap();
        std::fs::create_dir(directory.path().join("public")).unwrap();
        std::fs::write(
            directory.path().join("public/index.php"),
            "<?php echo 'fixture';",
        )
        .unwrap();
        let resolver = ServeResolver::new(directory.path(), &ResolverConfig::default()).unwrap();
        let plan = match resolver.resolve(&ServeRequest::get("/missing?name=ripht")) {
            ServePlan::PhpFrontController(plan) => plan,
            other => panic!("expected PHP front-controller plan, got {other:?}"),
        };
        let request = DynamicRequest {
            plan,
            method: Method::GET,
            version: Version::HTTP_11,
            authority: Some("example.test:443".parse().unwrap()),
            target_scheme: Some("https".parse().unwrap()),
            connection: Some(ConnectionMetadata::new(
                "127.0.0.1:43210".parse::<SocketAddr>().unwrap(),
                "127.0.0.1:443".parse::<SocketAddr>().unwrap(),
                true,
            )),
            uri: "/missing?name=ripht".to_string(),
            path: "/missing".to_string(),
            headers: HeaderMap::new(),
            body: Bytes::from(b"the body".to_vec()),
        };
        let received_at = request.body.as_ptr();

        let payload = project_request(request).unwrap();
        let encoded = serde_json::to_value(&payload).unwrap();

        assert_eq!(payload.bytes(), b"the body");
        assert_eq!(payload.bytes().as_ptr(), received_at, "the body was copied");

        assert_eq!(encoded["method"], "GET");
        assert_eq!(encoded["request_uri"], "/missing?name=ripht");
        assert_eq!(encoded["query_string"], "name=ripht");
        assert_eq!(encoded["script_name"], "/index.php");
        assert_eq!(encoded["target_scheme"], "https");
        assert_eq!(encoded["connection"]["tls"], true);
        assert!(encoded["development_server"].is_null());
    }

    #[test]
    fn a_development_frame_lets_links_leave_the_root_only_under_allow() {
        let directory = tempdir().unwrap();
        std::fs::create_dir(directory.path().join("public")).unwrap();
        std::fs::write(directory.path().join("public/index.php"), "<?php").unwrap();

        for (symlinks, links_leave_root) in [
            (crate::SymlinkPolicy::Allow, true),
            (crate::SymlinkPolicy::DenyEscape, false),
            (crate::SymlinkPolicy::Deny, false),
        ] {
            let config = ResolverConfig {
                mode: crate::ServeMode::DevelopmentServer,
                symlinks,
                ..ResolverConfig::default()
            };
            let resolver = ServeResolver::new(directory.path(), &config).unwrap();
            let ServePlan::PhpScriptFile(plan) = resolver.resolve(&ServeRequest::get("/")) else {
                panic!("expected the index script under {symlinks:?}");
            };
            let request = DynamicRequest {
                plan,
                method: Method::GET,
                version: Version::HTTP_11,
                authority: None,
                target_scheme: None,
                connection: None,
                uri: "/".to_string(),
                path: "/".to_string(),
                headers: HeaderMap::new(),
                body: Bytes::new(),
            };

            let encoded = serde_json::to_value(project_request(request).unwrap()).unwrap();
            assert_eq!(
                encoded["development_server"]["links_leave_root"], links_leave_root,
                "{symlinks:?}"
            );
            assert!(
                encoded["script_filename"]
                    .as_str()
                    .unwrap()
                    .ends_with("index.php"),
                "{symlinks:?}"
            );
        }
    }
}
