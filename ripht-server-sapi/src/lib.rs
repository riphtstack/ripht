#![warn(missing_docs)]

//! Worker-side conversion from Ripht's request frame to public SAPI types.

use std::path::{Path, PathBuf};

use http::header::{COOKIE, HOST};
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
    let headers = normalized_headers(frame.headers())?;
    let authority = effective_authority(frame, &headers)?;
    let connection = frame
        .connection()
        .ok_or(RequestMapError::MissingConnectionMetadata)?;
    let request = Request::builder().method(method).uri(uri).body(())?;
    let (mut parts, ()) = request.into_parts();
    parts.headers = headers;

    let server_port = authority
        .as_ref()
        .and_then(http::uri::Authority::port_u16)
        .unwrap_or_else(|| connection.local_addr().port());
    let server_name = authority.as_ref().map_or_else(
        || connection.local_addr().ip().to_string(),
        |value| value.host().to_string(),
    );
    let mut request = WebRequest::from_http_parts(parts, frame.body().to_vec())
        .with_uri(frame.request_uri())
        .with_script_name(frame.script_name())
        .with_document_root(document_root)
        .with_server_name(server_name)
        .with_server_port(server_port)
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

fn normalized_headers(headers: &[(String, Vec<u8>)]) -> Result<http::HeaderMap, RequestMapError> {
    let mut normalized = http::HeaderMap::with_capacity(headers.len());
    let mut cookies = Vec::new();
    let mut host_count = 0;
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())?;
        let value = HeaderValue::from_bytes(value)?;
        let text = value
            .to_str()
            .map_err(|_| RequestMapError::NonTextHeader(name.clone()))?;
        if name == HOST {
            host_count += 1;
            if host_count > 1 {
                return Err(RequestMapError::AmbiguousHost);
            }
            normalized.append(name, value);
        } else if name == COOKIE {
            cookies.push(text.to_string());
        } else {
            normalized.append(name, value);
        }
    }
    if !cookies.is_empty() {
        normalized.insert(COOKIE, HeaderValue::from_str(&cookies.join("; "))?);
    }

    Ok(normalized)
}

fn effective_authority(
    frame: &PhpRequestFrame,
    headers: &http::HeaderMap,
) -> Result<Option<http::uri::Authority>, RequestMapError> {
    if let Some(authority) = frame.authority() {
        return authority
            .parse()
            .map(Some)
            .map_err(RequestMapError::Authority);
    }

    headers
        .get(HOST)
        .map(HeaderValue::to_str)
        .transpose()
        .map_err(|_| RequestMapError::NonTextHeader(HOST))?
        .map(str::parse)
        .transpose()
        .map_err(RequestMapError::Authority)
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
    /// More than one Host field was received.
    #[error("request contains more than one Host field")]
    AmbiguousHost,
    /// The effective request authority is invalid.
    #[error("invalid request authority: {0}")]
    Authority(http::uri::InvalidUri),
    /// Listener-observed socket metadata is required.
    #[error("request is missing listener connection metadata")]
    MissingConnectionMetadata,
    /// The document root cannot be resolved.
    #[error("document root cannot be resolved: {0}")]
    DocumentRoot(std::io::Error),
    /// The resolved document root is not a directory.
    #[error("document root is not a directory: {0}")]
    DocumentRootNotDirectory(PathBuf),
    /// The script cannot be resolved.
    #[error("script cannot be resolved: {0}")]
    Script(std::io::Error),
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

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{Value, json};
    use tempfile::tempdir;

    use super::*;

    fn frame_value(root: &Path, script: &Path) -> Value {
        json!({
            "version": 1,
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
        assert_eq!(server_var(&context, "SERVER_PORT"), Some("8080"));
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
            ["first", "second"]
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
    fn absolute_authority_wins_without_rewriting_the_received_host() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php").expect("PHP script");
        let mut value = frame_value(&root, &script);
        value["authority"] = json!("[::1]:8443");
        value["connection"] = json!({
            "remote_addr": "[2001:db8::1]:49152",
            "local_addr": "[::1]:443",
            "tls": true
        });
        let frame = serde_json::from_value(value).expect("request frame");

        let context = execution_context(&frame).expect("execution context");

        assert_eq!(server_var(&context, "SERVER_NAME"), Some("[::1]"));
        assert_eq!(server_var(&context, "SERVER_PORT"), Some("8443"));
        assert_eq!(server_var(&context, "HTTP_HOST"), Some("example.test:8080"));
        assert_eq!(server_var(&context, "REMOTE_ADDR"), Some("2001:db8::1"));
        assert_eq!(server_var(&context, "HTTPS"), Some("on"));
        assert_eq!(server_var(&context, "REQUEST_SCHEME"), Some("https"));

        let mut value = frame_value(&root, &script);
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .retain(|header| header[0] != "host");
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
        value["connection"] = Value::Null;
        let frame = serde_json::from_value(value).expect("request frame");
        assert!(matches!(
            execution_context(&frame),
            Err(RequestMapError::MissingConnectionMetadata)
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
