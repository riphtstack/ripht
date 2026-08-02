//! Engine state-machine coverage: wrong-thread rejection, between-requests
//! thread migration, and the shutdown latch.
//!
//! These probes poison the process-wide engine — the shutdown latch is
//! permanent for the process — so they live in their own integration-test
//! binary, which cargo runs as a separate process from `tests/sapi.rs`.
//! Ordering matters (the foreign-thread probe needs a live pinned thread,
//! migration needs a dead one, and shutdown must come last), so the whole
//! sequence is a single test function.

use std::path::PathBuf;
use std::sync::mpsc;

use ripht_php_sapi::{
    finish_current_request, ExecutionError, RiphtSapi, SapiError, WebRequest,
};

fn php_script_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

#[test]
fn engine_rejects_foreign_threads_migrates_then_latches_shut_down() {
    // Pin the engine to a worker thread that initializes it, proves a
    // request, then parks until this thread has run the foreign-thread
    // probes against the still-live pin.
    let (probe_done_tx, probe_done_rx) = mpsc::channel::<()>();
    let (pinned_ready_tx, pinned_ready_rx) = mpsc::channel::<()>();

    let pinned = std::thread::spawn(move || {
        let php = RiphtSapi::try_instance().expect("engine should initialize");
        let exec = WebRequest::get()
            .build(php_script_path("hello.php"))
            .expect("failed to build WebRequest");
        let result = php
            .execute(exec)
            .expect("execute on the pinned thread should succeed");
        assert!(result
            .body_string()
            .contains("Hello"));

        pinned_ready_tx
            .send(())
            .expect("main thread should be waiting");
        probe_done_rx
            .recv()
            .expect("main thread should signal probe completion");
    });

    pinned_ready_rx
        .recv()
        .expect("pinned thread should initialize");

    // While the pinned thread lives, this thread is foreign: typed
    // rejection, and request finalization is a no-op.
    let foreign_instance = RiphtSapi::try_instance().err();
    assert!(
        matches!(foreign_instance, Some(SapiError::WrongThread)),
        "try_instance off the pinned thread should fail with WrongThread, \
         got {foreign_instance:?}"
    );
    assert!(
        !finish_current_request(),
        "finish_current_request should be a no-op off the pinned thread"
    );

    probe_done_tx
        .send(())
        .expect("pinned thread should be parked");
    pinned
        .join()
        .expect("pinned thread should exit cleanly");

    // The pinned thread has exited: this thread re-pins between requests.
    let php = RiphtSapi::try_instance()
        .expect("engine should migrate to this thread after the pin died");

    // Migration proof for stack-limit detection: unbounded recursion on the
    // migrated thread must end in PHP's graceful stack/fatal handling, not a
    // process crash. Stale stack bounds from the dead thread would surface
    // here as a segfault (killing this test binary) or as the script
    // reaching its "unreachable" tail.
    let exec = WebRequest::get()
        .build(php_script_path("stack_probe.php"))
        .expect("failed to build stack probe request");
    let result = php
        .execute(exec)
        .expect("stack probe should complete as a PHP-level failure");
    assert!(
        !result
            .body_string()
            .contains("unreachable"),
        "unbounded recursion must not run to completion"
    );
    assert!(
        result.exit_status() != 0 || result.status_code() >= 500,
        "stack probe should surface a PHP failure, got exit={} status={}",
        result.exit_status(),
        result.status_code()
    );

    // A normal request still succeeds on the migrated thread.
    let exec = WebRequest::get()
        .build(php_script_path("hello.php"))
        .expect("failed to build post-migration WebRequest");
    let result = php
        .execute(exec)
        .expect("execute after migration should succeed");
    assert!(result
        .body_string()
        .contains("Hello"));

    let executor = php
        .executor()
        .expect("executor should be available before shutdown");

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
