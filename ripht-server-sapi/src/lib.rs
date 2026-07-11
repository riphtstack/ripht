#![warn(missing_docs)]

//! Worker-side conversion from Ripht's request frame to public SAPI types.

use std::path::{Path, PathBuf};

use http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HOST, PROXY_AUTHORIZATION, TE,
    TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderName, HeaderValue, Method, Request, Uri};
use ripht_php_sapi::{ExecutionContext, WebRequest, WebRequestError};
use ripht_server::{PhpRequestFrame, PhpRequestFrameError};
use thiserror::Error;

/// Converts a validated worker frame into a PHP execution context.
///
/// The worker canonicalizes and rechecks the script against the document root.
/// As with PHP's path-based script API, the deployed application tree must not
/// be writable by untrusted principals while a request is executing.
pub fn execution_context(frame: &PhpRequestFrame) -> Result<ExecutionContext, RequestMapError> {
    frame.validate()?;

    let (document_root, script) = canonical_paths(frame.script_filename(), frame.document_root())?;
    let method = Method::from_bytes(frame.method().as_bytes())?;
    let uri = frame.request_uri().parse::<Uri>()?;
    let connection = frame
        .connection()
        .ok_or(RequestMapError::MissingConnectionMetadata)?;
    let projection = project_headers(frame, frame.body().len())?;
    validate_target_scheme(frame, connection.tls())?;
    let request = Request::builder().method(method).uri(uri).body(())?;
    let (mut parts, ()) = request.into_parts();
    parts.headers = projection.headers;

    let server_name = projection.authority.as_ref().map_or_else(
        || connection.local_addr().ip().to_string(),
        |value| value.host().to_string(),
    );
    let mut request = WebRequest::from_http_parts(parts, frame.body().to_vec())
        .with_uri(frame.request_uri())
        .with_script_name(frame.script_name())
        .with_document_root(document_root)
        .with_server_name(server_name)
        .with_server_port(connection.local_addr().port())
        .with_server_addr(connection.local_addr().ip().to_string())
        .with_remote_addr(connection.remote_addr().ip().to_string())
        .with_remote_port(connection.remote_addr().port())
        .with_server_protocol(frame.protocol())
        .with_https(connection.tls());

    if !frame.path_info().is_empty() {
        request = request.with_path_info(frame.path_info());
    }

    request.build(script).map_err(RequestMapError::Sapi)
}

fn canonical_paths(
    script: &str,
    document_root: &str,
) -> Result<(PathBuf, PathBuf), RequestMapError> {
    let root = Path::new(document_root)
        .canonicalize()
        .map_err(RequestMapError::DocumentRoot)?;
    if !root.is_dir() {
        return Err(RequestMapError::DocumentRootNotDirectory(root));
    }
    let script = Path::new(script)
        .canonicalize()
        .map_err(RequestMapError::Script)?;
    if !script.is_file() || script.extension().and_then(|value| value.to_str()) != Some("php") {
        return Err(RequestMapError::InvalidScript(script));
    }
    if !script.starts_with(&root) {
        return Err(RequestMapError::ScriptOutsideDocumentRoot { script, root });
    }

    Ok((root, script))
}

struct HeaderProjection {
    headers: http::HeaderMap,
    authority: Option<http::uri::Authority>,
}

struct FieldLines {
    name: HeaderName,
    values: Vec<String>,
}

fn project_headers(
    frame: &PhpRequestFrame,
    body_length: usize,
) -> Result<HeaderProjection, RequestMapError> {
    let fields = field_lines(frame.headers())?;
    let host = field(&fields, &HOST);
    let received_authority = received_authority(frame.protocol(), host)?;
    let target_authority = frame
        .authority()
        .map(str::parse)
        .transpose()
        .map_err(RequestMapError::Authority)?;

    if matches!(frame.protocol(), "HTTP/2.0" | "HTTP/3.0") {
        let target = target_authority
            .as_ref()
            .ok_or(RequestMapError::MissingAuthority)?;
        if let Some(received) = &received_authority
            && !same_authority(target, received, frame.target_scheme())
        {
            return Err(RequestMapError::AuthorityHostMismatch);
        }
    }

    let authority = target_authority.or(received_authority);
    let excluded = excluded_headers(&fields)?;
    reject_cgi_collisions(&fields, &excluded)?;

    let mut headers = http::HeaderMap::with_capacity(fields.len());
    for field in fields {
        if excluded.contains(&field.name) || field.name == HOST {
            continue;
        }

        if field.name == CONTENT_LENGTH {
            validate_content_length(&field.values, body_length)?;
            headers.insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&body_length.to_string())?,
            );
            continue;
        }

        let value = if field.name == CONTENT_TYPE {
            if field.values.len() != 1 {
                return Err(RequestMapError::AmbiguousSingletonHeader(field.name));
            }
            field.values[0]
                .parse::<mime::Mime>()
                .map_err(|_| RequestMapError::InvalidContentType)?;
            field.values[0].clone()
        } else if field.name == AUTHORIZATION || field.name == PROXY_AUTHORIZATION {
            if field.values.len() != 1 {
                return Err(RequestMapError::AmbiguousSingletonHeader(field.name));
            }
            field.values[0].clone()
        } else if field.name == COOKIE {
            field.values.join("; ")
        } else {
            field.values.join(", ")
        };

        headers.insert(field.name, HeaderValue::from_str(&value)?);
    }

    if let Some(authority) = &authority {
        headers.insert(HOST, HeaderValue::from_str(authority.as_str())?);
    }

    Ok(HeaderProjection { headers, authority })
}

fn validate_target_scheme(frame: &PhpRequestFrame, tls: bool) -> Result<(), RequestMapError> {
    match (frame.target_scheme(), frame.authority(), tls) {
        (Some("http"), Some(_), false) | (Some("https"), Some(_), true) => Ok(()),
        (Some("http" | "https"), Some(_), _) => Err(RequestMapError::TargetSchemeMismatch),
        (Some("http" | "https"), None, _) => Err(RequestMapError::InvalidTargetScheme),
        (Some(_), _, _) => Err(RequestMapError::InvalidTargetScheme),
        (None, Some(_), _) => Err(RequestMapError::MissingTargetScheme),
        (None, None, _) => Ok(()),
    }
}

fn field_lines(headers: &[(String, Vec<u8>)]) -> Result<Vec<FieldLines>, RequestMapError> {
    let mut fields: Vec<FieldLines> = Vec::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())?;
        let value = HeaderValue::from_bytes(value)?;
        let value = value
            .to_str()
            .map_err(|_| RequestMapError::NonTextHeader(name.clone()))?;

        if let Some(field) = fields.iter_mut().find(|field| field.name == name) {
            field.values.push(value.to_string());
        } else {
            fields.push(FieldLines {
                name,
                values: vec![value.to_string()],
            });
        }
    }

    Ok(fields)
}

fn received_authority(
    protocol: &str,
    host: Option<&FieldLines>,
) -> Result<Option<http::uri::Authority>, RequestMapError> {
    let Some(host) = host else {
        return if protocol == "HTTP/1.1" {
            Err(RequestMapError::MissingHost)
        } else {
            Ok(None)
        };
    };
    if host.values.len() != 1 {
        return Err(RequestMapError::AmbiguousHost);
    }

    host.values[0]
        .parse()
        .map(Some)
        .map_err(RequestMapError::Authority)
}

fn same_authority(
    left: &http::uri::Authority,
    right: &http::uri::Authority,
    scheme: Option<&str>,
) -> bool {
    left.host().eq_ignore_ascii_case(right.host())
        && authority_port(left, scheme) == authority_port(right, scheme)
}

fn authority_port(authority: &http::uri::Authority, scheme: Option<&str>) -> Option<u16> {
    authority.port_u16().or(match scheme {
        Some("http") => Some(80),
        Some("https") => Some(443),
        _ => None,
    })
}

fn field<'a>(fields: &'a [FieldLines], name: &HeaderName) -> Option<&'a FieldLines> {
    fields.iter().find(|field| field.name == name)
}

fn excluded_headers(fields: &[FieldLines]) -> Result<Vec<HeaderName>, RequestMapError> {
    let mut excluded = vec![
        CONNECTION,
        TE,
        TRAILER,
        TRANSFER_ENCODING,
        UPGRADE,
        HeaderName::from_static("proxy-connection"),
    ];

    if let Some(connection) = field(fields, &CONNECTION) {
        for value in &connection.values {
            for option in value.split(',').map(str::trim) {
                excluded.push(HeaderName::from_bytes(option.as_bytes())?);
            }
        }
    }

    Ok(excluded)
}

fn reject_cgi_collisions(
    fields: &[FieldLines],
    excluded: &[HeaderName],
) -> Result<(), RequestMapError> {
    let mut names: Vec<(String, HeaderName)> = Vec::new();
    for field in fields {
        if excluded.contains(&field.name) {
            continue;
        }

        let variable = cgi_name(&field.name);
        if let Some((_, first)) = names.iter().find(|(name, _)| name == &variable) {
            if first != field.name {
                return Err(RequestMapError::CgiHeaderNameCollision {
                    variable,
                    first: first.clone(),
                    second: field.name.clone(),
                });
            }
        } else if matches!(variable.as_str(), "CONTENT_LENGTH" | "CONTENT_TYPE")
            && field.name != CONTENT_LENGTH
            && field.name != CONTENT_TYPE
        {
            return Err(RequestMapError::ReservedCgiHeaderName {
                variable,
                field: field.name.clone(),
            });
        } else {
            names.push((variable, field.name.clone()));
        }
    }

    Ok(())
}

fn cgi_name(name: &HeaderName) -> String {
    let name = name.as_str().to_uppercase().replace('-', "_");
    match name.as_str() {
        "CONTENT_LENGTH" | "CONTENT_TYPE" => name,
        _ => format!("HTTP_{name}"),
    }
}

fn validate_content_length(values: &[String], body_length: usize) -> Result<(), RequestMapError> {
    let mut declared = None;
    for value in values {
        for member in value.split(',').map(str::trim) {
            if member.is_empty() || !member.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(RequestMapError::InvalidContentLength);
            }

            let length = member
                .parse::<usize>()
                .map_err(|_| RequestMapError::InvalidContentLength)?;
            if declared.is_some_and(|declared| declared != length) {
                return Err(RequestMapError::AmbiguousContentLength);
            }
            declared = Some(length);
        }
    }

    if declared != Some(body_length) {
        return Err(RequestMapError::ContentLengthMismatch {
            declared: declared.unwrap_or_default(),
            actual: body_length,
        });
    }

    Ok(())
}

/// Failure to validate or map a PHP request frame.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RequestMapError {
    /// The core request-frame schema is invalid.
    #[error(transparent)]
    Frame(#[from] PhpRequestFrameError),
    /// The HTTP method token is invalid.
    #[error(transparent)]
    Method(#[from] http::method::InvalidMethod),
    /// The request target is invalid.
    #[error(transparent)]
    Uri(#[from] http::uri::InvalidUri),
    /// An HTTP request could not be assembled.
    #[error(transparent)]
    Request(#[from] http::Error),
    /// A header name is invalid.
    #[error(transparent)]
    HeaderName(#[from] http::header::InvalidHeaderName),
    /// A header value is invalid.
    #[error(transparent)]
    HeaderValue(#[from] http::header::InvalidHeaderValue),
    /// A header cannot be represented as a CGI string.
    #[error("request header `{0}` is not valid text")]
    NonTextHeader(HeaderName),
    /// An HTTP/1.1 request omitted its required Host field.
    #[error("HTTP/1.1 request is missing its Host field")]
    MissingHost,
    /// More than one Host field was received.
    #[error("request contains more than one Host field")]
    AmbiguousHost,
    /// HTTP/2 or HTTP/3 authority disagrees with the Host field.
    #[error("request authority and Host field disagree")]
    AuthorityHostMismatch,
    /// HTTP/2 or HTTP/3 omitted its required request authority.
    #[error("HTTP/2 or HTTP/3 request is missing authority")]
    MissingAuthority,
    /// The effective request authority is invalid.
    #[error("invalid request authority: {0}")]
    Authority(#[source] http::uri::InvalidUri),
    /// An absolute-form target omitted its scheme.
    #[error("request-target authority is missing its scheme")]
    MissingTargetScheme,
    /// An absolute-form target used an unsupported scheme.
    #[error("request-target scheme must be http or https")]
    InvalidTargetScheme,
    /// The target scheme disagrees with listener-observed TLS.
    #[error("request-target scheme disagrees with listener TLS")]
    TargetSchemeMismatch,
    /// A singleton request header was repeated.
    #[error("singleton request header `{0}` was repeated")]
    AmbiguousSingletonHeader(HeaderName),
    /// A Content-Type field was not a valid media type.
    #[error("request Content-Type is invalid")]
    InvalidContentType,
    /// A Content-Length field was not a decimal length.
    #[error("request Content-Length is invalid")]
    InvalidContentLength,
    /// Repeated Content-Length values disagreed.
    #[error("request Content-Length values disagree")]
    AmbiguousContentLength,
    /// The declared Content-Length disagreed with the decoded body.
    #[error("request Content-Length {declared} does not match decoded body length {actual}")]
    ContentLengthMismatch {
        /// Length declared by the request.
        declared: usize,
        /// Decoded body length supplied to PHP.
        actual: usize,
    },
    /// Distinct request field names collapse to one CGI variable name.
    #[error("request headers `{first}` and `{second}` both map to CGI variable `{variable}`")]
    CgiHeaderNameCollision {
        /// CGI variable that would collide.
        variable: String,
        /// First received field name.
        first: HeaderName,
        /// Conflicting field name.
        second: HeaderName,
    },
    /// A request field aliases a reserved CGI content variable.
    #[error("request header `{field}` maps to reserved CGI variable `{variable}`")]
    ReservedCgiHeaderName {
        /// Reserved CGI variable name.
        variable: String,
        /// Received field name that aliases it.
        field: HeaderName,
    },
    /// Listener-observed socket metadata is required.
    #[error("request is missing listener connection metadata")]
    MissingConnectionMetadata,
    /// The document root cannot be resolved.
    #[error("document root cannot be resolved: {0}")]
    DocumentRoot(#[source] std::io::Error),
    /// The resolved document root is not a directory.
    #[error("document root is not a directory: {0}")]
    DocumentRootNotDirectory(PathBuf),
    /// The script cannot be resolved.
    #[error("script cannot be resolved: {0}")]
    Script(#[source] std::io::Error),
    /// The resolved script is not a PHP file.
    #[error("resolved script is not a PHP file: {0}")]
    InvalidScript(PathBuf),
    /// The resolved script escaped the document root.
    #[error("script `{script}` is outside document root `{root}`")]
    ScriptOutsideDocumentRoot {
        /// Canonical script path.
        script: PathBuf,
        /// Canonical document-root path.
        root: PathBuf,
    },
    /// The public SAPI request builder rejected the request.
    #[error(transparent)]
    Sapi(WebRequestError),
}

/// Whether a request-mapping failure belongs to the client or server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestMapErrorClass {
    /// The request is malformed or cannot be represented without ambiguity.
    BadRequest,
    /// Server metadata, filesystem state, or PHP execution setup failed.
    Server,
}

impl RequestMapError {
    /// Classifies the failure for an HTTP worker response.
    pub fn classification(&self) -> RequestMapErrorClass {
        match self {
            Self::Method(_)
            | Self::Uri(_)
            | Self::HeaderName(_)
            | Self::HeaderValue(_)
            | Self::NonTextHeader(_)
            | Self::MissingHost
            | Self::AmbiguousHost
            | Self::AuthorityHostMismatch
            | Self::MissingAuthority
            | Self::Authority(_)
            | Self::MissingTargetScheme
            | Self::InvalidTargetScheme
            | Self::TargetSchemeMismatch
            | Self::AmbiguousSingletonHeader(_)
            | Self::InvalidContentType
            | Self::InvalidContentLength
            | Self::AmbiguousContentLength
            | Self::ContentLengthMismatch { .. }
            | Self::CgiHeaderNameCollision { .. }
            | Self::ReservedCgiHeaderName { .. } => RequestMapErrorClass::BadRequest,
            Self::Frame(error) if frame_error_is_bad_request(error) => {
                RequestMapErrorClass::BadRequest
            }
            Self::Frame(_)
            | Self::Request(_)
            | Self::MissingConnectionMetadata
            | Self::DocumentRoot(_)
            | Self::DocumentRootNotDirectory(_)
            | Self::Script(_)
            | Self::InvalidScript(_)
            | Self::ScriptOutsideDocumentRoot { .. }
            | Self::Sapi(_) => RequestMapErrorClass::Server,
        }
    }
}

fn frame_error_is_bad_request(error: &PhpRequestFrameError) -> bool {
    matches!(
        error,
        PhpRequestFrameError::InvalidMethod
            | PhpRequestFrameError::InvalidRequestUri
            | PhpRequestFrameError::InvalidProtocol
            | PhpRequestFrameError::InvalidTargetScheme
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{Value, json};
    use tempfile::tempdir;

    use super::*;

    fn frame_value(root: &Path, script: &Path) -> Value {
        json!({
            "version": 2,
            "method": "PROPFIND",
            "protocol": "HTTP/1.1",
            "request_uri": "/users?active=1",
            "query_string": "active=1",
            "headers": [
                ["host", [101, 120, 97, 109, 112, 108, 101, 46, 116, 101, 115, 116, 58, 56, 48, 56, 48]],
                ["cookie", [102, 105, 114, 115, 116, 61, 49]],
                ["cookie", [115, 101, 99, 111, 110, 100, 61, 50]],
                ["x-feature", [102, 105, 114, 115, 116]],
                ["x-feature", [115, 101, 99, 111, 110, 100]],
                ["content-type", [97, 112, 112, 108, 105, 99, 97, 116, 105, 111, 110, 47, 106, 115, 111, 110]]
            ],
            "body": [123, 125],
            "script_filename": script,
            "script_name": "/index.php",
            "path_info": "/users",
            "document_root": root,
            "authority": null,
            "target_scheme": null,
            "connection": {
                "remote_addr": "127.0.0.1:49152",
                "local_addr": "127.0.0.1:9000",
                "tls": false
            }
        })
    }

    fn frame(root: &Path, script: &Path) -> PhpRequestFrame {
        serde_json::from_value(frame_value(root, script)).expect("request frame")
    }

    fn server_var<'a>(context: &'a ExecutionContext, name: &str) -> Option<&'a str> {
        context
            .server_vars
            .iter()
            .find_map(|(key, value)| (key == name).then_some(value.as_str()))
    }

    #[test]
    fn maps_frame_through_public_web_request_builder() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php echo 'ok';").expect("PHP script");

        let context = execution_context(&frame(&root, &script)).expect("execution context");

        assert_eq!(server_var(&context, "REQUEST_METHOD"), Some("PROPFIND"));
        assert_eq!(server_var(&context, "REQUEST_URI"), Some("/users?active=1"));
        assert_eq!(server_var(&context, "QUERY_STRING"), Some("active=1"));
        assert_eq!(server_var(&context, "SCRIPT_NAME"), Some("/index.php"));
        assert_eq!(server_var(&context, "PHP_SELF"), Some("/index.php"));
        assert_eq!(server_var(&context, "PATH_INFO"), Some("/users"));
        assert_eq!(
            server_var(&context, "HTTP_COOKIE"),
            Some("first=1; second=2")
        );
        assert_eq!(server_var(&context, "SERVER_NAME"), Some("example.test"));
        assert_eq!(server_var(&context, "SERVER_PORT"), Some("9000"));
        assert_eq!(server_var(&context, "SERVER_ADDR"), Some("127.0.0.1"));
        assert_eq!(server_var(&context, "REMOTE_ADDR"), Some("127.0.0.1"));
        assert_eq!(server_var(&context, "REMOTE_PORT"), Some("49152"));
        assert_eq!(server_var(&context, "SERVER_PROTOCOL"), Some("HTTP/1.1"));
        assert_eq!(server_var(&context, "HTTP_HOST"), Some("example.test:8080"));
        assert_eq!(server_var(&context, "REQUEST_SCHEME"), Some("http"));
        assert_eq!(server_var(&context, "HTTPS"), None);
        assert_eq!(
            server_var(&context, "CONTENT_TYPE"),
            Some("application/json")
        );
        assert_eq!(server_var(&context, "CONTENT_LENGTH"), Some("2"));
        assert_eq!(
            context
                .server_vars
                .iter()
                .filter_map(|(name, value)| {
                    (name == "HTTP_X_FEATURE").then_some(value.as_str())
                })
                .collect::<Vec<_>>(),
            ["first, second"]
        );
        assert_eq!(
            server_var(&context, "SCRIPT_FILENAME"),
            Some(
                script
                    .canonicalize()
                    .expect("canonical script")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            server_var(&context, "DOCUMENT_ROOT"),
            Some(
                root.canonicalize()
                    .expect("canonical root")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            server_var(&context, "PATH_TRANSLATED"),
            Some(
                format!(
                    "{}/users",
                    root.canonicalize().expect("canonical root").display()
                )
                .as_str()
            )
        );
        assert_eq!(context.input, b"{}");
        assert!(
            context
                .env_vars
                .iter()
                .all(|(name, _)| !name.starts_with("CONSUMER_"))
        );
        assert!(
            context
                .ini_overrides
                .iter()
                .all(|(name, _)| !name.starts_with("consumer."))
        );
    }

    #[test]
    fn rejects_a_script_outside_the_document_root() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = temp.path().join("outside.php");
        fs::write(&script, "<?php").expect("PHP script");

        assert!(matches!(
            execution_context(&frame(&root, &script)),
            Err(RequestMapError::ScriptOutsideDocumentRoot { .. })
        ));
    }

    #[test]
    fn absolute_authority_replaces_the_received_host() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php").expect("PHP script");
        let mut value = frame_value(&root, &script);
        value["authority"] = json!("[::1]:8443");
        value["target_scheme"] = json!("https");
        value["connection"] = json!({
            "remote_addr": "[2001:db8::1]:49152",
            "local_addr": "[::1]:443",
            "tls": true
        });
        let frame = serde_json::from_value(value).expect("request frame");

        let context = execution_context(&frame).expect("execution context");

        assert_eq!(server_var(&context, "SERVER_NAME"), Some("[::1]"));
        assert_eq!(server_var(&context, "SERVER_PORT"), Some("443"));
        assert_eq!(server_var(&context, "HTTP_HOST"), Some("[::1]:8443"));
        assert_eq!(server_var(&context, "REMOTE_ADDR"), Some("2001:db8::1"));
        assert_eq!(server_var(&context, "HTTPS"), Some("on"));
        assert_eq!(server_var(&context, "REQUEST_SCHEME"), Some("https"));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .retain(|header| header[0] != "host");
        value["protocol"] = json!("HTTP/1.0");
        let frame = serde_json::from_value(value).expect("request frame");
        let context = execution_context(&frame).expect("execution context");
        assert_eq!(server_var(&context, "SERVER_NAME"), Some("127.0.0.1"));
        assert_eq!(server_var(&context, "SERVER_PORT"), Some("9000"));
        assert_eq!(server_var(&context, "HTTP_HOST"), None);
    }

    #[test]
    fn rejects_invalid_headers_host_cardinality_and_missing_connection() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php").expect("PHP script");

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["x-binary", [255]]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::NonTextHeader(_))
        ));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["host", [111, 116, 104, 101, 114]]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::AmbiguousHost)
        ));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .retain(|header| header[0] != "host");
        value["authority"] = json!("example.test");
        value["target_scheme"] = json!("http");
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::MissingHost)
        ));

        let mut value = frame_value(&root, &script);
        value["connection"] = Value::Null;
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::MissingConnectionMetadata)
        ));
    }

    #[test]
    fn validates_target_scheme_and_http2_http3_authority() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php").expect("PHP script");

        let mut value = frame_value(&root, &script);
        value["protocol"] = json!("HTTP/2.0");
        value["authority"] = json!("example.test");
        value["target_scheme"] = json!("http");
        value["headers"][0][1] = json!([
            101, 120, 97, 109, 112, 108, 101, 46, 116, 101, 115, 116, 58, 56, 48
        ]);
        let frame = serde_json::from_value(value).expect("request frame");
        let context = execution_context(&frame).expect("equivalent HTTP/2 authority");
        assert_eq!(server_var(&context, "HTTP_HOST"), Some("example.test"));

        for protocol in ["HTTP/2.0", "HTTP/3.0"] {
            let mut value = frame_value(&root, &script);
            value["protocol"] = json!(protocol);
            value["authority"] = json!("example.test");
            value["target_scheme"] = json!("http");
            value["headers"]
                .as_array_mut()
                .expect("headers")
                .retain(|header| header[0] != "host");
            let frame = serde_json::from_value(value).expect("request frame");
            let context = execution_context(&frame).expect("authority-only request");
            assert_eq!(server_var(&context, "HTTP_HOST"), Some("example.test"));

            let mut value = frame_value(&root, &script);
            value["protocol"] = json!(protocol);
            value["target_scheme"] = json!("http");
            let frame = serde_json::from_value(value).expect("request frame");
            assert!(matches!(
                execution_context(&frame),
                Err(RequestMapError::MissingAuthority)
            ));

            let mut value = frame_value(&root, &script);
            value["protocol"] = json!(protocol);
            value["target_scheme"] = json!("http");
            value["headers"]
                .as_array_mut()
                .expect("headers")
                .retain(|header| header[0] != "host");
            let frame = serde_json::from_value(value).expect("request frame");
            assert!(matches!(
                execution_context(&frame),
                Err(RequestMapError::MissingAuthority)
            ));
        }

        let mut value = frame_value(&root, &script);
        value["protocol"] = json!("HTTP/2.0");
        value["authority"] = json!("other.test");
        value["target_scheme"] = json!("http");
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::AuthorityHostMismatch)
        ));

        let mut value = frame_value(&root, &script);
        value["authority"] = json!("example.test");
        value["target_scheme"] = json!("https");
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::TargetSchemeMismatch)
        ));
    }

    #[test]
    fn combines_fields_by_cgi_semantics_and_rejects_collisions() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php").expect("PHP script");

        let context = execution_context(&frame(&root, &script)).expect("execution context");
        assert_eq!(
            server_var(&context, "HTTP_X_FEATURE"),
            Some("first, second")
        );
        assert_eq!(
            server_var(&context, "HTTP_COOKIE"),
            Some("first=1; second=2")
        );

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["x_feature", [99, 111, 108, 108, 105, 100, 101]]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::CgiHeaderNameCollision { .. })
        ));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .retain(|header| header[0] != "content-type");
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["content_length", [50]]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::ReservedCgiHeaderName { .. })
        ));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!([
                "content_type",
                [116, 101, 120, 116, 47, 112, 108, 97, 105, 110]
            ]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::CgiHeaderNameCollision { .. })
        ));

        let mut value = frame_value(&root, &script);
        value["headers"].as_array_mut().expect("headers").extend([
            json!(["connection", [120, 45, 114, 101, 109, 111, 118, 101]]),
            json!(["x-remove", [115, 101, 99, 114, 101, 116]]),
            json!([
                "authorization",
                [66, 101, 97, 114, 101, 114, 32, 111, 110, 101]
            ]),
        ]);
        let frame = serde_json::from_value(value).expect("request frame");
        let context = execution_context(&frame).expect("filtered hop-by-hop header");
        assert_eq!(server_var(&context, "HTTP_CONNECTION"), None);
        assert_eq!(server_var(&context, "HTTP_X_REMOVE"), None);
        assert_eq!(
            server_var(&context, "HTTP_AUTHORIZATION"),
            Some("Bearer one")
        );

        let mut value = frame_value(&root, &script);
        value["headers"].as_array_mut().expect("headers").extend([
            json!([
                "authorization",
                [66, 101, 97, 114, 101, 114, 32, 111, 110, 101]
            ]),
            json!([
                "authorization",
                [66, 101, 97, 114, 101, 114, 32, 116, 119, 111]
            ]),
        ]);
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::AmbiguousSingletonHeader(name)) if name == AUTHORIZATION
        ));
    }

    #[test]
    fn validates_singleton_and_content_length_fields() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php").expect("PHP script");

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!([
                "content-type",
                [116, 101, 120, 116, 47, 112, 108, 97, 105, 110]
            ]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::AmbiguousSingletonHeader(name)) if name == CONTENT_TYPE
        ));

        let mut value = frame_value(&root, &script);
        value["headers"][5][1] = json!([
            110, 111, 116, 32, 97, 32, 109, 101, 100, 105, 97, 32, 116, 121, 112, 101
        ]);
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::InvalidContentType)
        ));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["content-length", [50]]));
        let frame = serde_json::from_value(value).expect("request frame");
        let context = execution_context(&frame).expect("matching content length");
        assert_eq!(server_var(&context, "CONTENT_LENGTH"), Some("2"));

        let mut value = frame_value(&root, &script);
        value["headers"].as_array_mut().expect("headers").extend([
            json!(["content-length", [50]]),
            json!(["content-length", [50]]),
        ]);
        let frame = serde_json::from_value(value).expect("request frame");
        let context = execution_context(&frame).expect("equal repeated content length");
        assert_eq!(server_var(&context, "CONTENT_LENGTH"), Some("2"));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["content-length", [116, 119, 111]]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::InvalidContentLength)
        ));

        let mut value = frame_value(&root, &script);
        value["headers"].as_array_mut().expect("headers").extend([
            json!(["content-length", [50]]),
            json!(["content-length", [51]]),
        ]);
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::AmbiguousContentLength)
        ));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["content-length", [50, 44, 32, 51]]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::AmbiguousContentLength)
        ));

        let mut value = frame_value(&root, &script);
        value["body"] = json!([]);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["content-length", [48]]));
        let frame = serde_json::from_value(value).expect("request frame");
        let context = execution_context(&frame).expect("zero content length");
        assert_eq!(server_var(&context, "CONTENT_LENGTH"), Some("0"));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!(["content-length", [51]]));
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::ContentLengthMismatch {
                declared: 3,
                actual: 2
            })
        ));
    }

    #[test]
    fn rejects_frame_drift_and_uses_canonical_document_root() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php").expect("PHP script");

        let mut value = frame_value(&root, &script);
        value["query_string"] = json!("different=1");
        let drift_frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&drift_frame),
            Err(RequestMapError::Frame(
                PhpRequestFrameError::InvalidRequestUri
            ))
        ));

        let alias = root.join("..").join("public");
        let frame = frame(&alias, &script);
        let context = execution_context(&frame).expect("execution context");
        assert_eq!(
            server_var(&context, "DOCUMENT_ROOT"),
            Some(
                root.canonicalize()
                    .expect("canonical root")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            server_var(&context, "PATH_TRANSLATED"),
            Some(
                format!(
                    "{}/users",
                    root.canonicalize().expect("canonical root").display()
                )
                .as_str()
            )
        );
    }

    #[test]
    fn rejects_non_php_scripts_and_non_directory_roots() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let text = root.join("index.txt");
        fs::write(&text, "not PHP").expect("text file");
        assert!(matches!(
            execution_context(&frame(&root, &text)),
            Err(RequestMapError::InvalidScript(_))
        ));

        let php = root.join("index.php");
        fs::write(&php, "<?php").expect("PHP script");
        assert!(matches!(
            execution_context(&frame(&php, &php)),
            Err(RequestMapError::DocumentRootNotDirectory(_))
        ));
    }
}
