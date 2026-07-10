use std::fmt;
use std::fs::Metadata;
use std::io;
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::header::{
    ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_MATCH,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, IF_UNMODIFIED_SINCE, LAST_MODIFIED, RANGE, VARY,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use http_range::{HttpRange, HttpRangeParseError};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

use crate::{StaticPlan, SymlinkPolicy};

const STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// An operating-system failure encountered before a static response can start.
#[derive(Debug)]
pub enum StaticFileError {
    /// The selected representation could not be opened.
    Open(io::Error),
    /// The blocking capability-open task did not complete.
    OpenTask(tokio::task::JoinError),
    /// Metadata could not be read from the open representation.
    Metadata(io::Error),
    /// The selected range offset could not be reached.
    Seek(io::Error),
    /// The selected path no longer refers to a regular file.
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

/// Capability-opens and streams the static representation selected by a [`StaticPlan`].
pub async fn static_response(
    plan: StaticPlan,
    method: &Method,
    request_headers: &HeaderMap,
) -> Result<Response, StaticFileError> {
    let public_dir = plan.public_dir();
    let relative_path = plan.relative_path().to_path_buf();
    let symlinks = plan.symlinks();
    let std_file = tokio::task::spawn_blocking(move || {
        open_capability_file(&public_dir, &relative_path, symlinks)
    })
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

    let range = representation.selected_range(request_headers);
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

fn open_capability_file(
    public_dir: &Dir,
    relative_path: &Path,
    symlinks: SymlinkPolicy,
) -> io::Result<std::fs::File> {
    let file = if symlinks == SymlinkPolicy::Deny {
        open_without_symlinks(public_dir, relative_path)?
    } else {
        public_dir.open(relative_path)?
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
            current = current.open_dir_nofollow(name)?;
            continue;
        }

        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);

        return current.open_with(name, &options);
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "static path does not name a file",
    ))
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

        let if_match = header_str(headers, IF_MATCH);
        if let Some(value) = if_match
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
                (header_str(headers, IF_UNMODIFIED_SINCE), self.modified)
            && modified_after_date(value, modified).is_some_and(std::convert::identity)
        {
            return Some(StatusCode::PRECONDITION_FAILED);
        }

        if let Some(value) = header_str(headers, IF_NONE_MATCH) {
            if value == "*"
                || self
                    .etag
                    .as_deref()
                    .is_some_and(|etag| weak_match(value, etag))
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
                (header_str(headers, IF_MODIFIED_SINCE), self.modified)
            && modified_after_date(value, modified).is_some_and(|after| !after)
        {
            return Some(StatusCode::NOT_MODIFIED);
        }

        None
    }

    fn selected_range(&self, headers: &HeaderMap) -> SelectedRange {
        if !self.plan.range_enabled() {
            return SelectedRange::Full;
        }

        let Some(value) = header_str(headers, RANGE) else {
            return SelectedRange::Full;
        };

        if !value.starts_with("bytes=") || !self.if_range_matches(headers) {
            return SelectedRange::Full;
        }

        let ranges = match HttpRange::parse(value, self.length) {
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
        let Some(value) = header_str(headers, IF_RANGE) else {
            return true;
        };

        if value.starts_with('"') || value.starts_with("W/\"") {
            return self
                .etag
                .as_deref()
                .is_some_and(|etag| strong_entity_tag_eq(value, etag));
        }

        self.modified
            .is_some_and(|modified| date_allows_range(value, modified))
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

        response
    }

    fn empty_response(&self, status: StatusCode) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(Body::empty())
            .expect("precondition response status and body are valid");

        self.insert_representation_headers(response.headers_mut());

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
        headers.insert(CONTENT_TYPE, header_value(self.plan.mime()));

        if self.plan.range_enabled() {
            headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        }

        if self.plan.vary_accept_encoding() {
            headers.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
        }

        if let Some(encoding) = self.plan.encoding() {
            headers.insert(CONTENT_ENCODING, HeaderValue::from_static(encoding));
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

fn header_str(headers: &HeaderMap, name: axum::http::header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn header_value(value: impl AsRef<str>) -> HeaderValue {
    HeaderValue::from_str(value.as_ref()).expect("server-generated header value is valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;

    use axum::body::to_bytes;
    use http_body_util::BodyExt;
    use tempfile::TempDir;

    use crate::{ResolverConfig, ServePlan, ServeRequest, ServeResolver};

    struct Fixture {
        _temp: TempDir,
        resolver: ServeResolver,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_symlink_policy(SymlinkPolicy::DenyEscape)
        }

        fn with_symlink_policy(symlinks: SymlinkPolicy) -> Self {
            let temp = TempDir::new().expect("tempdir");
            let public = temp.path().join("public");

            fs::create_dir_all(public.join("assets")).expect("assets dir");
            fs::write(public.join("index.php"), "<?php echo 'front';").expect("front");
            fs::write(public.join("assets/app.css"), "body{}").expect("css");
            fs::write(public.join("assets/app.css.br"), "brotli").expect("brotli");
            fs::write(public.join("assets/app.css.gz"), "gzip").expect("gzip");
            fs::write(public.join("assets/app.css.zst"), "zstd").expect("zstd");

            let config = ResolverConfig {
                symlinks,
                ..ResolverConfig::default()
            };
            let resolver = ServeResolver::new(temp.path(), &config).expect("resolver");

            Self {
                _temp: temp,
                resolver,
            }
        }

        fn plan(&self, accept_encoding: &str) -> StaticPlan {
            let request =
                ServeRequest::get("/assets/app.css").with_accept_encoding(accept_encoding);
            let ServePlan::StaticFile(plan) = self.resolver.resolve(&request) else {
                panic!("expected static file");
            };

            plan
        }
    }

    #[tokio::test]
    async fn head_keeps_representation_headers_without_body() {
        let fixture = Fixture::new();
        let response = static_response(fixture.plan(""), &Method::HEAD, &HeaderMap::new())
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_LENGTH], "6");
        assert_eq!(response.headers()[ACCEPT_RANGES], "bytes");
        assert_eq!(response.headers()[VARY], "Accept-Encoding");
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn range_streams_only_selected_bytes() {
        let fixture = Fixture::new();
        let headers = headers(&[(RANGE, "bytes=0-3")]);
        let response = static_response(fixture.plan(""), &Method::GET, &headers)
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[CONTENT_RANGE], "bytes 0-3/6");
        assert_eq!(body(response).await.as_ref(), b"body");
    }

    #[tokio::test]
    async fn suffix_and_open_ended_ranges_are_supported() {
        let fixture = Fixture::new();

        for (value, expected) in [
            ("bytes=-2", b"{}".as_slice()),
            ("bytes=4-", b"{}".as_slice()),
        ] {
            let response =
                static_response(fixture.plan(""), &Method::GET, &headers(&[(RANGE, value)]))
                    .await
                    .expect("response");

            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(body(response).await.as_ref(), expected);
        }
    }

    #[tokio::test]
    async fn multipart_range_falls_back_to_full_response() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=0-1,4-5")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }

    #[tokio::test]
    async fn unsatisfiable_range_reports_current_length() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=20-30")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()[CONTENT_RANGE], "bytes */6");
    }

    #[tokio::test]
    async fn malformed_range_is_ignored() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=bad")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }

    #[tokio::test]
    async fn nonmatching_if_range_ignores_range() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=0-1"), (IF_RANGE, "\"different\"")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }

    #[tokio::test]
    async fn if_none_match_takes_precedence_over_modified_since() {
        let fixture = Fixture::new();
        let initial = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let last_modified = initial.headers()[LAST_MODIFIED].clone();
        let headers = headers(&[
            (IF_NONE_MATCH, "W/\"different\""),
            (IF_MODIFIED_SINCE, last_modified.to_str().unwrap()),
        ]);
        let response = static_response(fixture.plan(""), &Method::GET, &headers)
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn matching_if_none_match_returns_not_modified() {
        let fixture = Fixture::new();
        let initial = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let etag = initial.headers()[ETAG].clone();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(IF_NONE_MATCH, etag.to_str().unwrap())]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[ETAG], etag);
    }

    #[tokio::test]
    async fn matching_modified_since_returns_not_modified() {
        let fixture = Fixture::new();
        let initial = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let last_modified = initial.headers()[LAST_MODIFIED].clone();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(IF_MODIFIED_SINCE, last_modified.to_str().unwrap())]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn malformed_conditional_dates_are_ignored() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(IF_MODIFIED_SINCE, "not a date")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn malformed_if_range_date_ignores_range() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(RANGE, "bytes=0-1"), (IF_RANGE, "not a date")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }

    #[tokio::test]
    async fn failed_if_match_returns_precondition_failed() {
        let fixture = Fixture::new();
        let response = static_response(
            fixture.plan(""),
            &Method::GET,
            &headers(&[(IF_MATCH, "\"different\"")]),
        )
        .await
        .expect("response");

        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
    }

    #[tokio::test]
    async fn validators_describe_replaced_file() {
        let fixture = Fixture::new();
        let plan = fixture.plan("");
        fs::write(
            fixture._temp.path().join("public/assets/app.css"),
            "replacement",
        )
        .expect("replace file");

        let response = static_response(plan, &Method::GET, &HeaderMap::new())
            .await
            .expect("response");

        assert_eq!(response.headers()[CONTENT_LENGTH], "11");
        assert_eq!(body(response).await.as_ref(), b"replacement");
    }

    #[tokio::test]
    async fn encoded_response_varies_and_uses_encoded_length() {
        let fixture = Fixture::new();
        let response = static_response(fixture.plan("br"), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");

        assert_eq!(response.headers()[CONTENT_ENCODING], "br");
        assert_eq!(response.headers()[CONTENT_LENGTH], "6");
        assert_eq!(response.headers()[VARY], "Accept-Encoding");
        assert_eq!(body(response).await.as_ref(), b"brotli");
    }

    #[tokio::test]
    async fn encoded_response_emits_registered_coding_not_storage_suffix() {
        let fixture = Fixture::new();

        for (coding, contents) in [("gzip", b"gzip".as_slice()), ("zstd", b"zstd".as_slice())] {
            let accept_encoding = format!("{coding}, identity;q=0");
            let response = static_response(
                fixture.plan(&accept_encoding),
                &Method::GET,
                &HeaderMap::new(),
            )
            .await
            .expect("encoded response");

            assert_eq!(response.headers()[CONTENT_ENCODING], coding);
            assert_eq!(response.headers()[VARY], "Accept-Encoding");
            assert_eq!(body(response).await.as_ref(), contents);
        }
    }

    #[tokio::test]
    async fn large_file_is_emitted_in_bounded_frames() {
        let fixture = Fixture::new();
        let contents = vec![b'x'; STREAM_CHUNK_SIZE * 3];
        fs::write(
            fixture._temp.path().join("public/assets/app.css"),
            &contents,
        )
        .expect("large file");

        let mut response = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
            .await
            .expect("response");
        let first_frame = response
            .body_mut()
            .frame()
            .await
            .expect("body frame")
            .expect("file read")
            .into_data()
            .expect("data frame");

        assert!(first_frame.len() <= STREAM_CHUNK_SIZE);
        assert_eq!(
            response.headers()[CONTENT_LENGTH],
            contents.len().to_string()
        );
    }

    #[tokio::test]
    async fn deleted_selection_returns_structured_open_error() {
        let fixture = Fixture::new();
        let plan = fixture.plan("");
        fs::remove_file(fixture._temp.path().join("public/assets/app.css")).expect("remove file");

        let error = static_response(plan, &Method::GET, &HeaderMap::new())
            .await
            .expect_err("open must fail");

        assert!(matches!(error, StaticFileError::Open(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacement_symlink_cannot_escape_public_root() {
        for policy in [SymlinkPolicy::Deny, SymlinkPolicy::DenyEscape] {
            let fixture = Fixture::with_symlink_policy(policy);
            let plan = fixture.plan("");
            let public_file = fixture._temp.path().join("public/assets/app.css");
            let outside_file = fixture._temp.path().join("outside-secret.txt");

            fs::write(&outside_file, "outside secret").expect("outside file");
            fs::remove_file(&public_file).expect("remove selected file");
            std::os::unix::fs::symlink(&outside_file, &public_file).expect("replacement symlink");

            let error = static_response(plan, &Method::GET, &HeaderMap::new())
                .await
                .expect_err("capability open must reject escape");

            assert!(matches!(error, StaticFileError::Open(_)));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacement_internal_symlink_obeys_policy() {
        let allowed = Fixture::with_symlink_policy(SymlinkPolicy::DenyEscape);
        let allowed_plan = allowed.plan("");
        let allowed_assets = allowed._temp.path().join("public/assets");

        fs::write(allowed_assets.join("other.css"), "inside").expect("inside file");
        fs::remove_file(allowed_assets.join("app.css")).expect("remove selected file");
        std::os::unix::fs::symlink("other.css", allowed_assets.join("app.css"))
            .expect("internal symlink");

        let response = static_response(allowed_plan, &Method::GET, &HeaderMap::new())
            .await
            .expect("internal symlink remains beneath root");

        assert_eq!(body(response).await.as_ref(), b"inside");

        let denied = Fixture::with_symlink_policy(SymlinkPolicy::Deny);
        let denied_plan = denied.plan("");
        let denied_assets = denied._temp.path().join("public/assets");

        fs::write(denied_assets.join("other.css"), "inside").expect("inside file");
        fs::remove_file(denied_assets.join("app.css")).expect("remove selected file");
        std::os::unix::fs::symlink("other.css", denied_assets.join("app.css"))
            .expect("internal symlink");

        let error = static_response(denied_plan, &Method::GET, &HeaderMap::new())
            .await
            .expect_err("deny policy must reject internal symlink");

        assert!(matches!(error, StaticFileError::Open(_)));
    }

    fn headers(values: &[(axum::http::header::HeaderName, &str)]) -> HeaderMap {
        values
            .iter()
            .map(|(name, value)| (name.clone(), HeaderValue::from_str(value).unwrap()))
            .collect()
    }

    async fn body(response: Response) -> axum::body::Bytes {
        to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
    }
}
