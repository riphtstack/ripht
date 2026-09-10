//! Engine state-machine coverage: wrong-thread rejection, sequential carrier
//! execution, recovery, and the shutdown latch.
//!
//! These probes poison the process-wide engine — the shutdown latch is
//! permanent for the process — so they live in their own integration-test
//! binary, which cargo runs as a separate process from `tests/sapi.rs`.
//! The named carrier owns initialization, requests, recovery, and shutdown.
//! The libtest thread only attempts a concurrent entry while that carrier is
//! parked inside a native function.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    ExecutionError, RiphtSapi, SapiConfig, SapiError, WebRequest, native,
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
fn engine_rejects_overlap_and_recovers_on_its_carrier() {
    PARKED.store(false, Ordering::Release);
    RELEASE.store(false, Ordering::Release);

    let (carrier_ready_tx, carrier_ready_rx) = mpsc::channel::<()>();
    let carrier = std::thread::Builder::new()
        .name("ripht-php-engine-state".to_owned())
        .spawn(move || {
            assert_eq!(
                std::thread::current().name(),
                Some("ripht-php-engine-state")
            );

            native::configure(
                SapiConfig::default().sapi_name("embed"),
                park_native(),
            )
            .expect("configure should precede the first instance");

            let php =
                RiphtSapi::try_instance().expect("engine should initialize");
            let exec = WebRequest::get()
                .build(php_script_path("hello.php"))
                .expect("failed to build WebRequest");
            let result = php
                .execute(exec)
                .expect("first carrier request should succeed");
            assert!(result.body_string().contains("Hello"));

            carrier_ready_tx
                .send(())
                .expect("main thread should be waiting");

            let exec = WebRequest::get()
                .build(php_script_path("engine_occupancy.php"))
                .expect("failed to build parking request");
            let parked = php
                .execute(exec)
                .expect("parking request should complete");
            assert!(parked.body_string().contains("parked"));

            let exec = WebRequest::get()
                .build(php_script_path("stack_probe.php"))
                .expect("failed to build stack probe request");
            let result = php
                .execute(exec)
                .expect("stack probe should complete as a PHP-level failure");
            assert!(
                !result.body_string().contains("unreachable"),
                "unbounded recursion must not run to completion"
            );
            assert!(
                result.exit_status() != 0 || result.status_code() >= 500,
                "stack probe should surface a PHP failure, got exit={} status={}",
                result.exit_status(),
                result.status_code()
            );

            let exec = WebRequest::get()
                .build(php_script_path("hello.php"))
                .expect("failed to build recovery WebRequest");
            let result = php
                .execute(exec)
                .expect("execute after the overlap probe should succeed");
            assert!(result.body_string().contains("Hello"));

            let executor = php
                .executor()
                .expect("executor should be available before shutdown");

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

            RiphtSapi::shutdown();
        })
        .expect("failed to spawn the engine carrier");

    carrier_ready_rx
        .recv()
        .expect("carrier should initialize the engine");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !PARKED.load(Ordering::Acquire) && Instant::now() < deadline {
        std::hint::spin_loop();
    }
    assert!(
        PARKED.load(Ordering::Acquire),
        "carrier should have parked inside the engine"
    );

    let foreign_instance = RiphtSapi::try_instance().err();
    assert!(
        matches!(foreign_instance, Some(SapiError::WrongThread)),
        "try_instance while the carrier is inside the engine should fail with \
         WrongThread, got {foreign_instance:?}"
    );

    RELEASE.store(true, Ordering::Release);
    carrier
        .join()
        .expect("engine carrier should recover and shut down cleanly");
}
