//! Engine state-machine coverage: wrong-thread rejection, between-requests
//! thread migration, and the shutdown latch.
//!
//! These probes poison the process-wide engine — the shutdown latch is
//! permanent for the process — so they live in their own integration-test
//! binary, which cargo runs as a separate process from `tests/sapi.rs`.
//! Ordering matters (the foreign-thread probe needs a live pinned thread,
//! migration needs a dead one, and shutdown must come last), so the whole
//! sequence is a single test function.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    native, ExecutionError, RiphtSapi, SapiConfig, SapiError, WebRequest,
};

/// Set by the parking native once it holds the engine.
static PARKED: AtomicBool = AtomicBool::new(false);
/// Set by the probing thread to let the parking native return.
static RELEASE: AtomicBool = AtomicBool::new(false);

static PARK_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Bool, 0)];
static FALLBACK_ARGINFO: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::Bool, 0)];

/// Holds the engine on the calling thread until the probe says otherwise.
///
/// A native runs *inside* Ripht rather than inside PHP, which is the state the
/// exclusion rule is about: while this is parked, another thread entering is
/// genuine concurrency and must be refused.
unsafe extern "C" fn zif_ripht_engine_park(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` holds callback-scoped engine authority and contains all panics.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            PhpValue::Bool(false),
            |_| {
                PARKED.store(true, Ordering::Release);

                // Bounded so a regression fails the test instead of hanging the
                // whole suite behind a native that never returns.
                let deadline = Instant::now() + Duration::from_secs(10);
                while !RELEASE.load(Ordering::Acquire)
                    && Instant::now() < deadline
                {
                    std::hint::spin_loop();
                }

                Ok(PhpValue::Bool(true))
            },
        )
    };
}

unsafe extern "C" fn zif_ripht_missing_frame_fallback(
    _execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies the return slot. Passing a null call frame is the
    // malformed-input fixture: `invoke` must write the guarded fallback before
    // returning `MissingCallFrame`, and the handler must never run.
    let _ = unsafe {
        native::invoke(
            std::ptr::null_mut(),
            return_value,
            PhpValue::Bool(true),
            |_| panic!("malformed call frame must not reach the handler"),
        )
    };
}

fn park_native() -> &'static [Function] {
    static FUNCTIONS: [Function; 2] = [
        // SAFETY: the name and arginfo are statics with process lifetime, and
        // the handler uses the PHP native ABI with its own failure path.
        unsafe {
            Function::new_unchecked(
                c"ripht_engine_park".as_ptr(),
                zif_ripht_engine_park,
                PARK_ARGINFO.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: the name and arginfo are process-lifetime statics; the
        // handler deliberately supplies a malformed frame to the safe wrapper.
        unsafe {
            Function::new_unchecked(
                c"ripht_missing_frame_fallback".as_ptr(),
                zif_ripht_missing_frame_fallback,
                FALLBACK_ARGINFO
                    .as_ptr()
                    .cast(),
                0,
            )
        },
    ];

    &FUNCTIONS
}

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

    RiphtSapi::configure(SapiConfig::default().native_functions(park_native()))
        .expect("configure should precede the first instance");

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

        // Park inside a native. The engine is held by this thread and is not
        // handed to PHP, so a second thread entering now is real overlap.
        let exec = WebRequest::get()
            .build(php_script_path("engine_occupancy.php"))
            .expect("failed to build parking request");
        let parked = php
            .execute(exec)
            .expect("parking request should complete");
        assert!(parked
            .body_string()
            .contains("parked"));

        probe_done_rx
            .recv()
            .expect("main thread should signal probe completion");
    });

    pinned_ready_rx
        .recv()
        .expect("pinned thread should initialize");

    // Wait for the pinned thread to be provably inside engine code.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !PARKED.load(Ordering::Acquire) && Instant::now() < deadline {
        std::hint::spin_loop();
    }
    assert!(
        PARKED.load(Ordering::Acquire),
        "pinned thread should have parked inside the engine"
    );

    // The engine excludes concurrent callers, not foreign ones. An execution
    // is actively inside Ripht on the pinned thread, so starting a second one
    // here is refused with a typed error. Serialized carrier movement is legal
    // only while Ripht has handed occupancy back to PHP; the private state
    // machine fixture proves that distinct InPhp case directly.
    let foreign_instance = RiphtSapi::try_instance().err();
    assert!(
        matches!(foreign_instance, Some(SapiError::WrongThread)),
        "try_instance while another thread is inside the engine should fail \
         with WrongThread, got {foreign_instance:?}"
    );
    RELEASE.store(true, Ordering::Release);
    probe_done_tx
        .send(())
        .expect("pinned thread should be parked");
    pinned
        .join()
        .expect("pinned thread should exit cleanly");

    // The engine is idle again, so this thread may claim it. Migration is
    // safe because non-ZTS globals are process-wide, not thread-affine.
    let php = RiphtSapi::try_instance()
        .expect("engine should migrate to this thread once idle");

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
