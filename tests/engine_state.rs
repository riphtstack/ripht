//! Engine state-machine coverage: wrong-thread rejection and the shutdown
//! latch.
//!
//! These probes poison the process-wide engine — the shutdown latch is
//! permanent for the process — so they live in their own integration-test
//! binary, which cargo runs as a separate process from `tests/sapi.rs`.
//! Ordering matters (the foreign-thread probe must run before shutdown), so
//! the whole sequence is a single test function.

use std::path::PathBuf;

use ripht_php_sapi::{
    finish_current_request, ExecutionError, RiphtSapi, SapiError, WebRequest,
};

fn php_script_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

#[test]
fn engine_rejects_foreign_threads_then_latches_shut_down() {
    // Initialize on this thread; it becomes the engine's only valid thread.
    let php = RiphtSapi::try_instance().expect("engine should initialize");
    let executor = php
        .executor()
        .expect("executor should be available before shutdown");

    // Foreign thread: typed rejection, and request finalization is a no-op.
    let (foreign_instance, foreign_finish) = std::thread::spawn(|| {
        (RiphtSapi::try_instance().err(), finish_current_request())
    })
    .join()
    .expect("foreign thread should not panic");

    assert!(
        matches!(foreign_instance, Some(SapiError::WrongThread)),
        "try_instance off the init thread should fail with WrongThread, \
         got {foreign_instance:?}"
    );
    assert!(
        !foreign_finish,
        "finish_current_request should be a no-op off the init thread"
    );

    // The engine still executes normally on the init thread.
    let exec = WebRequest::get()
        .build(php_script_path("hello.php"))
        .expect("failed to build WebRequest");
    let result = php
        .execute(exec)
        .expect("execute before shutdown should succeed");
    assert!(result
        .body_string()
        .contains("Hello"));

    // Shut down: the latch is permanent for this process.
    RiphtSapi::shutdown();
    assert!(
        !php.is_initialized(),
        "is_initialized should be false after shutdown"
    );

    let exec = WebRequest::get()
        .build(php_script_path("hello.php"))
        .expect("failed to build post-shutdown WebRequest");
    let error = executor
        .execute(exec)
        .expect_err("execute after shutdown should fail");
    assert!(
        matches!(error, ExecutionError::ShutDown),
        "execute after shutdown should fail with ShutDown, got {error:?}"
    );

    let error = RiphtSapi::try_instance()
        .err()
        .expect("try_instance after shutdown should fail");
    assert!(
        matches!(error, SapiError::ShutDown),
        "try_instance after shutdown should fail with ShutDown, got {error:?}"
    );

    // A second shutdown is a harmless no-op.
    RiphtSapi::shutdown();
}
