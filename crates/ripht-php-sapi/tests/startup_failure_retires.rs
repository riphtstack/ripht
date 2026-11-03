//! A request whose startup fails retires the engine.
//!
//! Request startup parses the body. When that runs out of memory, PHP has
//! published request state it never finished initializing; a later request
//! on the same engine can read it. So the failed request is shut down once,
//! inside PHP's own bailout scope, and every later request is refused.
//!
//! Its own binary: retirement is permanent for the process.

use std::path::PathBuf;

use ripht_php_sapi::{
    ExecutionError, RiphtSapi, SapiConfig, SapiError, WebRequest,
};

fn php_script_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

/// A multipart body whose parsed fields exceed a 2 MiB `memory_limit`.
fn oversized_multipart() -> (String, Vec<u8>) {
    let boundary = "retire-boundary";
    let mut body = String::new();
    for index in 0..60_000 {
        body.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"f[{index}][a][b]\"\r\n\r\nvalue\r\n"
        ));
    }
    body.push_str(&format!("--{boundary}--\r\n"));
    (
        format!("multipart/form-data; boundary={boundary}"),
        body.into_bytes(),
    )
}

#[test]
fn a_failed_request_startup_retires_the_engine() {
    let config = SapiConfig::new()
        .ini_entry("memory_limit", "2M")
        .ini_entry("post_max_size", "64M")
        .ini_entry("max_input_vars", "1000000")
        .ini_entry("max_input_nesting_level", "64");
    RiphtSapi::configure(config).expect("configure precedes the first start()");
    RiphtSapi::start().expect("the engine starts");

    let hello = php_script_path("hello.php");
    let before = RiphtSapi::execute(
        WebRequest::get()
            .build(&hello)
            .unwrap(),
    )
    .expect("a request before the failure runs");
    assert_eq!(before.status_code(), 200);
    assert!(!RiphtSapi::is_retired());

    let (content_type, body) = oversized_multipart();
    let failed = RiphtSapi::execute(
        WebRequest::post()
            .with_content_type(content_type)
            .with_body(body)
            .build(&hello)
            .unwrap(),
    );
    assert!(
        matches!(failed, Err(ExecutionError::StartupFailed)),
        "an out-of-memory body parse fails request startup: {failed:?}"
    );

    let after = RiphtSapi::execute(
        WebRequest::get()
            .build(&hello)
            .unwrap(),
    );
    assert!(
        matches!(after, Err(ExecutionError::EngineRetired)),
        "a request after a failed startup is refused: {after:?}"
    );
    assert!(matches!(
        RiphtSapi::set_ini("precision", "4"),
        Err(SapiError::EngineRetired)
    ));
    assert!(RiphtSapi::is_retired());
    assert!(!RiphtSapi::is_initialized());
    assert!(matches!(RiphtSapi::start(), Err(SapiError::EngineRetired)));
}
