#![warn(missing_docs)]

//! Internal PHP worker process that speaks Ripht's host-to-worker protocol.
//!
//! **Internal crate:** `ripht-php-worker` is an implementation detail of Ripht
//! with no public stability guarantee. Application code should depend on the
//! `ripht` crate instead.
//!
//! # Why Ripht runs separate worker processes
//!
//! Ripht links PHP in non-ZTS mode (no thread safety), so one process runs one
//! PHP request at a time. To serve requests concurrently—the same way PHP-FPM
//! runs a pool of children—the host runs a pool of worker processes. Each
//! worker is the same executable re-launched with [`WORKER_ENV`] set, so a
//! deployment still ships a single binary.
//!
//! # Keeping PHP output out of the protocol pipe
//!
//! Protocol messages are length-prefixed frames, so a single stray byte from
//! PHP (`echo`, a C extension `printf`, or a startup warning) would corrupt
//! the stream permanently.
//!
//! - **On Unix**, the host sends request frames on inherited `stdin` (`fd 0`),
//!   reads response frames from inherited `stdout` (`fd 1`), and passes the
//!   application's real stdout on `fd 3` ([`WORKER_APPLICATION_STDOUT_FD`]).
//!   Before PHP boots, [`PhpWorker`] duplicates `fd 0` and `fd 1` onto private
//!   close-on-exec descriptors for protocol framing, points `fd 0` at
//!   `/dev/null`, moves `fd 3` onto `fd 1` for PHP's `STDOUT`, and leaves
//!   `fd 2` as PHP's `STDERR`.
//! - **On Windows**, the host passes dedicated named-pipe client handles in
//!   [`WORKER_CHANNEL_ENV`], so protocol frames never share `stdin`, `stdout`,
//!   or `stderr` with PHP.
//!
//! # Main components
//!
//! - [`PhpWorker`] runs the full worker lifecycle: descriptor setup, optional
//!   Unix template forking (shared OPcache across workers), handshake, request
//!   loop, and clean shutdown.
//! - [`execution_context`] validates an incoming [`PhpRequestFrame`] and turns
//!   it into a [`ripht_php_sapi::ExecutionContext`] ready for PHP.
//! - [`WorkerInput`] reads incoming requests, cancellation/deadline signals,
//!   trace updates, and host call replies on a background thread.
//! - [`WorkerResponseSession`] and [`WorkerResponseSink`] send PHP's headers,
//!   body chunks, flushes, traces, and completion reports back to the host.
//! - [`HostPort`] lets Rust native functions called from PHP ask the host for
//!   actions or invoke named host callbacks while a request is running.
//!
//! # Example
//!
//! ```rust,no_run
//! use ripht_php_sapi::Engine;
//! use ripht_php_worker::{PhpWorker, WorkerEngine, WorkerRuntimeIdentity, is_worker_process};
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     if is_worker_process() {
//!         PhpWorker::new(|_init: ()| -> Result<WorkerEngine, std::io::Error> {
//!             Engine::start().map_err(std::io::Error::other)?;
//!             let runtime = WorkerRuntimeIdentity::try_new("build-id", "8.5.14", Vec::new())
//!                 .map_err(std::io::Error::other)?;
//!             Ok(WorkerEngine::new(runtime))
//!         })
//!         .serve()?;
//!         return Ok(());
//!     }
//!
//!     Ok(())
//! }
//! ```

mod host_mailbox;
mod host_port;
#[cfg(unix)]
mod template;
mod threads;
mod worker;
mod worker_input;
mod worker_response;

use std::path::{Component, Path, PathBuf};

use http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, PROXY_AUTHORIZATION, TE,
    TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderName, HeaderValue, Method, Request, Uri};
use ripht_php_sapi::{ExecutionContext, ScriptRouter, WebRequest, WebRequestError};
use thiserror::Error;

pub use host_port::{
    DEFAULT_HOST_CALL_TIMEOUT, HostOutcome, HostPort, HostWriter, MAX_HOST_CALL_TIMEOUT,
};
pub use ripht_php_protocol::*;
pub use worker::{
    PhpWorker, WORKER_APPLICATION_STDOUT_FD, WORKER_ENV, WORKER_TOKEN, WorkerEngine, WorkerError,
    WorkerReporter, defer_shutdown_to, is_trace_observer_requested, is_worker_process,
    shutdown_host,
};
pub use worker_input::{
    CompletedRequest, TraceUpdate, WorkerExecution, WorkerInput, WorkerInputError,
};
pub use worker_response::{
    DEFAULT_RESPONSE_BUFFER_LIMIT, WorkerResponseError, WorkerResponseSession, WorkerResponseSink,
};

/// Validates a request frame and turns it into an [`ExecutionContext`] for PHP.
///
/// Checks the HTTP method, URI, version-specific header rules (`Host`,
/// authority, `Content-Length`, `Transfer-Encoding`, CGI header collisions),
/// and verifies that the target `.php` script resolves inside the document
/// root. When development-server metadata is attached, it matches `php -S`
/// conventions for `PHP_SELF`, `QUERY_STRING`, and router scripts.
///
/// # Security note
///
/// The worker canonicalizes and checks the script path against the document
/// root before execution. As with any path-based PHP SAPI, the deployed
/// application directory must not be writable by untrusted users while
/// requests are running.
///
/// # Errors
///
/// Returns [`RequestMapError`] when the frame violates HTTP rules, names a
/// missing or non-PHP script, escapes the document root, or is rejected by the
/// SAPI request builder. Call [`RequestMapError::classification`] to decide
/// whether to respond with HTTP `400` or `500`.
pub fn execution_context(mut frame: PhpRequestFrame) -> Result<ExecutionContext, RequestMapError> {
    frame.ensure_valid()?;

    let body = frame.take_body();
    let method = Method::from_bytes(frame.method().as_bytes())?;
    let uri = frame.request_uri().parse::<Uri>()?;
    let connection = frame
        .connection()
        .ok_or(RequestMapError::MissingConnectionMetadata)?;
    let projection = project_headers(&frame, body.len(), connection.is_tls())?;
    let development = frame.development_server();
    let router = development.and_then(|development| development.router.as_ref());
    let (document_root, script) = match router {
        // The router runs instead of the script, which php names as
        // `SCRIPT_FILENAME` when the path found one, and the router otherwise.
        Some(router) if !router.runs_script_on_decline => {
            let document_root = canonical_document_root(frame.document_root())?;
            let named = if router.target_found {
                frame.script_filename()
            } else {
                router.script.as_str()
            };
            let named = dunce::canonicalize(named).map_err(RequestMapError::Script)?;
            (document_root, named)
        }
        _ if development.is_some_and(|development| development.links_leave_root) => {
            linked_paths(frame.script_filename(), frame.document_root())?
        }
        _ => canonical_paths(frame.script_filename(), frame.document_root())?,
    };
    let request = Request::builder().method(method).uri(uri).body(())?;
    let (mut parts, ()) = request.into_parts();
    parts.headers = projection.headers;

    let server_name = development
        .and_then(|development| development.server_name.clone())
        .unwrap_or_else(|| {
            projection.authority.as_ref().map_or_else(
                || connection.local_addr().ip().to_string(),
                |value| value.host().to_string(),
            )
        });
    let mut request = WebRequest::from_http_parts(parts, body)
        .uri(frame.request_uri())
        .script_name(frame.script_name())
        .document_root(document_root)
        .server_name(server_name)
        .server_port(connection.local_addr().port())
        .server_addr(connection.local_addr().ip().to_string())
        .remote_addr(connection.remote_addr().ip().to_string())
        .remote_port(connection.remote_addr().port())
        .server_protocol(frame.protocol())
        .https(connection.is_tls());

    if !frame.path_info().is_empty() {
        request = request.path_info(frame.path_info());
    }

    let mut context = request.build(script).map_err(RequestMapError::Sapi)?;
    if development.is_some() {
        // php's development server names the path info in `PHP_SELF`, and
        // sets `QUERY_STRING` only for a request that has one.
        context = context.var(
            "PHP_SELF",
            format!("{}{}", frame.script_name(), frame.path_info()),
        );
        if frame.query_string().is_empty() {
            context = context.without_var("QUERY_STRING");
        }
    }
    if let Some(router) = router {
        context.router = Some(ScriptRouter {
            script: dunce::canonicalize(&router.script).map_err(RequestMapError::Script)?,
            runs_script_on_decline: router.runs_script_on_decline,
        });
    }
    Ok(context)
}

fn canonical_document_root(document_root: &str) -> Result<PathBuf, RequestMapError> {
    let root = dunce::canonicalize(document_root).map_err(RequestMapError::DocumentRoot)?;
    if !root.is_dir() {
        return Err(RequestMapError::DocumentRootNotDirectory(root));
    }
    Ok(root)
}

/// Canonicalizes the document root and confirms the target script is a `.php`
/// file inside it.
fn canonical_paths(
    script: &str,
    document_root: &str,
) -> Result<(PathBuf, PathBuf), RequestMapError> {
    let root = canonical_document_root(document_root)?;
    let script = dunce::canonicalize(script).map_err(RequestMapError::Script)?;
    if !script.is_file() || !has_php_extension(&script) {
        return Err(RequestMapError::InvalidScript(script));
    }
    if !script.starts_with(&root) {
        return Err(RequestMapError::ScriptOutsideDocumentRoot { script, root });
    }

    Ok((root, script))
}

/// Resolves a development-server script whose lexical path stays inside the
/// document root even if a symlink along the path points outside it.
///
/// Either name may carry the `.php` extension: `php -S` goes by the requested
/// one, and the host runs every link to a PHP file.
fn linked_paths(script: &str, document_root: &str) -> Result<(PathBuf, PathBuf), RequestMapError> {
    let root = canonical_document_root(document_root)?;
    let requested = Path::new(script);
    let under_root = requested.starts_with(document_root)
        && !requested
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir));
    if !under_root {
        return Err(RequestMapError::ScriptOutsideDocumentRoot {
            script: requested.to_path_buf(),
            root,
        });
    }
    let target = dunce::canonicalize(requested).map_err(RequestMapError::Script)?;
    if !target.is_file() || !(has_php_extension(requested) || has_php_extension(&target)) {
        return Err(RequestMapError::InvalidScript(target));
    }

    Ok((root, target))
}

struct HeaderProjection {
    headers: http::HeaderMap,
    authority: Option<http::uri::Authority>,
}

struct FieldLines {
    name: HeaderName,
    values: Vec<HeaderValue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpFlavor {
    Http09,
    Http10,
    Http11,
    Http2,
    Http3,
}

fn project_headers(
    frame: &PhpRequestFrame,
    body_length: usize,
    tls: bool,
) -> Result<HeaderProjection, RequestMapError> {
    let fields = field_lines(frame.headers())?;
    let flavor = http_flavor(frame.protocol());
    let authority = request_authority(frame, &fields, flavor, tls)?;
    let excluded = excluded_headers(&fields, flavor)?;
    ensure_no_cgi_collisions(&fields, &excluded)?;

    let mut headers = http::HeaderMap::with_capacity(fields.len());
    for field in fields {
        if excluded.contains(&field.name) || field.name == HOST {
            continue;
        }

        if field.name == CONTENT_LENGTH {
            ensure_content_length(&field.values, body_length)?;
            headers.insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&body_length.to_string())?,
            );
            continue;
        }

        if matches!(
            field.name,
            CONTENT_TYPE | AUTHORIZATION | PROXY_AUTHORIZATION
        ) && field.values.len() != 1
        {
            return Err(RequestMapError::AmbiguousSingletonHeader(field.name));
        }
        for value in field.values {
            headers.append(&field.name, value);
        }
    }

    if let Some(authority) = &authority {
        headers.insert(HOST, HeaderValue::from_str(authority.as_str())?);
    }

    Ok(HeaderProjection { headers, authority })
}

fn http_flavor(protocol: &str) -> HttpFlavor {
    match protocol {
        "HTTP/0.9" => HttpFlavor::Http09,
        "HTTP/1.0" => HttpFlavor::Http10,
        "HTTP/1.1" => HttpFlavor::Http11,
        "HTTP/2.0" => HttpFlavor::Http2,
        "HTTP/3.0" => HttpFlavor::Http3,
        _ => unreachable!("validated request protocol"),
    }
}

fn request_authority(
    frame: &PhpRequestFrame,
    fields: &[FieldLines],
    flavor: HttpFlavor,
    tls: bool,
) -> Result<Option<http::uri::Authority>, RequestMapError> {
    let target_authority = target_authority(frame.authority())?;

    let authority = match flavor {
        HttpFlavor::Http11 => {
            let received_authority = host_authority(field(fields, &HOST))?;
            let received_authority = received_authority.ok_or(RequestMapError::MissingHost)?;
            target_authority.clone().or(Some(received_authority))
        }
        HttpFlavor::Http2 => {
            let target = target_authority
                .as_ref()
                .ok_or(RequestMapError::MissingAuthority)?;
            let received_authority = host_authority(field(fields, &HOST))?;
            ensure_authority_matches(target, received_authority.as_ref(), frame.target_scheme())?;
            Some(target.clone())
        }
        HttpFlavor::Http3 => {
            let received_authority = host_authority(field(fields, &HOST))?;
            let authority = target_authority
                .clone()
                .or(received_authority.clone())
                .ok_or(RequestMapError::MissingAuthorityOrHost)?;
            if let Some(target) = &target_authority {
                ensure_authority_matches(
                    target,
                    received_authority.as_ref(),
                    frame.target_scheme(),
                )?;
            }
            Some(authority)
        }
        HttpFlavor::Http09 | HttpFlavor::Http10 => {
            if target_authority.is_some() {
                target_authority.clone()
            } else {
                host_authority(field(fields, &HOST))?
            }
        }
    };

    ensure_scheme(
        flavor,
        frame.target_scheme(),
        target_authority.as_ref(),
        tls,
    )?;

    Ok(authority)
}

fn target_authority(
    authority: Option<&str>,
) -> Result<Option<http::uri::Authority>, RequestMapError> {
    let Some(authority) = authority else {
        return Ok(None);
    };
    if authority.is_empty() {
        return Err(RequestMapError::EmptyAuthority);
    }

    authority
        .parse()
        .map(Some)
        .map_err(RequestMapError::Authority)
}

fn ensure_authority_matches(
    target: &http::uri::Authority,
    received: Option<&http::uri::Authority>,
    scheme: Option<&str>,
) -> Result<(), RequestMapError> {
    if received.is_some_and(|received| !same_authority(target, received, scheme)) {
        return Err(RequestMapError::AuthorityHostMismatch);
    }

    Ok(())
}

fn ensure_scheme(
    flavor: HttpFlavor,
    scheme: Option<&str>,
    target_authority: Option<&http::uri::Authority>,
    tls: bool,
) -> Result<(), RequestMapError> {
    match flavor {
        HttpFlavor::Http3 => match (scheme, tls) {
            (None, _) => Err(RequestMapError::MissingTargetScheme),
            (Some("http"), _) => Err(RequestMapError::UnsupportedHttp3Scheme),
            (Some("https"), false) => Err(RequestMapError::Http3RequiresTls),
            (Some("https"), true) => Ok(()),
            (Some(_), _) => Err(RequestMapError::InvalidTargetScheme),
        },
        HttpFlavor::Http2 => match (scheme, tls) {
            (None, _) => Err(RequestMapError::MissingTargetScheme),
            (Some("http"), false) | (Some("https"), true) => Ok(()),
            (Some("http" | "https"), _) => Err(RequestMapError::TargetSchemeMismatch),
            (Some(_), _) => Err(RequestMapError::InvalidTargetScheme),
        },
        HttpFlavor::Http09 | HttpFlavor::Http10 | HttpFlavor::Http11 => {
            match (scheme, target_authority, tls) {
                (None, None, _) => Ok(()),
                (None, Some(_), _) => Err(RequestMapError::MissingTargetScheme),
                (Some("http"), Some(_), false) | (Some("https"), Some(_), true) => Ok(()),
                (Some("http" | "https"), Some(_), _) => Err(RequestMapError::TargetSchemeMismatch),
                (Some(_), _, _) => Err(RequestMapError::InvalidTargetScheme),
            }
        }
    }
}

fn field_lines(headers: &[(String, Vec<u8>)]) -> Result<Vec<FieldLines>, RequestMapError> {
    let mut fields: Vec<FieldLines> = Vec::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())?;
        let value = HeaderValue::from_bytes(value)?;

        if let Some(field) = fields.iter_mut().find(|field| field.name == name) {
            field.values.push(value);
        } else {
            fields.push(FieldLines {
                name,
                values: vec![value],
            });
        }
    }

    Ok(fields)
}

fn host_authority(
    host: Option<&FieldLines>,
) -> Result<Option<http::uri::Authority>, RequestMapError> {
    let Some(host) = host else {
        return Ok(None);
    };
    if host.values.len() != 1 {
        return Err(RequestMapError::AmbiguousHost);
    }
    if host.values[0].is_empty() {
        return Err(RequestMapError::EmptyAuthority);
    }

    http::uri::Authority::try_from(host.values[0].as_bytes())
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

fn excluded_headers(
    fields: &[FieldLines],
    flavor: HttpFlavor,
) -> Result<Vec<HeaderName>, RequestMapError> {
    let proxy_connection = HeaderName::from_static("proxy-connection");
    let keep_alive = HeaderName::from_static("keep-alive");

    if matches!(flavor, HttpFlavor::Http2 | HttpFlavor::Http3) {
        for name in [
            &CONNECTION,
            &proxy_connection,
            &keep_alive,
            &TRANSFER_ENCODING,
            &UPGRADE,
        ] {
            if field(fields, name).is_some() {
                return Err(RequestMapError::ForbiddenConnectionHeader(name.clone()));
            }
        }

        if let Some(te) = field(fields, &TE)
            && !only_trailers(&te.values)
        {
            return Err(RequestMapError::InvalidTeHeader);
        }
        if field(fields, &TRAILER).is_some() {
            return Err(RequestMapError::DeclaredRequestTrailers);
        }

        return Ok(vec![TE]);
    }

    if field(fields, &TRAILER).is_some() {
        return Err(RequestMapError::DeclaredRequestTrailers);
    }

    let transfer_encoding = field(fields, &TRANSFER_ENCODING);
    match flavor {
        HttpFlavor::Http09 | HttpFlavor::Http10 if transfer_encoding.is_some() => {
            return Err(RequestMapError::InvalidTransferEncoding);
        }
        HttpFlavor::Http11 => {
            if transfer_encoding.is_some() && field(fields, &CONTENT_LENGTH).is_some() {
                return Err(RequestMapError::AmbiguousTransferFraming);
            }
            if let Some(transfer_encoding) = transfer_encoding
                && (transfer_encoding.values.len() != 1
                    || !transfer_encoding.values[0]
                        .as_bytes()
                        .trim_ascii()
                        .eq_ignore_ascii_case(b"chunked"))
            {
                return Err(RequestMapError::InvalidTransferEncoding);
            }
        }
        HttpFlavor::Http09 | HttpFlavor::Http10 => {}
        HttpFlavor::Http2 | HttpFlavor::Http3 => unreachable!("handled modern HTTP flavor"),
    }

    let mut excluded = vec![
        CONNECTION,
        TE,
        TRANSFER_ENCODING,
        UPGRADE,
        proxy_connection,
        keep_alive,
    ];

    if let Some(connection) = field(fields, &CONNECTION) {
        for option in list_members(&connection.values).filter(|option| !option.is_empty()) {
            let option = HeaderName::from_bytes(option).map_err(|_| {
                RequestMapError::InvalidConnectionOption(
                    String::from_utf8_lossy(option).into_owned(),
                )
            })?;
            if is_protected_connection_option(&option) {
                return Err(RequestMapError::ProtectedConnectionOption(option));
            }
            excluded.push(option);
        }
    }

    Ok(excluded)
}

/// The comma-separated members of a list field, over all its lines. Some may
/// be empty, which RFC 9110 (section 5.6.1.2) has a recipient ignore.
fn list_members(values: &[HeaderValue]) -> impl Iterator<Item = &[u8]> {
    values
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .map(<[u8]>::trim_ascii)
}

fn only_trailers(values: &[HeaderValue]) -> bool {
    list_members(values).all(|member| member.is_empty() || member.eq_ignore_ascii_case(b"trailers"))
}

fn is_protected_connection_option(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "content-length"
            | "content-type"
            | "cookie"
            | "authorization"
            | "proxy-authorization"
    )
}

fn ensure_no_cgi_collisions(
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
    let name = name.as_str().to_ascii_uppercase().replace('-', "_");
    match name.as_str() {
        "CONTENT_LENGTH" | "CONTENT_TYPE" => name,
        _ => format!("HTTP_{name}"),
    }
}

fn ensure_content_length(
    values: &[HeaderValue],
    body_length: usize,
) -> Result<(), RequestMapError> {
    let mut declared = None;
    for member in list_members(values) {
        let length = std::str::from_utf8(member)
            .ok()
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|digits| digits.parse::<usize>().ok())
            .ok_or(RequestMapError::InvalidContentLength)?;
        if declared.is_some_and(|declared| declared != length) {
            return Err(RequestMapError::AmbiguousContentLength);
        }
        declared = Some(length);
    }

    if declared != Some(body_length) {
        return Err(RequestMapError::ContentLengthMismatch {
            declared: declared.unwrap_or_default(),
            actual: body_length,
        });
    }

    Ok(())
}

/// Failure while validating a [`PhpRequestFrame`] or converting it into an
/// [`ExecutionContext`].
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
    /// An HTTP/1.1 request omitted its required Host field.
    #[error("HTTP/1.1 request is missing its Host field")]
    MissingHost,
    /// More than one Host field was received.
    #[error("request contains more than one Host field")]
    AmbiguousHost,
    /// HTTP/2 or HTTP/3 authority disagrees with the Host field.
    #[error("request authority and Host field disagree")]
    AuthorityHostMismatch,
    /// HTTP/2 omitted its required request authority.
    #[error("HTTP/2 request is missing authority")]
    MissingAuthority,
    /// HTTP/3 omitted both request authority and Host.
    #[error("HTTP/3 request is missing both authority and Host")]
    MissingAuthorityOrHost,
    /// A request authority or Host field was empty.
    #[error("request authority cannot be empty")]
    EmptyAuthority,
    /// The effective request authority is invalid.
    #[error("invalid request authority: {0}")]
    Authority(http::uri::InvalidUri),
    /// A request requiring target scheme metadata omitted it.
    #[error("request is missing required target scheme metadata")]
    MissingTargetScheme,
    /// Target scheme metadata was unsupported for the request form.
    #[error("request-target scheme must be http or https")]
    InvalidTargetScheme,
    /// The target scheme disagrees with listener-observed TLS.
    #[error("request-target scheme disagrees with listener TLS")]
    TargetSchemeMismatch,
    /// Direct HTTP/3 origin handling does not support the target scheme.
    #[error("direct HTTP/3 requests require the https scheme")]
    UnsupportedHttp3Scheme,
    /// HTTP/3 connection metadata did not report TLS.
    #[error("HTTP/3 requests require a TLS connection")]
    Http3RequiresTls,
    /// HTTP/2 or HTTP/3 carried a forbidden connection-specific field.
    #[error("request protocol forbids connection-specific header `{0}`")]
    ForbiddenConnectionHeader(HeaderName),
    /// An HTTP/2 or HTTP/3 TE field contained a member other than `trailers`.
    #[error("HTTP/2 or HTTP/3 TE header must contain only `trailers`")]
    InvalidTeHeader,
    /// Request trailers were declared even though the host does not accept them.
    #[error("request trailers are not supported")]
    DeclaredRequestTrailers,
    /// HTTP/1.x transfer framing was unsupported or malformed.
    ///
    /// Decoded request bodies are already assembled by the host, so HTTP/1.1
    /// accepts only a single `chunked` coding and HTTP/1.0 forbids
    /// `Transfer-Encoding` altogether.
    #[error("request Transfer-Encoding is invalid")]
    InvalidTransferEncoding,
    /// Content-Length and Transfer-Encoding made request framing ambiguous.
    #[error("request contains both Content-Length and Transfer-Encoding")]
    AmbiguousTransferFraming,
    /// A Connection option was not a valid field-name token.
    #[error("request contains invalid Connection option `{0}`")]
    InvalidConnectionOption(String),
    /// A Connection option attempted to remove protected request metadata.
    #[error("Connection option cannot nominate protected header `{0}`")]
    ProtectedConnectionOption(HeaderName),
    /// A singleton request header was repeated.
    #[error("singleton request header `{0}` was repeated")]
    AmbiguousSingletonHeader(HeaderName),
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
        /// Script path: canonical, or as requested when links may leave the
        /// document root.
        script: PathBuf,
        /// Canonical document-root path.
        root: PathBuf,
    },
    /// The public SAPI request builder rejected the request.
    #[error(transparent)]
    Sapi(WebRequestError),
}

/// Whether a [`RequestMapError`] is the client's fault (`400`) or the
/// server's (`500`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestMapErrorClass {
    /// The request is malformed or cannot be represented without ambiguity.
    BadRequest,
    /// Server metadata, filesystem state, or PHP execution setup failed.
    Server,
}

impl RequestMapError {
    /// Classifies this error as a client error (`400`) or server error (`500`)
    /// so the worker can send an HTTP status instead of crashing.
    pub fn classification(&self) -> RequestMapErrorClass {
        match self {
            Self::Method(_)
            | Self::Uri(_)
            | Self::HeaderName(_)
            | Self::HeaderValue(_)
            | Self::MissingHost
            | Self::AmbiguousHost
            | Self::AuthorityHostMismatch
            | Self::MissingAuthority
            | Self::MissingAuthorityOrHost
            | Self::EmptyAuthority
            | Self::Authority(_)
            | Self::MissingTargetScheme
            | Self::InvalidTargetScheme
            | Self::TargetSchemeMismatch
            | Self::UnsupportedHttp3Scheme
            | Self::Http3RequiresTls
            | Self::ForbiddenConnectionHeader(_)
            | Self::InvalidTeHeader
            | Self::DeclaredRequestTrailers
            | Self::InvalidTransferEncoding
            | Self::AmbiguousTransferFraming
            | Self::InvalidConnectionOption(_)
            | Self::ProtectedConnectionOption(_)
            | Self::AmbiguousSingletonHeader(_)
            | Self::InvalidContentLength
            | Self::AmbiguousContentLength
            | Self::ContentLengthMismatch { .. }
            | Self::CgiHeaderNameCollision { .. }
            | Self::ReservedCgiHeaderName { .. } => RequestMapErrorClass::BadRequest,
            Self::Frame(error) if is_bad_request_frame_error(error) => {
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

fn is_bad_request_frame_error(error: &PhpRequestFrameError) -> bool {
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
            "version": ripht_php_protocol::PHP_REQUEST_FRAME_VERSION,
            "method": "PROPFIND",
            "protocol": "HTTP/1.1",
            "request_uri": "/users?active=1",
            "query_string": "active=1",
            "headers": [
                ["host", "example.test:8080"],
                ["cookie", "first=1"],
                ["cookie", "second=2"],
                ["x-feature", "first"],
                ["x-feature", "second"],
                ["content-type", "application/json"]
            ],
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

    pub(crate) fn frame(root: &Path, script: &Path) -> PhpRequestFrame {
        request_frame(&frame_value(root, script))
    }

    fn request_frame(value: &Value) -> PhpRequestFrame {
        ripht_php_protocol::decode_frame(value.to_string().as_bytes(), b"{}".to_vec())
            .expect("request frame")
    }

    fn add_header(value: &mut Value, name: &str, bytes: &[u8]) {
        let text: String = bytes.iter().copied().map(char::from).collect();

        value["headers"]
            .as_array_mut()
            .expect("headers")
            .push(json!([name, text]));
    }

    fn server_var<'a>(context: &'a ExecutionContext, name: &str) -> Option<&'a str> {
        context
            .server_vars()
            .find_map(|(key, value)| (key == name).then_some(value))
            .and_then(|value| std::str::from_utf8(value).ok())
    }

    #[test]
    fn an_unmappable_request_prints_its_cause_once() {
        let missing = || std::io::Error::other("missing");
        let invalid = || "http://[".parse::<http::Uri>().expect_err("no authority");

        for (cause, error) in [
            (
                "missing".to_owned(),
                RequestMapError::DocumentRoot(missing()),
            ),
            ("missing".to_owned(), RequestMapError::Script(missing())),
            (invalid().to_string(), RequestMapError::Authority(invalid())),
        ] {
            assert!(
                error.to_string().ends_with(&format!(": {cause}")),
                "{error}"
            );
            assert!(std::error::Error::source(&error).is_none(), "{error}");
        }
    }

    #[test]
    fn maps_a_development_server_request_and_its_router() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("Index.PHP");
        fs::write(&script, "<?php echo 'ok';").expect("PHP script");
        let router = temp.path().join("router.php");
        fs::write(&router, "<?php return false;").expect("router");
        let root_path = dunce::canonicalize(&root).unwrap();
        let router_path = dunce::canonicalize(&router).unwrap();

        let mut value = frame_value(&root, &script);
        value["development_server"] = json!({ "router": null, "links_leave_root": false });
        let context = execution_context(request_frame(&value)).expect("plain");
        // PHP registers the variables in order, so the last `PHP_SELF` is the one
        // the script sees.
        let php_self = context
            .server_vars()
            .filter(|(key, _)| *key == "PHP_SELF")
            .last()
            .map(|(_, value)| value);
        assert_eq!(php_self, Some(b"/index.php/users".as_slice()));
        assert_eq!(context.router, None);

        let mut value = frame_value(&root, &script);
        value["development_server"] = json!({ "links_leave_root": false, "router": {
            "script": router, "runs_script_on_decline": true, "target_found": true
        }});
        let context = execution_context(request_frame(&value)).expect("script");
        assert_eq!(context.script_path, dunce::canonicalize(&script).unwrap());
        assert_eq!(
            context.router,
            Some(ScriptRouter {
                script: router_path.clone(),
                runs_script_on_decline: true,
            })
        );

        // A router that hands on to a script still needs that script inside
        // the document root.
        let mut value = frame_value(&root, &router);
        value["development_server"] = json!({ "links_leave_root": false, "router": {
            "script": router, "runs_script_on_decline": true, "target_found": true
        }});
        assert!(matches!(
            execution_context(request_frame(&value)),
            Err(RequestMapError::ScriptOutsideDocumentRoot { .. })
        ));

        // Nothing found: the router is the script php names.
        let mut value = frame_value(&root, &root);
        value["development_server"] = json!({ "links_leave_root": false, "router": {
            "script": router, "runs_script_on_decline": false, "target_found": false
        }});
        let context = execution_context(request_frame(&value)).expect("router");
        assert_eq!(context.script_path, router_path);
        assert_eq!(server_var(&context, "DOCUMENT_ROOT"), root_path.to_str());
        assert_eq!(
            context
                .router
                .as_ref()
                .map(|router| router.runs_script_on_decline),
            Some(false)
        );
    }

    #[test]
    fn maps_frame_through_public_web_request_builder() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = root.join("index.php");
        fs::write(&script, "<?php echo 'ok';").expect("PHP script");

        let frame = frame(&root, &script);
        let received_at = frame.body().as_ptr();
        let context = execution_context(frame).expect("execution context");

        assert_eq!(context.input.as_ptr(), received_at, "the body was copied");
        for path in [
            context.script_path.to_str(),
            server_var(&context, "DOCUMENT_ROOT"),
        ] {
            assert!(
                path.is_some_and(|path| !path.starts_with(r"\\?\")),
                "{path:?}"
            );
        }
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
                .server_vars()
                .filter_map(|(name, value)| { (name == "HTTP_X_FEATURE").then_some(value) })
                .collect::<Vec<_>>(),
            [b"first, second"]
        );
        assert_eq!(
            server_var(&context, "SCRIPT_FILENAME"),
            Some(
                dunce::canonicalize(&script)
                    .expect("canonical script")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            server_var(&context, "DOCUMENT_ROOT"),
            Some(
                dunce::canonicalize(&root)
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
                    dunce::canonicalize(&root)
                        .expect("canonical root")
                        .display()
                )
                .as_str()
            )
        );
        assert_eq!(context.input, b"{}");
        assert!(context.env_vars.is_empty());
        assert_eq!(context.ini_overrides, []);
    }

    #[test]
    fn rejects_a_script_outside_the_document_root() {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        let script = temp.path().join("outside.php");
        fs::write(&script, "<?php").expect("PHP script");

        assert!(matches!(
            execution_context(frame(&root, &script)),
            Err(RequestMapError::ScriptOutsideDocumentRoot { .. })
        ));
    }

    /// `public/storage` links to `storage`, outside the document root.
    #[cfg(unix)]
    fn linked_storage() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempdir().expect("temporary app");
        let root = temp.path().join("public");
        fs::create_dir(&root).expect("public directory");
        fs::create_dir(temp.path().join("storage")).expect("storage directory");
        let target = temp.path().join("storage/run.php");
        fs::write(&target, "<?php").expect("PHP script");
        std::os::unix::fs::symlink("../storage", root.join("storage")).expect("storage link");
        let root = dunce::canonicalize(&root).expect("canonical root");
        (
            temp,
            root,
            dunce::canonicalize(&target).expect("canonical script"),
        )
    }

    #[cfg(unix)]
    fn development_frame(root: &Path, script: &Path, links_leave_root: bool) -> PhpRequestFrame {
        let mut value = frame_value(root, script);
        value["development_server"] = json!({
            "router": null, "links_leave_root": links_leave_root
        });
        request_frame(&value)
    }

    #[cfg(unix)]
    #[test]
    fn a_development_frame_whose_links_leave_the_root_needs_its_path_under_the_root_as_written() {
        let (temp, root, target) = linked_storage();

        let context = execution_context(development_frame(
            &root,
            &root.join("storage/run.php"),
            true,
        ))
        .expect("a script through a link under the root");
        assert_eq!(context.script_path, target);

        // Either the link's name or the file it leads to is a `.php` one.
        fs::write(temp.path().join("storage/run.inc"), "<?php").expect("include");
        for (link, target, runs) in [
            ("page.txt", "../storage/run.php", true),
            ("page.php", "../storage/run.inc", true),
            ("page.inc", "../storage/run.inc", false),
        ] {
            let script = root.join(link);
            std::os::unix::fs::symlink(target, &script).expect("file link");
            let mapped = execution_context(development_frame(&root, &script, true));
            assert_eq!(mapped.is_ok(), runs, "{link}: {mapped:?}");
        }

        for script in [
            root.join("storage/../storage/run.php"),
            root.join("../storage/run.php"),
            temp.path().join("storage/run.php"),
        ] {
            assert!(
                matches!(
                    execution_context(development_frame(&root, &script, true)),
                    Err(RequestMapError::ScriptOutsideDocumentRoot { .. })
                ),
                "{}",
                script.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_script_through_a_link_out_of_the_root_is_refused_unless_the_frame_allows_it() {
        let (_temp, root, _) = linked_storage();
        let script = root.join("storage/run.php");

        assert!(matches!(
            execution_context(frame(&root, &script)),
            Err(RequestMapError::ScriptOutsideDocumentRoot { .. })
        ));
        assert!(matches!(
            execution_context(development_frame(&root, &script, false)),
            Err(RequestMapError::ScriptOutsideDocumentRoot { .. })
        ));
    }

    /// A change to a request before the worker reads it.
    type Change = fn(&mut Value);

    /// An application whose document root holds `index.php`.
    struct App {
        _temp: tempfile::TempDir,
        root: PathBuf,
        script: PathBuf,
    }

    impl App {
        fn new() -> Self {
            let temp = tempdir().expect("temporary app");
            let root = temp.path().join("public");
            fs::create_dir(&root).expect("public directory");
            let script = root.join("index.php");
            fs::write(&script, "<?php").expect("PHP script");

            Self {
                _temp: temp,
                root,
                script,
            }
        }

        fn map(
            &self,
            change: impl FnOnce(&mut Value),
        ) -> Result<ExecutionContext, RequestMapError> {
            let mut value = frame_value(&self.root, &self.script);
            change(&mut value);

            execution_context(request_frame(&value))
        }

        #[track_caller]
        fn assert_refused(&self, change: impl FnOnce(&mut Value), expected: &RequestMapError) {
            let refused = self.map(change).expect_err(&expected.to_string());

            assert_eq!(refused.to_string(), expected.to_string());
        }
    }

    fn remove_header(value: &mut Value, name: &str) {
        value["headers"]
            .as_array_mut()
            .expect("headers")
            .retain(|header| header[0] != name);
    }

    fn http2(value: &mut Value) {
        value["protocol"] = json!("HTTP/2.0");
        value["authority"] = json!("example.test:8080");
        value["target_scheme"] = json!("http");
    }

    fn http3(value: &mut Value) {
        value["protocol"] = json!("HTTP/3.0");
        value["authority"] = json!("example.test:8080");
        value["target_scheme"] = json!("https");
        value["connection"]["tls"] = json!(true);
    }

    #[test]
    fn an_absolute_target_on_tls_names_the_server_php_sees() {
        let context = App::new()
            .map(|value| {
                value["authority"] = json!("[::1]:8443");
                value["target_scheme"] = json!("https");
                value["connection"] = json!({
                    "remote_addr": "[2001:db8::1]:49152",
                    "local_addr": "[::1]:443",
                    "tls": true
                });
            })
            .expect("execution context");

        for (name, value) in [
            ("SERVER_NAME", "[::1]"),
            ("SERVER_PORT", "443"),
            ("HTTP_HOST", "[::1]:8443"),
            ("REMOTE_ADDR", "2001:db8::1"),
            ("HTTPS", "on"),
            ("REQUEST_SCHEME", "https"),
        ] {
            assert_eq!(server_var(&context, name), Some(value), "{name}");
        }
    }

    #[test]
    fn the_authority_or_the_host_field_becomes_http_host() {
        let app = App::new();
        let cases: [(Change, Option<&str>); 6] = [
            (
                |value| {
                    http2(value);
                    value["authority"] = json!("example.test");
                    value["headers"][0][1] = json!("example.test:80");
                },
                Some("example.test"),
            ),
            (
                |value| {
                    http2(value);
                    remove_header(value, "host");
                },
                Some("example.test:8080"),
            ),
            (
                |value| {
                    http3(value);
                    value["authority"] = Value::Null;
                },
                Some("example.test:8080"),
            ),
            (
                |value| {
                    http3(value);
                    remove_header(value, "host");
                },
                Some("example.test:8080"),
            ),
            (
                |value| {
                    value["protocol"] = json!("HTTP/1.0");
                    value["authority"] = json!("target.test");
                    value["target_scheme"] = json!("http");
                    value["headers"][0][1] = json!("bad host");
                },
                Some("target.test"),
            ),
            (
                |value| {
                    value["protocol"] = json!("HTTP/1.0");
                    remove_header(value, "host");
                },
                None,
            ),
        ];

        for (index, (change, host)) in cases.into_iter().enumerate() {
            let context = app.map(change).expect("execution context");

            assert_eq!(server_var(&context, "HTTP_HOST"), host, "case {index}");
            if host.is_none() {
                assert_eq!(server_var(&context, "SERVER_NAME"), Some("127.0.0.1"));
            }
        }
    }

    #[test]
    fn header_values_reach_php_byte_for_byte() {
        let context = App::new()
            .map(|value| {
                value["headers"][5][1] = json!("not a media type; \u{e9}");
                for (name, bytes) in [
                    ("x-binary", b"\xff".as_slice()),
                    ("cookie", "city=Orléans".as_bytes()),
                    ("authorization", b"Basic \xe9"),
                ] {
                    add_header(value, name, bytes);
                }
            })
            .expect("execution context");

        for expected in [
            ("CONTENT_TYPE", b"not a media type; \xe9".as_slice()),
            ("HTTP_X_BINARY", b"\xff"),
            ("HTTP_COOKIE", "first=1; second=2; city=Orléans".as_bytes()),
            ("HTTP_AUTHORIZATION", b"Basic \xe9"),
        ] {
            assert!(
                context.server_vars().any(|variable| variable == expected),
                "{}",
                expected.0
            );
        }
    }

    #[test]
    fn a_request_without_one_clear_authority_is_refused() {
        let app = App::new();
        let cases: [(Change, RequestMapError); 13] = [
            (
                |value| add_header(value, "host", b"other"),
                RequestMapError::AmbiguousHost,
            ),
            (
                |value| {
                    value["authority"] = json!("example.test");
                    value["target_scheme"] = json!("http");
                    remove_header(value, "host");
                },
                RequestMapError::MissingHost,
            ),
            (
                |value| value["headers"][0][1] = json!(""),
                RequestMapError::EmptyAuthority,
            ),
            (
                |value| value["connection"] = Value::Null,
                RequestMapError::MissingConnectionMetadata,
            ),
            (
                |value| {
                    http2(value);
                    value["authority"] = Value::Null;
                },
                RequestMapError::MissingAuthority,
            ),
            (
                |value| {
                    http2(value);
                    value["authority"] = json!("other.test");
                },
                RequestMapError::AuthorityHostMismatch,
            ),
            (
                |value| {
                    http2(value);
                    value["target_scheme"] = json!("https");
                },
                RequestMapError::TargetSchemeMismatch,
            ),
            (
                |value| {
                    http3(value);
                    value["authority"] = Value::Null;
                    remove_header(value, "host");
                },
                RequestMapError::MissingAuthorityOrHost,
            ),
            (
                |value| {
                    http3(value);
                    value["authority"] = json!("other.test");
                },
                RequestMapError::AuthorityHostMismatch,
            ),
            (
                |value| {
                    http3(value);
                    value["authority"] = json!("");
                },
                RequestMapError::EmptyAuthority,
            ),
            (
                |value| {
                    http3(value);
                    value["target_scheme"] = json!("http");
                },
                RequestMapError::UnsupportedHttp3Scheme,
            ),
            (
                |value| {
                    http3(value);
                    value["target_scheme"] = Value::Null;
                },
                RequestMapError::MissingTargetScheme,
            ),
            (
                |value| {
                    http3(value);
                    value["connection"]["tls"] = json!(false);
                },
                RequestMapError::Http3RequiresTls,
            ),
        ];

        for (change, expected) in cases {
            app.assert_refused(change, &expected);
        }
    }

    #[test]
    fn headers_that_would_share_a_cgi_variable_are_refused() {
        let app = App::new();

        for (name, bytes, first) in [
            ("x_feature", b"collide".as_slice(), "x-feature"),
            ("content_type", b"text/plain", "content-type"),
        ] {
            app.assert_refused(
                |value| add_header(value, name, bytes),
                &RequestMapError::CgiHeaderNameCollision {
                    variable: cgi_name(&HeaderName::from_static(first)),
                    first: HeaderName::from_static(first),
                    second: HeaderName::from_static(name),
                },
            );
        }
        app.assert_refused(
            |value| add_header(value, "content_length", b"2"),
            &RequestMapError::ReservedCgiHeaderName {
                variable: "CONTENT_LENGTH".to_string(),
                field: HeaderName::from_static("content_length"),
            },
        );
    }

    #[test]
    fn a_repeated_singleton_header_is_refused() {
        let app = App::new();

        for name in [AUTHORIZATION, PROXY_AUTHORIZATION, CONTENT_TYPE] {
            app.assert_refused(
                |value| {
                    add_header(value, name.as_str(), b"one");
                    add_header(value, name.as_str(), b"two");
                },
                &RequestMapError::AmbiguousSingletonHeader(name.clone()),
            );
        }
    }

    #[test]
    fn hop_by_hop_headers_stay_out_of_php() {
        let app = App::new();
        let context = app
            .map(|value| {
                add_header(value, "connection", b"close, keep-alive, upgrade, x-remove");
                add_header(value, "keep-alive", b"timeout=5");
                add_header(value, "upgrade", b"websocket");
                add_header(value, "x-remove", b"secret");
                add_header(value, "te", b"gzip");
                add_header(value, "transfer-encoding", b" Chunked \t");
                add_header(value, "authorization", b"Bearer one");
            })
            .expect("permitted HTTP/1 connection options");

        for name in [
            "HTTP_CONNECTION",
            "HTTP_KEEP_ALIVE",
            "HTTP_UPGRADE",
            "HTTP_X_REMOVE",
            "HTTP_TE",
            "HTTP_TRANSFER_ENCODING",
        ] {
            assert_eq!(server_var(&context, name), None, "{name}");
        }
        assert_eq!(
            server_var(&context, "HTTP_AUTHORIZATION"),
            Some("Bearer one")
        );

        for protocol in [http2, http3] {
            for te in ["trailers", "Trailers, trailers", "trailers, ", ""] {
                let context = app
                    .map(|value| {
                        protocol(value);
                        add_header(value, "te", te.as_bytes());
                    })
                    .expect(te);

                assert_eq!(server_var(&context, "HTTP_TE"), None, "{te:?}");
            }
        }
        for connection in ["close,", ", x-remove ,, close", ""] {
            app.map(|value| add_header(value, "connection", connection.as_bytes()))
                .expect(connection);
        }
    }

    #[test]
    fn a_connection_option_may_not_remove_a_protected_header() {
        let app = App::new();

        for name in [
            HOST,
            CONTENT_LENGTH,
            CONTENT_TYPE,
            http::header::COOKIE,
            AUTHORIZATION,
            PROXY_AUTHORIZATION,
        ] {
            app.assert_refused(
                |value| add_header(value, "connection", name.as_str().as_bytes()),
                &RequestMapError::ProtectedConnectionOption(name.clone()),
            );
        }
        app.assert_refused(
            |value| add_header(value, "connection", b"bad option"),
            &RequestMapError::InvalidConnectionOption("bad option".to_string()),
        );
    }

    #[test]
    fn http_2_and_3_refuse_connection_headers() {
        let app = App::new();

        for protocol in [http2, http3] {
            for name in [
                "connection",
                "proxy-connection",
                "keep-alive",
                "transfer-encoding",
                "upgrade",
            ] {
                app.assert_refused(
                    |value| {
                        protocol(value);
                        add_header(value, name, b"close");
                    },
                    &RequestMapError::ForbiddenConnectionHeader(HeaderName::from_static(name)),
                );
            }
            for te in ["gzip", "trailers, gzip"] {
                app.assert_refused(
                    |value| {
                        protocol(value);
                        add_header(value, "te", te.as_bytes());
                    },
                    &RequestMapError::InvalidTeHeader,
                );
            }
        }
    }

    #[test]
    fn declared_request_trailers_are_refused_in_every_http_version() {
        let app = App::new();
        let versions: [Change; 5] = [
            |value| value["protocol"] = json!("HTTP/0.9"),
            |value| value["protocol"] = json!("HTTP/1.0"),
            |_| (),
            http2,
            http3,
        ];

        for version in versions {
            app.assert_refused(
                |value| {
                    version(value);
                    add_header(value, "trailer", b"digest");
                },
                &RequestMapError::DeclaredRequestTrailers,
            );
        }
    }

    #[test]
    fn only_one_chunked_coding_frames_an_http_1_1_body() {
        let app = App::new();

        for codings in [
            ["chunked", "chunked"].as_slice(),
            &["chunked, chunked"],
            &["gzip"],
            &["gzip, chunked"],
        ] {
            app.assert_refused(
                |value| {
                    for coding in codings {
                        add_header(value, "transfer-encoding", coding.as_bytes());
                    }
                },
                &RequestMapError::InvalidTransferEncoding,
            );
        }
        app.assert_refused(
            |value| {
                value["protocol"] = json!("HTTP/1.0");
                add_header(value, "transfer-encoding", b"chunked");
            },
            &RequestMapError::InvalidTransferEncoding,
        );
        app.assert_refused(
            |value| {
                add_header(value, "transfer-encoding", b"chunked");
                add_header(value, "content-length", b"2");
            },
            &RequestMapError::AmbiguousTransferFraming,
        );
    }

    #[test]
    fn the_content_length_has_to_be_the_length_of_the_body() {
        let app = App::new();

        for lengths in [["2"].as_slice(), &["2", "2"]] {
            let context = app
                .map(|value| {
                    for length in lengths {
                        add_header(value, "content-length", length.as_bytes());
                    }
                })
                .expect("the length of the body");

            assert_eq!(server_var(&context, "CONTENT_LENGTH"), Some("2"));
        }
        for (lengths, expected) in [
            (["two"].as_slice(), RequestMapError::InvalidContentLength),
            (&["2", "3"], RequestMapError::AmbiguousContentLength),
            (&["2, 3"], RequestMapError::AmbiguousContentLength),
            (
                &["3"],
                RequestMapError::ContentLengthMismatch {
                    declared: 3,
                    actual: 2,
                },
            ),
        ] {
            app.assert_refused(
                |value| {
                    for length in lengths {
                        add_header(value, "content-length", length.as_bytes());
                    }
                },
                &expected,
            );
        }
    }

    #[test]
    fn a_frame_whose_parts_disagree_is_refused() {
        App::new().assert_refused(
            |value| value["query_string"] = json!("different=1"),
            &RequestMapError::Frame(PhpRequestFrameError::InvalidRequestUri),
        );
    }

    #[test]
    fn php_sees_the_canonical_document_root() {
        let app = App::new();
        let root = dunce::canonicalize(&app.root).expect("canonical root");
        let alias = app.root.join("..").join("public");
        let context = app
            .map(|value| value["document_root"] = json!(alias))
            .expect("execution context");

        assert_eq!(server_var(&context, "DOCUMENT_ROOT"), root.to_str());
        assert_eq!(
            server_var(&context, "PATH_TRANSLATED"),
            Some(format!("{}/users", root.display()).as_str())
        );
    }

    #[test]
    fn a_script_that_is_not_php_or_a_root_that_is_a_file_is_refused() {
        let app = App::new();
        let text = app.root.join("index.txt");
        fs::write(&text, "not PHP").expect("text file");

        assert!(matches!(
            app.map(|value| value["script_filename"] = json!(text)),
            Err(RequestMapError::InvalidScript(_))
        ));
        assert!(matches!(
            app.map(|value| value["document_root"] = json!(app.script)),
            Err(RequestMapError::DocumentRootNotDirectory(_))
        ));
    }
}
