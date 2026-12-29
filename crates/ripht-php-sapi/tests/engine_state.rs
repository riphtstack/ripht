//! Engine state-machine coverage: wrong-thread rejection, sequential
//! execution, recovery, and the shutdown latch.
//!
//! These probes poison the process-wide engine — the shutdown latch is
//! permanent for the process — so they live in their own integration-test
//! binary, which cargo runs as a separate process from `tests/sapi.rs`.
//! The named engine thread owns initialization, requests, recovery, and shutdown.
//! The libtest thread only attempts a concurrent entry while that thread is
//! parked inside a native function.

mod support;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    Engine, ExecutionError, SapiConfig, SapiError, WebRequest, native,
};
use support::php_script_path;

/// Set by the parking native once it holds the engine.
static PARKED: AtomicBool = AtomicBool::new(false);
/// Set by the probing thread to let the parking native return.
static RELEASE: AtomicBool = AtomicBool::new(false);

static PARK_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Bool, 0)];
static MISSING_FRAME_ARGINFO: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::Mixed, 0)];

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
    // `invoke_throwing` holds callback-scoped engine authority and contains all panics.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |_| {
            PARKED.store(true, Ordering::Release);

            // Bounded so a regression fails the test instead of hanging the
            // whole suite behind a native that never returns.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !RELEASE.load(Ordering::Acquire) && Instant::now() < deadline
            {
                std::hint::spin_loop();
            }

            Ok(PhpValue::Bool(true))
        })
    };
}

/// Returns `true` to PHP unless the refused call writes `null` over it.
unsafe extern "C" fn zif_ripht_missing_frame(
    _execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    const IS_TRUE: u32 = 3;

    // SAFETY: PHP supplies the return slot, which holds nothing to release.
    // Passing a null call frame is the malformed-input fixture:
    // `invoke_throwing` must write `null` before returning `MissingCallFrame`,
    // and the handler must never run.
    let _ = unsafe {
        (*return_value).type_info = IS_TRUE;
        native::invoke_throwing(std::ptr::null_mut(), return_value, |_| {
            panic!("malformed call frame must not reach the handler")
        })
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
                c"ripht_missing_frame".as_ptr(),
                zif_ripht_missing_frame,
                MISSING_FRAME_ARGINFO
                    .as_ptr()
                    .cast(),
                0,
            )
        },
    ];

    &FUNCTIONS
}

#[test]
fn engine_rejects_overlap_and_recovers_on_its_thread() {
    PARKED.store(false, Ordering::Release);
    RELEASE.store(false, Ordering::Release);

    let (engine_ready_tx, engine_ready_rx) = mpsc::channel::<()>();
    let engine_thread = std::thread::Builder::new()
        .name("ripht-php-engine-state".to_owned())
        .spawn(move || {
            assert_eq!(
                std::thread::current().name(),
                Some("ripht-php-engine-state")
            );

            native::Registrations::new()
                .functions(park_native())
                .configure(SapiConfig::default())
                .expect("configure should precede the first start");

            Engine::start().expect("engine should initialize");
            let exec = WebRequest::get()
                .build(php_script_path("hello.php"))
                .expect("failed to build WebRequest");
            let result = Engine::execute(exec)
                .expect("first engine-thread request should succeed");
            assert!(result.text().contains("Hello"));

            engine_ready_tx
                .send(())
                .expect("main thread should be waiting");

            let exec = WebRequest::get()
                .build(php_script_path("engine_occupancy.php"))
                .expect("failed to build parking request");
            let parked = Engine::execute(exec)
                .expect("parking request should complete");
            assert!(parked.text().contains("parked"));

            let exec = WebRequest::get()
                .build(php_script_path("stack_probe.php"))
                .expect("failed to build stack probe request");
            let result = Engine::execute(exec)
                .expect("stack probe should complete as a PHP-level failure");
            assert!(
                !result.text().contains("unreachable"),
                "unbounded recursion must not run to completion"
            );
            assert!(
                result.exit_status() != 0 || result.status() >= 500,
                "stack probe should surface a PHP failure, got exit={} status={}",
                result.exit_status(),
                result.status()
            );

            let exec = WebRequest::get()
                .build(php_script_path("hello.php"))
                .expect("failed to build recovery WebRequest");
            let result = Engine::execute(exec)
                .expect("execute after the overlap probe should succeed");
            assert!(result.text().contains("Hello"));

            Engine::shutdown();
            assert!(
                !Engine::is_initialized(),
                "is_initialized should be false after shutdown"
            );

            let exec = WebRequest::get()
                .build(php_script_path("hello.php"))
                .expect("failed to build post-shutdown WebRequest");
            let error = Engine::execute(exec)
                .expect_err("execute after shutdown should fail");
            assert!(
                matches!(error, ExecutionError::ShutDown),
                "execute after shutdown should fail with ShutDown, got {error:?}"
            );

            let error = Engine::start().expect_err("start after shutdown should fail");
            assert!(
                matches!(error, SapiError::ShutDown),
                "start after shutdown should fail with ShutDown, got {error:?}"
            );

            Engine::shutdown();
        })
        .expect("failed to spawn the engine thread");

    engine_ready_rx
        .recv()
        .expect("the engine thread should initialize the engine");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !PARKED.load(Ordering::Acquire) && Instant::now() < deadline {
        std::hint::spin_loop();
    }
    assert!(
        PARKED.load(Ordering::Acquire),
        "the engine thread should have parked inside the engine"
    );

    let foreign_start = Engine::start().err();
    assert!(
        matches!(foreign_start, Some(SapiError::WrongThread)),
        "start while the engine thread is inside the engine should fail with \
         WrongThread, got {foreign_start:?}"
    );

    RELEASE.store(true, Ordering::Release);
    engine_thread
        .join()
        .expect("engine thread should recover and shut down cleanly");
}
