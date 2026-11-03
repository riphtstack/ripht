//! A failed request startup retires the engine even when the request's
//! teardown panics: the retire comes first.
//!
//! Its own binary: retirement is permanent for the process.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;

use ripht_php_sapi::{
    AbortReason, ExecutionError, ExecutionOptions, ResponseHeader,
    ResponseSink, RiphtSapi, SapiConfig, SinkResult, WebRequest,
};

/// Request state whose destructor misbehaves, like host code with a broken `Drop`.
struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        panic!("request state destructor panicked");
    }
}

struct DiscardSink;

impl ResponseSink for DiscardSink {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, _bytes: &[u8]) -> SinkResult {
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {}

    fn is_finished(&self) -> bool {
        false
    }
}

#[test]
fn a_panicking_teardown_still_retires_the_engine() {
    RiphtSapi::configure(
        SapiConfig::new()
            .ini_entry("memory_limit", "2M")
            .ini_entry("post_max_size", "64M")
            .ini_entry("max_input_vars", "1000000"),
    )
    .expect("configure precedes the first start()");
    RiphtSapi::start().expect("the engine starts");

    let boundary = "retire-boundary";
    let mut body = String::new();
    for index in 0..60_000 {
        body.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"f[{index}][a][b]\"\r\n\r\nvalue\r\n"
        ));
    }
    body.push_str(&format!("--{boundary}--\r\n"));
    let hello = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/hello.php");
    let request = WebRequest::post()
        .with_content_type(format!("multipart/form-data; boundary={boundary}"))
        .with_body(body.into_bytes())
        .build(&hello)
        .unwrap();

    let failed = catch_unwind(AssertUnwindSafe(|| {
        RiphtSapi::execute_with_sink_and_options(
            request,
            DiscardSink,
            ExecutionOptions::default()
                .with_request_state(Arc::new(PanicOnDrop)),
        )
    }));
    assert!(
        !matches!(failed, Ok(Ok(_))),
        "the oversized body must fail request startup"
    );
    assert!(RiphtSapi::is_retired());
    assert!(matches!(
        RiphtSapi::execute(
            WebRequest::get()
                .build(&hello)
                .unwrap()
        ),
        Err(ExecutionError::EngineRetired)
    ));
}
