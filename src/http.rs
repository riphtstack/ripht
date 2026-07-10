use axum::body::Body;
use axum::http::header::{
    CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, LAST_MODIFIED, RANGE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;

use crate::StaticPlan;

pub fn static_response(plan: StaticPlan, headers: &HeaderMap, method: &str) -> Response {
    let path = plan.path.clone().unstrict();
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(_) => {
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to stat file\n");
        }
    };

    if let Some(response) = conditional_response(&plan, headers) {
        return response;
    }

    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => {
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to read file\n");
        }
    };

    let range = if plan.range_enabled {
        match headers.get(RANGE).and_then(|value| value.to_str().ok()) {
            Some(value) => parse_range(value, bytes.len()),
            None => Ok(None),
        }
    } else {
        Ok(None)
    };

    let mut status = StatusCode::OK;
    let mut body = bytes.as_slice();
    let mut content_range = None;

    match range {
        Ok(Some((start, end))) => {
            status = StatusCode::PARTIAL_CONTENT;
            body = &bytes[start..=end];
            content_range = Some(format!("bytes {start}-{end}/{}", bytes.len()));
        }
        Ok(None) => {}
        Err(_) => {
            let mut response = text_response(StatusCode::RANGE_NOT_SATISFIABLE, "invalid range\n");
            response.headers_mut().insert(
                CONTENT_RANGE,
                header_value(format!("bytes */{}", bytes.len())),
            );

            return response;
        }
    }

    let response_body = if method == "HEAD" {
        Body::empty()
    } else {
        Body::from(body.to_vec())
    };

    let mut response = Response::builder()
        .status(status)
        .body(response_body)
        .expect("static response can be built");
    let response_headers = response.headers_mut();

    response_headers.insert(CONTENT_TYPE, header_value(plan.mime));
    response_headers.insert(CONTENT_LENGTH, header_value(body.len().to_string()));

    if let Some(encoding) = plan.encoding {
        response_headers.insert(CONTENT_ENCODING, header_value(encoding));
    }

    if let Some(etag) = plan.etag {
        response_headers.insert(ETAG, header_value(etag));
    }

    if let Some(last_modified) = plan.last_modified {
        response_headers.insert(LAST_MODIFIED, header_value(last_modified));
    } else if let Some(value) = metadata.modified().ok().map(httpdate::fmt_http_date) {
        response_headers.insert(LAST_MODIFIED, header_value(value));
    }

    if let Some(range) = content_range {
        response_headers.insert(CONTENT_RANGE, header_value(range));
    }

    response
}

fn conditional_response(plan: &StaticPlan, headers: &HeaderMap) -> Option<Response> {
    if !plan.conditional_enabled {
        return None;
    }

    if let (Some(etag), Some(value)) = (
        plan.etag.as_deref(),
        headers
            .get(IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok()),
    ) && value
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == etag || candidate == "*")
    {
        return Some(not_modified_response(plan));
    }

    if let (Some(last_modified), Some(value)) = (
        plan.last_modified.as_deref(),
        headers
            .get(IF_MODIFIED_SINCE)
            .and_then(|value| value.to_str().ok()),
    ) && let (Ok(request_time), Ok(file_time)) = (
        httpdate::parse_http_date(value),
        httpdate::parse_http_date(last_modified),
    ) && request_time >= file_time
    {
        return Some(not_modified_response(plan));
    }

    None
}

fn not_modified_response(plan: &StaticPlan) -> Response {
    let mut response = Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .body(Body::empty())
        .expect("304 response can be built");
    let headers = response.headers_mut();

    if let Some(etag) = &plan.etag {
        headers.insert(ETAG, header_value(etag));
    }

    if let Some(last_modified) = &plan.last_modified {
        headers.insert(LAST_MODIFIED, header_value(last_modified));
    }

    response
}

fn parse_range(header: &str, len: usize) -> Result<Option<(usize, usize)>, ()> {
    let Some(spec) = header.strip_prefix("bytes=") else {
        return Err(());
    };

    if spec.contains(',') {
        return Err(());
    }

    let Some((start, end)) = spec.split_once('-') else {
        return Err(());
    };

    if len == 0 {
        return Err(());
    }

    if start.is_empty() {
        let suffix = end.parse::<usize>().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }

        let start = len.saturating_sub(suffix);
        return Ok(Some((start, len - 1)));
    }

    let start = start.parse::<usize>().map_err(|_| ())?;
    let end = if end.is_empty() {
        len - 1
    } else {
        end.parse::<usize>().map_err(|_| ())?
    };

    if start >= len || end < start {
        return Err(());
    }

    Ok(Some((start, end.min(len - 1))))
}

fn text_response(status: StatusCode, body: &'static str) -> Response {
    let mut response = Response::builder()
        .status(status)
        .body(Body::from(body))
        .expect("text response can be built");

    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );

    response
}

fn header_value(value: impl AsRef<str>) -> HeaderValue {
    HeaderValue::from_str(value.as_ref()).unwrap_or_else(|_| HeaderValue::from_static(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::to_bytes;
    use tempfile::TempDir;

    use crate::{ResolverConfig, ServePlan, ServeRequest, ServeResolver};

    fn fixture() -> (TempDir, ServeResolver) {
        let temp = TempDir::new().expect("tempdir");
        let public = temp.path().join("public");

        std::fs::create_dir_all(public.join("assets")).expect("assets dir");
        std::fs::write(public.join("index.php"), "<?php echo 'front';").expect("front");
        std::fs::write(public.join("assets/app.css"), "body{}").expect("css");

        let resolver =
            ServeResolver::new(temp.path(), &ResolverConfig::default()).expect("resolver");

        (temp, resolver)
    }

    fn static_plan(resolver: &ServeResolver) -> StaticPlan {
        let ServePlan::StaticFile(plan) = resolver.resolve(&ServeRequest::get("/assets/app.css"))
        else {
            panic!("expected static file");
        };

        plan
    }

    #[tokio::test]
    async fn head_keeps_headers_without_body() {
        let (_temp, resolver) = fixture();
        let response = static_response(static_plan(&resolver), &HeaderMap::new(), "HEAD");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_LENGTH).unwrap(),
            HeaderValue::from_static("6")
        );
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn range_returns_partial_content() {
        let (_temp, resolver) = fixture();
        let mut headers = HeaderMap::new();
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-3"));

        let response = static_response(static_plan(&resolver), &headers, "GET");

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers().get(CONTENT_RANGE).unwrap(),
            HeaderValue::from_static("bytes 0-3/6")
        );
        assert_eq!(
            &to_bytes(response.into_body(), 1024).await.unwrap()[..],
            b"body"
        );
    }

    #[test]
    fn matching_etag_returns_not_modified() {
        let (_temp, resolver) = fixture();
        let plan = static_plan(&resolver);
        let mut headers = HeaderMap::new();
        headers.insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(plan.etag.as_deref().unwrap()).expect("etag header"),
        );

        let response = static_response(plan, &headers, "GET");

        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert!(response.headers().contains_key(ETAG));
    }
}
