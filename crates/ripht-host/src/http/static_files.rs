use super::*;

/// Filesystem error encountered before a static file response could start streaming.
#[derive(Debug)]
#[non_exhaustive]
pub enum StaticFileError {
    /// Opening the selected file failed (for example missing or permission denied).
    Open(io::Error),
    /// The blocking thread-pool task that opened the file panicked or was cancelled.
    OpenTask(tokio::task::JoinError),
    /// Reading file metadata (size and modification time) failed.
    Metadata(io::Error),
    /// Seeking to the requested `Range` byte offset failed.
    Seek(io::Error),
    /// The resolved path is no longer a regular file (for example replaced by a directory).
    NotAFile,
}

impl fmt::Display for StaticFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(error) => write!(formatter, "failed to open static file: {error}"),
            Self::OpenTask(error) => write!(formatter, "static file open task failed: {error}"),
            Self::Metadata(error) => write!(formatter, "failed to inspect static file: {error}"),
            Self::Seek(error) => write!(formatter, "failed to seek static file: {error}"),
            Self::NotAFile => formatter.write_str("static path is not a regular file"),
        }
    }
}

impl std::error::Error for StaticFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open(error) | Self::Metadata(error) | Self::Seek(error) => Some(error),
            Self::OpenTask(error) => Some(error),
            Self::NotAFile => None,
        }
    }
}

impl StaticFileError {
    pub(super) fn is_server_failure(&self) -> bool {
        match self {
            Self::Open(error) => !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ),
            Self::NotAFile => false,
            Self::OpenTask(_) | Self::Metadata(_) | Self::Seek(_) => true,
        }
    }
}

/// Opens and streams the static file chosen by [`ServeResolver::resolve`](crate::ServeResolver::resolve).
///
/// Handles `HEAD` requests (headers without body), `ETag` and `Last-Modified`
/// conditional checks (`304 Not Modified`, `412 Precondition Failed`), single
/// byte ranges (`206 Partial Content`, `416 Range Not Satisfiable`), and
/// `Content-Encoding` / `Vary: Accept-Encoding` headers for precompressed
/// `.br`, `.gz`, and `.zst` siblings. Opens the file the resolver checked, below
/// the `public/` directory handle and through no symlink. Only
/// [`ServeMode::DevelopmentServer`](crate::ServeMode::DevelopmentServer) with
/// [`SymlinkPolicy::Allow`](crate::SymlinkPolicy::Allow) opens the requested
/// path as it is.
///
/// # Errors
///
/// - [`StaticFileError::OpenTask`] — the blocking file-open task failed.
/// - [`StaticFileError::Open`] — opening the file failed (not found, permission denied, etc.).
/// - [`StaticFileError::Metadata`] — reading file metadata failed.
/// - [`StaticFileError::NotAFile`] — the opened path is not a regular file.
/// - [`StaticFileError::Seek`] — seeking to the requested byte range failed.
pub async fn static_response(
    plan: StaticPlan,
    method: &Method,
    request_headers: &HeaderMap,
) -> Result<Response, StaticFileError> {
    let source = plan.source().clone();
    let std_file = tokio::task::spawn_blocking(move || open_static_file(&source))
        .await
        .map_err(StaticFileError::OpenTask)?
        .map_err(StaticFileError::Open)?;
    let mut file = File::from_std(std_file);
    let metadata = file.metadata().await.map_err(StaticFileError::Metadata)?;
    if !metadata.is_file() {
        return Err(StaticFileError::NotAFile);
    }

    let representation = Representation::from_metadata(&plan, &metadata);
    if let Some(status) = representation.precondition_status(method, request_headers) {
        return Ok(representation.empty_response(status));
    }

    let range = representation.selected_range(method, request_headers);
    if matches!(range, SelectedRange::Unsatisfiable) {
        return Ok(representation.range_not_satisfiable());
    }

    let (status, offset, length) = match range {
        SelectedRange::Full | SelectedRange::Unsatisfiable => (StatusCode::OK, 0, metadata.len()),
        SelectedRange::Partial { offset, length } => {
            file.seek(SeekFrom::Start(offset))
                .await
                .map_err(StaticFileError::Seek)?;

            (StatusCode::PARTIAL_CONTENT, offset, length)
        }
    };

    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        let reader = file.take(length);
        Body::from_stream(ReaderStream::with_capacity(reader, STREAM_CHUNK_SIZE))
    };

    Ok(representation.response(status, offset, length, body))
}

pub(super) fn static_error_response(error: StaticFileError) -> Response {
    let status = match &error {
        StaticFileError::Open(error) if error.kind() == io::ErrorKind::NotFound => {
            StatusCode::NOT_FOUND
        }
        StaticFileError::Open(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            StatusCode::FORBIDDEN
        }
        StaticFileError::NotAFile => StatusCode::NOT_FOUND,
        StaticFileError::Open(_)
        | StaticFileError::OpenTask(_)
        | StaticFileError::Metadata(_)
        | StaticFileError::Seek(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };

    text_response(status, "static response unavailable\n")
}

pub(super) fn runtime_error_response(error: RuntimeError) -> Response {
    let status = match &error {
        RuntimeError::WorkerUnavailable
        | RuntimeError::RequestCanceled
        | RuntimeError::ResponseReceiverClosed
        | RuntimeError::SupervisorClosed
        | RuntimeError::ResponseBufferExhausted
        | RuntimeError::Admission(AdmissionError::Draining | AdmissionError::QueueFull) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        RuntimeError::RequestTimeout => StatusCode::GATEWAY_TIMEOUT,
        RuntimeError::RequestPayloadTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        RuntimeError::Io(_)
        | RuntimeError::Protocol(_)
        | RuntimeError::ResponseProjection(_)
        | RuntimeError::UnexpectedEof
        | RuntimeError::Cleanup { .. } => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };

    if status == StatusCode::PAYLOAD_TOO_LARGE {
        text_response(status, "request too large\n")
    } else {
        text_response(status, "dynamic response unavailable\n")
    }
}

pub(super) fn request_body_error_response(error: RequestBodyError) -> Response {
    let RequestBodyError::Read(error) = error else {
        return text_response(
            StatusCode::BAD_REQUEST,
            "request trailers are not supported\n",
        );
    };
    let status = body_read_error_status(error.as_ref());

    if status == StatusCode::PAYLOAD_TOO_LARGE {
        text_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large\n")
    } else {
        text_response(StatusCode::BAD_REQUEST, "invalid request body\n")
    }
}

pub(super) fn body_timeout_response() -> Response {
    text_response(StatusCode::REQUEST_TIMEOUT, "request body timed out\n")
}

pub(super) fn body_read_error_status(error: &(dyn std::error::Error + 'static)) -> StatusCode {
    if error.is::<LengthLimitError>() {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    }
}

pub(super) fn redirect_response(status: u16, location: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FOUND);
    let mut response = Response::builder()
        .status(status)
        .body(Body::empty())
        .expect("redirect response status and body are valid");
    let Ok(location) = HeaderValue::from_bytes(location.as_bytes()) else {
        return text_response(StatusCode::BAD_REQUEST, "invalid redirect location\n");
    };

    response.headers_mut().insert(LOCATION, location);
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    insert_date_header(&mut response);

    response
}

/// A request a router declined, which the host answers as php's development
/// server does: the file, or php's 404 page.
pub(super) struct DeclinedRequest {
    pub(super) decline: RouterDecline,
    pub(super) method: Method,
    pub(super) headers: HeaderMap,
    pub(super) request_uri: String,
}

impl DeclinedRequest {
    pub(super) async fn respond(self) -> Response {
        match self.decline {
            RouterDecline::File(plan) => static_response(plan, &self.method, &self.headers)
                .await
                .unwrap_or_else(static_error_response),
            RouterDecline::MethodNotAllowed => {
                let mut response =
                    php_error_page(StatusCode::METHOD_NOT_ALLOWED, &self.request_uri);
                response
                    .headers_mut()
                    .insert(ALLOW, HeaderValue::from_static("GET, HEAD, POST"));
                response
            }
            RouterDecline::Forbidden => text_response(StatusCode::FORBIDDEN, "forbidden\n"),
            // The worker ran the script; nothing reaches here declined.
            RouterDecline::Script | RouterDecline::NotFound => {
                php_error_page(StatusCode::NOT_FOUND, &self.request_uri)
            }
        }
    }
}

/// php's development-server error page (`php_cli_server_send_error_page`,
/// php-src `sapi/cli/php_cli_server.c`, PHP License 3.01).
pub(super) fn php_error_page(status: StatusCode, request_uri: &str) -> Response {
    const CSS: &str = "<style>\n\
        body { background-color: #fcfcfc; color: #333333; margin: 0; padding:0; }\n\
        h1 { font-size: 1.5em; font-weight: normal; background-color: #9999cc; min-height:2em; line-height:2em; border-bottom: 1px inset black; margin: 0; }\n\
        h1, p { padding-left: 10px; }\n\
        code.url { background-color: #eeeeee; font-family:monospace; padding:0 2px;}\n\
        </style>\n";
    let reason = status.canonical_reason().unwrap_or_default();
    let message = match status {
        StatusCode::BAD_REQUEST => {
            "<p>Your browser sent a request that this server could not understand.</p>".to_string()
        }
        StatusCode::NOT_FOUND => format!(
            "<p>The requested resource <code class=\"url\">{}</code> was not found on this server.</p>",
            escape_html(request_uri)
        ),
        StatusCode::METHOD_NOT_ALLOWED => "<p>Requested method not allowed.</p>".to_string(),
        _ => "<p>The server is temporarily unavailable.</p>".to_string(),
    };
    let body = format!(
        "<!doctype html><html><head><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{} {reason}</title>{CSS}</head><body><h1>{reason}</h1>{message}</body></html>",
        status.as_u16()
    );
    let mut response = text_response(status, body);
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=UTF-8"),
    );
    response
}

/// php's `htmlspecialchars` with `ENT_QUOTES`.
fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#039;"),
            other => escaped.push(other),
        }
    }
    escaped
}

pub(super) fn text_response(status: StatusCode, body: impl Into<String>) -> Response {
    let body = body.into();
    let length = body.len();
    let mut response = Response::builder()
        .status(status)
        .body(Body::from(body))
        .expect("text response status and body are valid");

    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, header_value(length.to_string()));
    insert_date_header(&mut response);

    response
}

fn open_static_file(source: &StaticSource) -> io::Result<std::fs::File> {
    let file = match source {
        StaticSource::PublicRoot {
            public_dir,
            relative_path,
            ..
        } => open_without_symlinks(public_dir, relative_path)?,
        StaticSource::Linked(path) => return std::fs::File::open(path),
    };

    Ok(file.into_std())
}

fn open_without_symlinks(public_dir: &Dir, relative_path: &Path) -> io::Result<cap_std::fs::File> {
    let mut components = relative_path.components().peekable();
    let mut current = public_dir.try_clone()?;

    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "static path is not relative to public root",
            ));
        };

        if components.peek().is_some() {
            current = current
                .open_dir_nofollow(name)
                .map_err(|error| link_refusal(&current, name, error))?;
            continue;
        }

        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);

        return current
            .open_with(name, &options)
            .map_err(|error| link_refusal(&current, name, error));
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "static path does not name a file",
    ))
}

/// Platforms report an unfollowed link with different errors.
fn link_refusal(folder: &Dir, name: &OsStr, error: io::Error) -> io::Error {
    if folder
        .symlink_metadata(name)
        .is_ok_and(|metadata| metadata.is_symlink())
    {
        return io::Error::new(
            io::ErrorKind::PermissionDenied,
            "a symlink took the place of the checked path",
        );
    }

    error
}

struct Representation<'a> {
    plan: &'a StaticPlan,
    length: u64,
    etag: Option<String>,
    modified: Option<SystemTime>,
    last_modified: Option<String>,
}

impl<'a> Representation<'a> {
    fn from_metadata(plan: &'a StaticPlan, metadata: &Metadata) -> Self {
        let modified = metadata.modified().ok();

        Self {
            plan,
            length: metadata.len(),
            etag: modified.map(|modified| etag(metadata.len(), modified)),
            last_modified: modified.map(httpdate::fmt_http_date),
            modified,
        }
    }

    fn precondition_status(&self, method: &Method, headers: &HeaderMap) -> Option<StatusCode> {
        if !self.plan.conditional_enabled() {
            return None;
        }

        let if_match = header_combined(headers, IF_MATCH);
        if let Some(value) = if_match.as_deref()
            && value != "*"
            && !self
                .etag
                .as_deref()
                .is_some_and(|etag| strong_match(value, etag))
        {
            return Some(StatusCode::PRECONDITION_FAILED);
        }

        if if_match.is_none()
            && let (Some(value), Some(modified)) =
                (header_combined(headers, IF_UNMODIFIED_SINCE), self.modified)
            && modified_after_date(&value, modified).is_some_and(std::convert::identity)
        {
            return Some(StatusCode::PRECONDITION_FAILED);
        }

        if let Some(value) = header_combined(headers, IF_NONE_MATCH) {
            if value == "*"
                || self
                    .etag
                    .as_deref()
                    .is_some_and(|etag| weak_match(&value, etag))
            {
                return Some(if method == Method::GET || method == Method::HEAD {
                    StatusCode::NOT_MODIFIED
                } else {
                    StatusCode::PRECONDITION_FAILED
                });
            }

            return None;
        }

        if (method == Method::GET || method == Method::HEAD)
            && let (Some(value), Some(modified)) =
                (header_combined(headers, IF_MODIFIED_SINCE), self.modified)
            && modified_after_date(&value, modified).is_some_and(|after| !after)
        {
            return Some(StatusCode::NOT_MODIFIED);
        }

        None
    }

    fn selected_range(&self, method: &Method, headers: &HeaderMap) -> SelectedRange {
        // An empty file has no byte a range could select.
        if method != Method::GET || !self.plan.range_enabled() || self.length == 0 {
            return SelectedRange::Full;
        }

        let Some(value) = header_combined(headers, RANGE) else {
            return SelectedRange::Full;
        };
        let Some(value) = normalize_range_header(&value) else {
            return SelectedRange::Full;
        };

        if !self.if_range_matches(headers) {
            return SelectedRange::Full;
        }

        let ranges = match HttpRange::parse(&value, self.length) {
            Ok(ranges) => ranges,
            Err(HttpRangeParseError::InvalidRange) => return SelectedRange::Full,
            Err(HttpRangeParseError::NoOverlap) => return SelectedRange::Unsatisfiable,
        };

        if ranges.len() != 1 {
            return SelectedRange::Full;
        }

        let range = &ranges[0];

        SelectedRange::Partial {
            offset: range.start,
            length: range.length,
        }
    }

    fn if_range_matches(&self, headers: &HeaderMap) -> bool {
        let Some(value) = header_combined(headers, IF_RANGE) else {
            return true;
        };

        if value.starts_with('"') || value.starts_with("W/\"") {
            return self
                .etag
                .as_deref()
                .is_some_and(|etag| strong_entity_tag_eq(&value, etag));
        }

        self.modified
            .is_some_and(|modified| date_allows_range(&value, modified))
    }

    fn response(&self, status: StatusCode, offset: u64, length: u64, body: Body) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(body)
            .expect("static response status and body are valid");
        let headers = response.headers_mut();

        self.insert_representation_headers(headers);
        headers.insert(CONTENT_LENGTH, header_value(length.to_string()));

        if status == StatusCode::PARTIAL_CONTENT {
            let end = offset + length - 1;
            headers.insert(
                CONTENT_RANGE,
                header_value(format!("bytes {offset}-{end}/{}", self.length)),
            );
        }

        insert_date_header(&mut response);

        response
    }

    fn empty_response(&self, status: StatusCode) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(Body::empty())
            .expect("precondition response status and body are valid");

        self.insert_representation_headers(response.headers_mut());
        insert_date_header(&mut response);

        response
    }

    fn range_not_satisfiable(&self) -> Response {
        let mut response = self.empty_response(StatusCode::RANGE_NOT_SATISFIABLE);

        response.headers_mut().insert(
            CONTENT_RANGE,
            header_value(format!("bytes */{}", self.length)),
        );

        response
    }

    fn insert_representation_headers(&self, headers: &mut HeaderMap) {
        // php's development server names no type for an extension it does not know.
        if !self.plan.mime().is_empty() {
            headers.insert(CONTENT_TYPE, header_value(self.plan.mime()));
        }

        if self.plan.range_enabled() {
            headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        }

        if self.plan.vary_accept_encoding() {
            headers.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
        }

        if let Some(encoding) = self.plan.encoding() {
            headers.insert(CONTENT_ENCODING, HeaderValue::from_static(encoding));
        }

        // Validators the server would ignore only invite stale caching.
        if !self.plan.conditional_enabled() {
            return;
        }

        if let Some(etag) = &self.etag {
            headers.insert(ETAG, header_value(etag));
        }

        if let Some(last_modified) = &self.last_modified {
            headers.insert(LAST_MODIFIED, header_value(last_modified));
        }
    }
}

enum SelectedRange {
    Full,
    Partial { offset: u64, length: u64 },
    Unsatisfiable,
}

fn etag(length: u64, modified: SystemTime) -> String {
    let elapsed = modified.duration_since(UNIX_EPOCH).unwrap_or_default();

    format!(
        "W/\"{length:x}-{:x}-{:x}\"",
        elapsed.as_secs(),
        elapsed.subsec_nanos()
    )
}

fn strong_match(value: &str, etag: &str) -> bool {
    value == "*"
        || value
            .split(',')
            .map(str::trim)
            .any(|candidate| strong_entity_tag_eq(candidate, etag))
}

fn weak_match(value: &str, etag: &str) -> bool {
    value == "*"
        || value
            .split(',')
            .map(str::trim)
            .any(|candidate| weak_entity_tag_eq(candidate, etag))
}

fn strong_entity_tag_eq(left: &str, right: &str) -> bool {
    !left.starts_with("W/") && !right.starts_with("W/") && left == right
}

fn weak_entity_tag_eq(left: &str, right: &str) -> bool {
    left.strip_prefix("W/").unwrap_or(left) == right.strip_prefix("W/").unwrap_or(right)
}

fn modified_after_date(value: &str, modified: SystemTime) -> Option<bool> {
    let Ok(date) = httpdate::parse_http_date(value) else {
        return None;
    };

    let modified_seconds = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let date_seconds = date
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    Some(modified_seconds > date_seconds)
}

fn date_allows_range(value: &str, modified: SystemTime) -> bool {
    modified_after_date(value, modified).is_some_and(|after| !after)
}

fn header_combined(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    let values = headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();

    (!values.is_empty()).then(|| values.join(","))
}

fn normalize_range_header(value: &str) -> Option<String> {
    let (unit, spec) = value.split_once('=')?;

    unit.trim()
        .eq_ignore_ascii_case("bytes")
        .then(|| format!("bytes={spec}"))
}

pub(super) fn header_value(value: impl AsRef<str>) -> HeaderValue {
    HeaderValue::from_str(value.as_ref()).expect("server-generated header value is valid")
}

pub(super) fn insert_date_header(response: &mut Response) {
    if response.headers().contains_key(DATE) {
        return;
    }

    response.headers_mut().insert(
        DATE,
        header_value(httpdate::fmt_http_date(SystemTime::now())),
    );
}
