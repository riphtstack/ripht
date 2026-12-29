use super::router::*;
use super::*;

use std::fs;

use axum::body::to_bytes;
use http_body_util::BodyExt;
use tempfile::TempDir;

use crate::{ResolverConfig, ServePlan, ServeRequest, ServeResolver, SymlinkPolicy};

#[tokio::test]
async fn ordinary_body_arrives_in_chunks_and_ends_with_its_last_byte() {
    let mut body = OrdinaryResponseBody {
        remaining: Bytes::from(vec![b'x'; STREAM_CHUNK_SIZE + 1]),
        buffer_lease: None,
    };

    for (length, left) in [(STREAM_CHUNK_SIZE, 1), (1, 0)] {
        let frame = body
            .frame()
            .await
            .expect("body frame")
            .expect("infallible body")
            .into_data()
            .expect("data frame");

        assert_eq!(frame.len(), length);
        assert_eq!(body.size_hint().exact(), Some(left));
        assert_eq!(body.is_end_stream(), left == 0);
    }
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
fn each_byte_budget_is_four_times_its_limit_or_at_least_that() {
    let bytes = |count| NonZeroUsize::new(count).expect("byte count");
    let config = HostRouterConfig::new(bytes(1))
        .request_body_limit(bytes(8))
        .response_buffer_limit(bytes(4));
    assert_eq!(config.request_body_limits().budget.limit, 32);
    assert_eq!(config.response_budget().limit, 16);

    let config = config
        .request_body_budget(bytes(9))
        .response_buffer_budget(bytes(12));
    assert_eq!(config.request_body_limits().budget.limit, 9);
    assert_eq!(config.response_budget().limit, 12);

    let config = config
        .request_body_budget(bytes(1))
        .response_buffer_budget(bytes(1));
    assert_eq!(config.request_body_limits().budget.limit, 8);
    assert_eq!(config.response_budget().limit, 4);
}

/// An upload read against `limits`, and the sender of its chunks.
fn upload(
    limits: &RequestBodyLimits,
) -> (
    tokio::sync::mpsc::Sender<io::Result<Bytes>>,
    tokio::task::JoinHandle<Result<usize, RequestBodyError>>,
) {
    let (chunks, received) = tokio::sync::mpsc::channel(1);
    let body = Body::from_stream(ReceiverStream::new(received));
    let limits = limits.clone();
    let read = tokio::spawn(async move {
        read_request_body(body, &HeaderMap::new(), &limits)
            .await
            .map(|body| body.bytes.len())
    });

    (chunks, read)
}

/// Room for 1,000 bytes, whether from one upload or from several.
fn narrow_body_limits() -> RequestBodyLimits {
    let bytes = NonZeroUsize::new(1000).expect("byte count");

    HostRouterConfig::new(bytes)
        .request_body_budget(bytes)
        .request_body_timeout(Duration::from_secs(60))
        .request_body_limits()
}

fn chunk(length: usize) -> io::Result<Bytes> {
    Ok(Bytes::from(vec![b'x'; length]))
}

async fn refused_upload(limits: &RequestBodyLimits) {
    let (chunks, read) = upload(limits);
    for _ in 0..8 {
        chunks.send(chunk(100)).await.expect("chunk");
    }
    assert!(matches!(
        read.await.expect("upload"),
        Err(RequestBodyError::BudgetExhausted)
    ));
}

/// The clock is paused in these tests: it moves only while every task waits.
#[tokio::test(start_paused = true)]
async fn a_trickling_upload_makes_room_for_a_refused_one() {
    let limits = narrow_body_limits();
    let (chunks, read) = upload(&limits);
    chunks.send(chunk(700)).await.expect("chunk");
    for second in (0..350).step_by(50) {
        chunks.send(chunk(1)).await.expect("chunk");
        if second == 200 {
            refused_upload(&limits).await;
        }
        tokio::time::sleep(Duration::from_secs(50)).await;
    }
    assert!(!read.is_finished(), "no upload was refused since 300 s");

    let refused_at = tokio::time::Instant::now();
    refused_upload(&limits).await;
    assert!(matches!(
        read.await.expect("upload"),
        Err(RequestBodyError::TimedOut)
    ));
    assert_eq!(refused_at.elapsed(), Duration::ZERO);

    let (chunks, read) = upload(&limits);
    chunks.send(chunk(800)).await.expect("chunk");
    drop(chunks);
    assert_eq!(read.await.expect("upload").expect("the next upload"), 800);
}

#[tokio::test(start_paused = true)]
async fn an_upload_that_keeps_up_outlives_every_refusal() {
    let limits = narrow_body_limits();
    let (chunks, read) = upload(&limits);
    chunks.send(chunk(700)).await.expect("chunk");
    for _ in 0..40 {
        chunks.send(chunk(2)).await.expect("chunk");
        refused_upload(&limits).await;
        tokio::time::sleep(Duration::from_secs(50)).await;
    }
    drop(chunks);

    assert_eq!(read.await.expect("upload").expect("a slow upload"), 780);
}

#[tokio::test(start_paused = true)]
async fn a_trickling_upload_goes_on_while_none_is_refused() {
    let (chunks, read) = upload(&narrow_body_limits());
    for _ in 0..40 {
        chunks.send(chunk(1)).await.expect("chunk");
        tokio::time::sleep(Duration::from_secs(50)).await;
    }
    drop(chunks);

    assert_eq!(read.await.expect("upload").expect("a slow upload"), 40);
}

#[test]
fn response_buffer_budget_rejects_oversubscription_and_releases() {
    let budget = Arc::new(ByteBudget::new(4));
    let mut first = ByteLease::new(budget.clone());
    let mut second = ByteLease::new(budget.clone());

    assert!(first.try_reserve(2));
    assert!(second.try_reserve(2));
    assert!(!second.try_reserve(1));

    drop(first);

    assert!(second.try_reserve(2));
    drop(second);
    assert_eq!(budget.used.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn response_buffer_lease_releases_after_body_drain() {
    let budget = Arc::new(ByteBudget::new(4));
    let mut lease = ByteLease::new(budget.clone());
    assert!(lease.try_reserve(4));
    let mut body = OrdinaryResponseBody {
        remaining: Bytes::from_static(b"body"),
        buffer_lease: Some(lease),
    };

    assert_eq!(budget.used.load(Ordering::Acquire), 4);
    assert!(body.frame().await.expect("body frame").is_ok());
    assert!(body.frame().await.is_none());
    assert_eq!(budget.used.load(Ordering::Acquire), 0);
}

#[test]
fn response_head_preserves_repeated_end_to_end_headers() {
    let head = project_response_head(
        200,
        vec![
            ("set-cookie".to_string(), b"one=1".to_vec()),
            ("set-cookie".to_string(), b"two=\xe9".to_vec()),
            ("content-type".to_string(), b"text/plain".to_vec()),
        ],
    )
    .expect("response head");

    assert_eq!(
        head.headers
            .get_all("set-cookie")
            .iter()
            .map(HeaderValue::as_bytes)
            .collect::<Vec<_>>(),
        [b"one=1".as_slice(), b"two=\xe9"]
    );
    assert!(!head.streaming);
}

/// `HeaderMap::insert` panics in a map that is full.
#[test]
fn an_accepted_response_head_has_room_for_the_servers_own_headers() {
    let accepted = (24_560..=24_580)
        .filter_map(|names| {
            let fields = (0..names)
                .map(|number| (format!("x-{number}"), b"1".to_vec()))
                .collect();
            project_response_head(200, fields).ok()
        })
        .map(|mut head| {
            for name in [CONTENT_LENGTH, DATE, http::header::CONNECTION] {
                head.headers.insert(name, HeaderValue::from_static("1"));
            }
        })
        .count();

    assert!(accepted > 0, "24,560 names are accepted");
}

#[test]
fn response_head_rejects_unsafe_final_metadata() {
    assert!(project_response_head(103, Vec::new()).is_err());
    assert!(project_response_head(999, Vec::new()).is_err());
    assert!(
        project_response_head(
            200,
            vec![("transfer-encoding".to_string(), b"chunked".to_vec())]
        )
        .is_err()
    );
    assert!(
        project_response_head(
            200,
            vec![
                ("content-type".to_string(), b"text/plain".to_vec()),
                ("content-type".to_string(), b"text/html".to_vec()),
            ],
        )
        .is_err()
    );
}

#[test]
fn response_head_keeps_a_declared_length_only_where_it_describes_the_response() {
    for (status, content_type, sent) in [
        (200, "text/plain", Some("42")),
        (200, "text/event-stream; charset=utf-8", None),
        (204, "text/plain", None),
        (205, "text/plain", Some("0")),
        (304, "text/plain", Some("42")),
    ] {
        let head = project_response_head(
            status,
            vec![
                ("content-type".to_string(), content_type.as_bytes().to_vec()),
                ("content-length".to_string(), b"42".to_vec()),
            ],
        )
        .expect("response head");
        let length = head.headers.get(CONTENT_LENGTH);

        assert_eq!(
            length.map(|length| length.to_str().expect("length text")),
            sent,
            "{status} {content_type}"
        );
    }
}

fn granted(status: u16, extra: &[(&str, &str)]) -> (ProjectedHead, Option<String>) {
    let mut fields = vec![("content-type".to_string(), b"text/event-stream".to_vec())];

    fields.extend(
        extra
            .iter()
            .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec())),
    );

    let head = project_response_head(status, fields).expect("a valid head");
    let channel = granted_channel(&head);

    (head, channel)
}

#[test]
fn a_grant_is_lifted_out_of_the_head_and_held_only_where_it_can_be() {
    let (head, channel) = granted(200, &[("Ripht-Stream", "orders.7")]);

    assert_eq!(channel.as_deref(), Some("orders.7"));
    assert!(!head.headers.contains_key(RIPHT_STREAM));

    for (status, extra) in [
        (200, &[("ripht-stream", "a"), ("ripht-stream", "b")][..]),
        (200, &[("ripht-stream", "has space")][..]),
        (404, &[("ripht-stream", "orders")][..]),
        (500, &[("ripht-stream", "orders")][..]),
    ] {
        let (head, channel) = granted(status, extra);

        assert_eq!(channel, None, "{status} {extra:?}");
        assert!(!head.headers.contains_key(RIPHT_STREAM));
    }

    let html = project_response_head(
        200,
        vec![
            ("content-type".to_string(), b"text/html".to_vec()),
            ("ripht-stream".to_string(), b"orders".to_vec()),
        ],
    )
    .expect("a valid head");

    assert_eq!(granted_channel(&html), None);
    assert!(!html.headers.contains_key(RIPHT_STREAM));
}

/// Plain SSE appended to encoded bytes cannot be decoded.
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

        let (head, channel) = granted(200, &extra);

        assert_eq!(channel.is_some(), holds, "{encodings:?}");
        assert!(!head.headers.contains_key(RIPHT_STREAM));
    }
}

#[test]
fn response_head_requires_one_canonical_content_length() {
    for value in ["", "00", "+1", "1, 1", " 1"] {
        assert!(
            project_response_head(200, vec![("content-length".to_string(), value.into())],)
                .is_err(),
            "{value:?} must be rejected"
        );
    }
    assert!(
        project_response_head(
            200,
            vec![
                ("content-length".to_string(), b"1".to_vec()),
                ("content-length".to_string(), b"1".to_vec()),
            ],
        )
        .is_err()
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
async fn a_file_dated_before_1970_is_sent_whole_whatever_the_condition() {
    const EPOCH: &str = "Thu, 01 Jan 1970 00:00:00 GMT";

    let fixture = Fixture::new();
    let plan = fixture.plan("");
    fs::File::options()
        .write(true)
        .open(fixture._temp.path().join("public/assets/app.css"))
        .and_then(|file| file.set_modified(UNIX_EPOCH - Duration::from_secs(1)))
        .expect("modification time");

    for condition in [
        headers(&[]),
        headers(&[(IF_MODIFIED_SINCE, EPOCH)]),
        headers(&[(IF_UNMODIFIED_SINCE, EPOCH)]),
        headers(&[(IF_NONE_MATCH, "W/\"6-0-0\"")]),
        headers(&[(RANGE, "bytes=0-1"), (IF_RANGE, EPOCH)]),
    ] {
        let response = static_response(plan.clone(), &Method::GET, &condition)
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK, "{condition:?}");
        assert!(!response.headers().contains_key(LAST_MODIFIED));
        assert!(!response.headers().contains_key(ETAG));
        assert_eq!(body(response).await.as_ref(), b"body{}");
    }
}

/// macOS and most Linux file systems store no year after 9999.
#[test]
fn an_http_date_ends_with_the_year_9999() {
    let last = Duration::from_secs(253_402_300_799);

    assert_eq!(
        httpdate::fmt_http_date(UNIX_EPOCH + last),
        "Fri, 31 Dec 9999 23:59:59 GMT"
    );
    assert_eq!(since_1970(UNIX_EPOCH + last), Some(last));
    assert_eq!(since_1970(UNIX_EPOCH + last + Duration::from_secs(1)), None);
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
    for directory in [".git/objects", ".git/pages", "pages", "real"] {
        fs::create_dir_all(public.join(directory)).expect("directory");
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
        symlink(target, public.join(link)).expect("directory link");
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

/// The link may lead to a file the resolver refuses, such as `.env`.
#[cfg(unix)]
#[tokio::test]
async fn a_link_put_in_place_after_the_check_is_not_followed() {
    for policy in [SymlinkPolicy::Deny, SymlinkPolicy::DenyEscape] {
        for (replaced, target) in [
            ("assets/app.css", ".env"),
            ("assets/app.css", "../.env"),
            ("assets/app.css", "../../outside.txt"),
            ("assets", ".git"),
        ] {
            let fixture = Fixture::with_symlink_policy(policy);
            let plan = fixture.plan("");
            let public = fixture._temp.path().join("public");
            fs::create_dir(public.join(".git")).expect("hidden directory");
            fs::write(public.join(".git/app.css"), "secret").expect("hidden file");
            fs::write(public.join(".env"), "secret").expect("hidden file");
            fs::write(public.join("assets/.env"), "secret").expect("hidden file");
            fs::write(public.join("../outside.txt"), "secret").expect("outside file");
            fs::rename(public.join(replaced), public.join("moved")).expect("move away");
            std::os::unix::fs::symlink(target, public.join(replaced)).expect("link");

            let error = static_response(plan, &Method::GET, &HeaderMap::new())
                .await
                .expect_err("a link is not followed");

            assert_eq!(
                static_error_response(error).status(),
                StatusCode::FORBIDDEN,
                "{policy:?} {replaced}"
            );
        }
    }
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
