use super::*;

use std::fs;

use axum::body::to_bytes;
use http_body_util::BodyExt;
use tempfile::TempDir;

use crate::{ResolverConfig, ServePlan, ServeRequest, ServeResolver};

#[tokio::test]
async fn ordinary_body_drop_after_final_frame_is_complete() {
    let contents = Bytes::from_static(b"complete");
    let (mut body, dropped) = OrdinaryResponseBody::new(contents.clone());

    assert_eq!(body.size_hint().exact(), Some(contents.len() as u64));
    assert_eq!(
        body.frame()
            .await
            .expect("body frame")
            .expect("infallible body")
            .into_data()
            .expect("data frame"),
        contents
    );
    assert!(body.is_end_stream());
    assert_eq!(body.size_hint().exact(), Some(0));
    drop(body);

    assert_eq!(dropped.await, Ok(false));
}

#[tokio::test]
async fn ordinary_body_partial_drop_reports_client_close() {
    let contents = Bytes::from(vec![b'x'; STREAM_CHUNK_SIZE + 1]);
    let (mut body, dropped) = OrdinaryResponseBody::new(contents);

    let first = body
        .frame()
        .await
        .expect("body frame")
        .expect("infallible body")
        .into_data()
        .expect("data frame");
    assert_eq!(first.len(), STREAM_CHUNK_SIZE);
    assert!(!body.is_end_stream());
    assert_eq!(body.size_hint().exact(), Some(1));
    drop(body);

    assert_eq!(dropped.await, Ok(true));
}

#[test]
fn status_path_must_be_one_absolute_origin_path() {
    let config = HostRouterConfig::new(NonZeroUsize::MIN);

    for path in [
        "status",
        "//status",
        "/status?verbose=1",
        "/status#fragment",
        "/status/{tenant}",
        "/status/*rest",
        "/status/:legacy",
        "/status with space",
        "/status\n",
    ] {
        assert_eq!(
            config.clone().with_status_path(path).err(),
            Some(HostRouterConfigError::InvalidStatusPath),
            "{path} is not one absolute origin path"
        );
    }

    assert!(config.with_status_path("/_ripht/status").is_ok());
}

#[test]
fn response_buffer_budget_follows_limit_unless_overridden() {
    let config = HostRouterConfig::new(NonZeroUsize::new(8).expect("body limit"))
        .response_buffer_limit(NonZeroUsize::new(4).expect("response limit"));
    assert_eq!(
        config
            .response_buffer_budget
            .unwrap_or(config.response_buffer_limit),
        NonZeroUsize::new(4).expect("response limit")
    );

    let config = config.response_buffer_budget(NonZeroUsize::new(12).expect("budget"));
    assert_eq!(config.response_buffer_budget, NonZeroUsize::new(12));
}

#[test]
fn response_buffer_budget_rejects_oversubscription_and_releases() {
    let budget = Arc::new(ResponseBufferBudget::new(4));
    let mut first = ResponseBufferLease::new(budget.clone());
    let mut second = ResponseBufferLease::new(budget.clone());

    assert!(first.try_reserve(2).is_ok());
    assert!(second.try_reserve(2).is_ok());
    assert!(matches!(
        second.try_reserve(1),
        Err(RuntimeError::ResponseBufferExhausted)
    ));

    drop(first);

    assert!(second.try_reserve(2).is_ok());
    drop(second);
    assert_eq!(budget.used.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn response_buffer_lease_releases_after_body_drain() {
    let budget = Arc::new(ResponseBufferBudget::new(4));
    let mut lease = ResponseBufferLease::new(budget.clone());
    lease.try_reserve(4).expect("budget reservation");
    let (mut body, dropped) = OrdinaryResponseBody::with_lease(Bytes::from_static(b"body"), lease);

    assert_eq!(budget.used.load(Ordering::Acquire), 4);
    assert!(body.frame().await.expect("body frame").is_ok());
    assert!(body.frame().await.is_none());
    assert_eq!(budget.used.load(Ordering::Acquire), 0);
    drop(body);
    assert_eq!(dropped.await, Ok(false));
}

#[test]
fn response_head_preserves_repeated_end_to_end_headers() {
    let head = project_response_head(
        200,
        vec![
            ("set-cookie".to_string(), "one=1".to_string()),
            ("set-cookie".to_string(), "two=2".to_string()),
            ("content-type".to_string(), "text/plain".to_string()),
        ],
    )
    .expect("response head");

    assert_eq!(
        head.headers
            .get_all("set-cookie")
            .iter()
            .map(|value| value.to_str().expect("cookie"))
            .collect::<Vec<_>>(),
        ["one=1", "two=2"]
    );
    assert!(!head.streaming);
}

#[test]
fn response_head_rejects_unsafe_final_metadata() {
    assert!(project_response_head(103, Vec::new()).is_err());
    assert!(project_response_head(999, Vec::new()).is_err());
    for name in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "transfer-encoding",
        "upgrade",
        "te",
        "trailer",
    ] {
        assert!(
            project_response_head(200, vec![(name.to_string(), "value".to_string())]).is_err(),
            "{name} must be rejected"
        );
    }
    assert!(
        project_response_head(
            200,
            vec![
                ("content-type".to_string(), "text/plain".to_string()),
                ("content-type".to_string(), "text/html".to_string()),
            ],
        )
        .is_err()
    );
}

#[test]
fn response_head_applies_streaming_and_no_body_length_rules() {
    let streaming = project_response_head(
        200,
        vec![
            (
                "content-type".to_string(),
                "text/event-stream; charset=utf-8".to_string(),
            ),
            ("content-length".to_string(), "12".to_string()),
        ],
    )
    .expect("streaming head");
    assert!(streaming.streaming);
    assert_eq!(streaming.content_length, Some(12));
    assert_eq!(streaming.headers[CONTENT_LENGTH], "12");

    assert!(
        project_response_head(
            204,
            vec![
                ("content-type".to_string(), "text/event-stream".to_string()),
                ("content-length".to_string(), "0".to_string()),
            ],
        )
        .is_err()
    );
    assert!(
        project_response_head(205, vec![("content-length".to_string(), "1".to_string())],).is_err()
    );
    assert!(
        project_response_head(304, vec![("content-length".to_string(), "42".to_string())],).is_ok()
    );
}

fn granted(status: u16, extra: &[(&str, &str)], is_head: bool) -> (ProjectedHead, Option<String>) {
    let mut fields = vec![("content-type".to_string(), "text/event-stream".to_string())];

    fields.extend(
        extra
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string())),
    );

    let head = project_response_head(status, fields).expect("a valid head");
    let channel = granted_channel(&head, is_head);

    (head, channel)
}

#[test]
fn a_grant_is_lifted_out_of_the_head_and_held_only_where_it_can_be() {
    let (head, channel) = granted(200, &[("Ripht-Stream", "orders.7")], false);

    assert_eq!(channel.as_deref(), Some("orders.7"));
    assert!(!head.headers.contains_key(RIPHT_STREAM));

    for (status, extra, is_head) in [
        (
            200,
            &[("ripht-stream", "a"), ("ripht-stream", "b")][..],
            false,
        ),
        (200, &[("ripht-stream", "has space")][..], false),
        (404, &[("ripht-stream", "orders")][..], false),
        (500, &[("ripht-stream", "orders")][..], false),
        (200, &[("ripht-stream", "orders")][..], true),
    ] {
        let (head, channel) = granted(status, extra, is_head);

        assert_eq!(channel, None, "{status} {extra:?} {is_head}");
        assert!(!head.headers.contains_key(RIPHT_STREAM));
    }

    let html = project_response_head(
        200,
        vec![
            ("content-type".to_string(), "text/html".to_string()),
            ("ripht-stream".to_string(), "orders".to_string()),
        ],
    )
    .expect("a valid head");

    assert_eq!(granted_channel(&html, false), None);
    assert!(!html.headers.contains_key(RIPHT_STREAM));
}

/// Plain SSE appended to encoded bytes can't be decoded.
#[test]
fn only_an_unencoded_or_identity_response_holds() {
    let grant = ("ripht-stream", "orders");

    for (encodings, holds) in [
        (&[][..], true),
        (&[("content-encoding", "identity")][..], true),
        (&[("content-encoding", "Identity ")][..], true),
        (&[("content-encoding", "gzip")][..], false),
        (&[("content-encoding", "identity, gzip")][..], false),
        (
            &[
                ("content-encoding", "identity"),
                ("content-encoding", "identity"),
            ][..],
            false,
        ),
    ] {
        let mut extra = encodings.to_vec();

        extra.push(grant);

        let (head, channel) = granted(200, &extra, false);

        assert_eq!(channel.is_some(), holds, "{encodings:?}");
        assert!(!head.headers.contains_key(RIPHT_STREAM));
    }
}

#[test]
fn response_head_requires_one_canonical_content_length() {
    for value in ["", "00", "+1", "1, 1", " 1"] {
        assert!(
            project_response_head(200, vec![("content-length".to_string(), value.to_string())],)
                .is_err(),
            "{value:?} must be rejected"
        );
    }
    assert!(
        project_response_head(
            200,
            vec![
                ("content-length".to_string(), "1".to_string()),
                ("content-length".to_string(), "1".to_string()),
            ],
        )
        .is_err()
    );
}

#[tokio::test]
async fn body_read_errors_distinguish_limit_from_transport() {
    let limit_error = to_bytes(Body::from("too large"), 1)
        .await
        .expect_err("body limit");
    let limit_source = std::error::Error::source(&limit_error).expect("limit source");

    assert_eq!(
        body_read_error_status(limit_source),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        body_read_error_status(&io::Error::new(io::ErrorKind::UnexpectedEof, "truncated")),
        StatusCode::BAD_REQUEST
    );
}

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
        let request = ServeRequest::get("/assets/app.css").accept_encoding(accept_encoding);
        let ServePlan::StaticFile(plan) = self.resolver.resolve(&request) else {
            panic!("expected static file");
        };

        plan
    }
}

#[tokio::test]
async fn head_keeps_representation_headers_without_body() {
    let fixture = Fixture::new();
    let response = static_response(
        fixture.plan(""),
        &Method::HEAD,
        &headers(&[(RANGE, "bytes=0-1")]),
    )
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
async fn range_unit_is_case_insensitive() {
    let fixture = Fixture::new();
    let headers = headers(&[(RANGE, "BYTES=0-3")]);
    let response = static_response(fixture.plan(""), &Method::GET, &headers)
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(body(response).await.as_ref(), b"body");
}

#[tokio::test]
async fn suffix_and_open_ended_ranges_are_supported() {
    let fixture = Fixture::new();

    for (value, expected) in [
        ("bytes=-2", b"{}".as_slice()),
        ("bytes=4-", b"{}".as_slice()),
    ] {
        let response = static_response(fixture.plan(""), &Method::GET, &headers(&[(RANGE, value)]))
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(body(response).await.as_ref(), expected);
    }
}

#[tokio::test]
async fn an_empty_file_is_sent_whole_whatever_the_range() {
    let fixture = Fixture::new();
    fs::write(fixture._temp.path().join("public/assets/app.css"), "").expect("empty file");

    for value in ["bytes=-1", "bytes=0-", "bytes=0-0", "bytes=1-"] {
        let response = static_response(fixture.plan(""), &Method::GET, &headers(&[(RANGE, value)]))
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK, "{value}");
        assert_eq!(response.headers()[CONTENT_LENGTH], "0", "{value}");
        assert!(!response.headers().contains_key(CONTENT_RANGE), "{value}");
        assert!(body(response).await.is_empty(), "{value}");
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
async fn repeated_conditionals_are_combined_before_evaluation() {
    let fixture = Fixture::new();
    let initial = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
        .await
        .expect("response");
    let etag = initial.headers()[ETAG].clone();
    let headers = repeated_headers(&[
        (IF_NONE_MATCH, "\"different\""),
        (IF_NONE_MATCH, etag.to_str().unwrap()),
    ]);
    let response = static_response(fixture.plan(""), &Method::GET, &headers)
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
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
async fn host_error_responses_are_sanitized_and_length_delimited() {
    let cases = [
        (
            runtime_error_response(RuntimeError::RequestTimeout),
            StatusCode::GATEWAY_TIMEOUT,
            "dynamic response unavailable\n",
        ),
        (
            runtime_error_response(RuntimeError::UnexpectedEof),
            StatusCode::BAD_GATEWAY,
            "dynamic response unavailable\n",
        ),
        (
            runtime_error_response(RuntimeError::Admission(AdmissionError::QueueFull)),
            StatusCode::SERVICE_UNAVAILABLE,
            "dynamic response unavailable\n",
        ),
        (
            runtime_error_response(RuntimeError::WorkerUnavailable),
            StatusCode::SERVICE_UNAVAILABLE,
            "dynamic response unavailable\n",
        ),
        (
            runtime_error_response(RuntimeError::ResponseBufferExhausted),
            StatusCode::SERVICE_UNAVAILABLE,
            "dynamic response unavailable\n",
        ),
        (
            runtime_error_response(RuntimeError::RequestPayloadTooLarge {
                length: 65,
                limit: 64,
            }),
            StatusCode::PAYLOAD_TOO_LARGE,
            "request too large\n",
        ),
        (
            static_error_response(StaticFileError::Open(io::Error::new(
                io::ErrorKind::NotFound,
                "/private/machine/path",
            ))),
            StatusCode::NOT_FOUND,
            "static response unavailable\n",
        ),
    ];

    for (response, status, expected_body) in cases {
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers()[CONTENT_LENGTH],
            expected_body.len().to_string()
        );
        assert_eq!(body(response).await.as_ref(), expected_body.as_bytes());
    }
}

#[tokio::test]
async fn clocked_responses_include_date_header() {
    let fixture = Fixture::new();
    let ok = static_response(fixture.plan(""), &Method::GET, &HeaderMap::new())
        .await
        .expect("response");
    let not_found = text_response(StatusCode::NOT_FOUND, "not found\n");
    let redirect = redirect_response(308, "/docs/");

    for response in [ok, not_found, redirect] {
        assert!(response.headers().contains_key(DATE));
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

#[test]
fn static_failure_taxonomy_separates_refusals_from_host_failures() {
    assert!(!StaticFileError::Open(io::Error::from(io::ErrorKind::NotFound,)).is_server_failure());
    assert!(!StaticFileError::NotAFile.is_server_failure());
    assert!(StaticFileError::Open(io::Error::from(io::ErrorKind::Other)).is_server_failure());
    assert!(StaticFileError::Metadata(io::Error::from(io::ErrorKind::Other)).is_server_failure());
}

#[cfg(unix)]
#[tokio::test]
async fn an_absolute_link_inside_the_public_root_is_served() {
    let fixture = Fixture::new();
    let public = fixture._temp.path().join("public");
    for suffix in ["", ".br"] {
        std::os::unix::fs::symlink(
            public.join(format!("assets/app.css{suffix}")),
            public.join(format!("current.txt{suffix}")),
        )
        .expect("absolute link");
    }

    for (accept_encoding, content) in [("", "body{}"), ("br", "brotli")] {
        let request = ServeRequest::get("/current.txt").accept_encoding(accept_encoding);
        let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&request) else {
            panic!("expected static file");
        };
        let response = static_response(plan, &Method::GET, &HeaderMap::new())
            .await
            .expect("response");

        assert_eq!(response.headers()[CONTENT_TYPE], "text/plain");
        assert_eq!(body(response).await, content);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_development_server_follows_an_absolute_link_inside_the_public_root() {
    let fixture = Fixture::new();
    let public = fixture._temp.path().join("public");
    std::os::unix::fs::symlink(public.join("assets/app.css"), public.join("current.txt"))
        .expect("absolute link");
    let config = ResolverConfig {
        mode: crate::ServeMode::DevelopmentServer,
        ..ResolverConfig::default()
    };
    let resolver = ServeResolver::new(fixture._temp.path(), &config).expect("resolver");

    let ServePlan::StaticFile(plan) = resolver.resolve(&ServeRequest::get("/current.txt")) else {
        panic!("expected static file");
    };
    let response = static_response(plan, &Method::GET, &HeaderMap::new())
        .await
        .expect("response");

    // `php -S` takes the type from the requested name.
    assert_eq!(
        response.headers()[CONTENT_TYPE],
        "text/plain; charset=UTF-8"
    );
    assert_eq!(body(response).await, "body{}");
}

/// An operating system stops at a number of links, 32 on macOS, where other
/// lookups still go on.
#[cfg(unix)]
#[tokio::test]
async fn a_path_through_many_links_sends_the_file_that_was_checked() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let public = fixture._temp.path().join("public");
    for folder in [".git/objects", ".git/pages", "pages", "real"] {
        fs::create_dir_all(public.join(folder)).expect("folder");
    }
    fs::write(public.join("pages/index.html"), "public").expect("public page");
    fs::write(public.join(".git/pages/index.html"), "hidden").expect("hidden page");
    for (link, target) in [
        ("self", "."),
        ("objects", ".git/objects"),
        // Taken as text, this names `pages`; followed, `.git/pages`.
        ("wd", "objects/../pages"),
        ("real/again", "../self/real"),
        ("real/wd", "../.git/pages"),
    ] {
        symlink(target, public.join(link)).expect("folder link");
    }

    for links in 0..=45 {
        for uri in [
            format!("/{}wd/", "self/".repeat(links)),
            format!("/{}wd/index.html", "self/".repeat(links)),
            format!("/real/{}wd/", "again/".repeat(links)),
            format!("/real/{}wd/index.html", "again/".repeat(links)),
        ] {
            let ServePlan::StaticFile(plan) = fixture.resolver.resolve(&ServeRequest::get(&uri))
            else {
                continue;
            };
            let response = static_response(plan, &Method::GET, &HeaderMap::new()).await;
            if let Ok(response) = response {
                assert_eq!(body(response).await, "public", "{links} links: {uri}");
            }
        }
    }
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

fn repeated_headers(values: &[(axum::http::header::HeaderName, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();

    for (name, value) in values {
        headers.append(name, HeaderValue::from_str(value).unwrap());
    }

    headers
}

async fn body(response: Response) -> axum::body::Bytes {
    to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
}
