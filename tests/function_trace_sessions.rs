//! Manual trace sessions must stay attached to their owning Fiber.
//!
//! This is a separate test binary because PHP starts once per process. The
//! normal tracing tests intentionally use Ripht's automatic execute boundary;
//! this binary disables it so native callbacks can model a persistent host that
//! starts sessions inside independent root Fibers.

use std::ffi::c_void;
use std::path::PathBuf;

use ripht_php_sapi::native::{
    ArgInfo, Call, Function, NativeError, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    begin_trace_session, discard_trace_session, finish_trace_session, native,
    CliRequest, RiphtSapi, SapiConfig, TraceError, TracePatterns,
};

unsafe extern "C" {
    fn ripht_tracer_reset();
    fn ripht_tracer_test_reset_fiber_storage_metrics();
    fn ripht_tracer_test_fail_fiber_storage_allocation(stage: u32);
    fn ripht_tracer_test_fiber_storage_allocations() -> u64;
    fn ripht_tracer_test_fiber_storage_releases() -> u64;
    fn ripht_tracer_test_fiber_storage_bind_failures() -> u64;
    fn ripht_tracer_test_fiber_storage_live_blocks() -> u64;
}

static BEGIN_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];
static FAIL_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Null, 0)];
static FINISH_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::String, 1),
    ArgInfo::required(c"session".as_ptr(), NativeType::Int),
];

unsafe extern "C" fn zif_ripht_trace_test_begin(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `respond_with_value` contains a Rust panic and writes the null fallback.
    unsafe {
        native::respond_with_value(return_value, PhpValue::Null, || {
            let call = Call::try_from_execute_data(execute_data)?;
            call.expect_argc(0)?;
            let session =
                begin_trace_session().map_err(|_| NativeError::Panic)?;
            let session =
                i64::try_from(session).map_err(|_| NativeError::Panic)?;
            Ok(PhpValue::Int(session))
        });
    }
}

unsafe extern "C" fn zif_ripht_trace_test_finish(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: as above. The token is copied out of the PHP call frame before
    // C releases the session, so no PHP-owned value crosses the native boundary.
    unsafe {
        native::respond_with_value(
            return_value,
            PhpValue::String(Vec::new()),
            || {
                let call = Call::try_from_execute_data(execute_data)?;
                call.expect_argc(1)?;
                let session = call.arg_value(1)?.int()?;
                let session = u64::try_from(session).map_err(|_| {
                    NativeError::TypeMismatch {
                        index: 1,
                        expected: "a non-negative int",
                        actual: "int",
                    }
                })?;
                let trace = finish_trace_session(session)
                    .map_err(|_| NativeError::Panic)?;
                let names = trace
                    .nodes()
                    .iter()
                    .map(|node| node.name.as_ref())
                    .collect::<Vec<_>>()
                    .join(">");
                Ok(PhpValue::String(
                    format!("{names}|dropped={}", trace.dropped()).into_bytes(),
                ))
            },
        );
    }
}

unsafe extern "C" fn zif_ripht_trace_test_fail_stack(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // the private C seam changes only the next Fiber binding allocation.
    unsafe {
        native::respond_with_value(return_value, PhpValue::Null, || {
            let call = Call::try_from_execute_data(execute_data)?;
            call.expect_argc(0)?;
            ripht_tracer_test_fail_fiber_storage_allocation(1);
            Ok(PhpValue::Null)
        });
    }
}

unsafe extern "C" fn zif_ripht_trace_test_fail_ancestor(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: as above; stage two exercises cleanup after the first allocation
    // succeeds and the second one fails.
    unsafe {
        native::respond_with_value(return_value, PhpValue::Null, || {
            let call = Call::try_from_execute_data(execute_data)?;
            call.expect_argc(0)?;
            ripht_tracer_test_fail_fiber_storage_allocation(2);
            Ok(PhpValue::Null)
        });
    }
}

unsafe extern "C" fn zif_ripht_trace_test_discard(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: as above. The token is copied out of the PHP call frame before
    // the C-owned session is released.
    unsafe {
        native::respond_with_value(
            return_value,
            PhpValue::string(b"unexpected"),
            || {
                let call = Call::try_from_execute_data(execute_data)?;
                call.expect_argc(1)?;
                let session = call.arg_value(1)?.int()?;
                let session = u64::try_from(session).map_err(|_| {
                    NativeError::TypeMismatch {
                        index: 1,
                        expected: "a non-negative int",
                        actual: "int",
                    }
                })?;

                let outcome = match discard_trace_session(session) {
                    Ok(()) => "released",
                    Err(TraceError::UnknownSession(_)) => "unknown",
                    Err(_) => "unexpected",
                };

                Ok(PhpValue::string(outcome.as_bytes()))
            },
        );
    }
}

fn trace_native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 5] = [
        // SAFETY: static names and arginfo have process lifetime; handlers use
        // the PHP native ABI and contain their own failure paths.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_begin".as_ptr(),
                zif_ripht_trace_test_begin,
                BEGIN_ARGINFO.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_discard".as_ptr(),
                zif_ripht_trace_test_discard,
                FINISH_ARGINFO.as_ptr().cast(),
                1,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_finish".as_ptr(),
                zif_ripht_trace_test_finish,
                FINISH_ARGINFO.as_ptr().cast(),
                1,
            )
        },
        // SAFETY: as above. Both failure seams accept no PHP arguments.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_fail_stack".as_ptr(),
                zif_ripht_trace_test_fail_stack,
                FAIL_ARGINFO.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_fail_ancestor".as_ptr(),
                zif_ripht_trace_test_fail_ancestor,
                FAIL_ARGINFO.as_ptr().cast(),
                0,
            )
        },
    ];

    &FUNCTIONS
}

#[test]
fn manual_sessions_allocate_only_for_bound_fibers_and_release_every_block() {
    RiphtSapi::configure(
        SapiConfig::new()
            .function_tracing(true)
            .automatic_trace_sessions(false)
            .native_functions(trace_native_functions()),
    )
    .expect("manual-session config must precede engine startup");
    let php = RiphtSapi::try_instance().expect("engine failed to start");
    php.set_trace_patterns(&TracePatterns::new().include("SessionTrace\\*"))
        .expect("patterns");

    // SAFETY: no trace session is live and engine startup allocates no Fiber
    // depth storage. Resetting cumulative private metrics is therefore sound.
    unsafe {
        ripht_tracer_test_reset_fiber_storage_metrics();
    }

    let inactive_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/trace_inactive_fibers.php");
    let inactive = php
        .execute(
            CliRequest::new()
                .build(inactive_script)
                .expect("inactive-Fiber fixture must build"),
        )
        .expect("inactive-Fiber fixture failed");
    assert_eq!(inactive.body_string(), "inactive=2\n");
    assert_storage_metrics(0, 0, 0, 0);

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/trace_sessions.php");
    let exec = CliRequest::new()
        .build(script)
        .expect("manual-session fixture must build");
    let mut result = php
        .execute(exec)
        .expect("manual-session fixture failed");

    assert_eq!(result.status_code(), 200);
    assert_eq!(
        result.body_string(),
        "two=SessionTrace\\two|dropped=0\none=SessionTrace\\one_enter>SessionTrace\\one_after|dropped=0\ndiscard=first,unknown\n"
    );
    assert!(
        result.take_trace().is_none(),
        "a manual host must not get one bootstrap-wide execute trace"
    );
    assert_storage_metrics(3, 3, 0, 0);

    php.set_trace_patterns(&TracePatterns::new().include("LazyFiberTrace\\*"))
        .expect("patterns");
    let lazy_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/trace_lazy_fibers.php");
    let lazy = php
        .execute(
            CliRequest::new()
                .build(lazy_script)
                .expect("lazy-Fiber fixture must build"),
        )
        .expect("lazy-Fiber fixture failed");

    assert_eq!(
        lazy.body_string(),
        "success=LazyFiberTrace\\parent_call>LazyFiberTrace\\child_call|dropped=0\nfail-stack=LazyFiberTrace\\parent_call|dropped=1\nfail-ancestor=LazyFiberTrace\\parent_call|dropped=1\n"
    );
    assert_storage_metrics(7, 7, 2, 0);

    let stranded_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/trace_stranded_session.php");
    let stranded = php
        .execute(
            CliRequest::new()
                .build(stranded_script)
                .expect("stranded-session fixture must build"),
        )
        .expect("stranded-session fixture failed");
    assert_eq!(stranded.body_string(), "stranded\n");
    assert_storage_metrics(8, 7, 2, 2);

    // SAFETY: this is the tracer's recovery boundary. The fixture deliberately
    // leaves one manual session live so reset must detach it and release both
    // blocks before the next request can begin.
    unsafe {
        ripht_tracer_reset();
    }
    assert_storage_metrics(8, 8, 2, 0);
}

fn assert_storage_metrics(
    allocations: u64,
    releases: u64,
    bind_failures: u64,
    live_blocks: u64,
) {
    // SAFETY: these private C getters read process-local integer counters and
    // return no pointer or request-local state.
    unsafe {
        assert_eq!(
            ripht_tracer_test_fiber_storage_allocations(),
            allocations,
            "unexpected successful Fiber storage bindings"
        );
        assert_eq!(
            ripht_tracer_test_fiber_storage_releases(),
            releases,
            "successful Fiber storage bindings were not balanced"
        );
        assert_eq!(
            ripht_tracer_test_fiber_storage_bind_failures(),
            bind_failures,
            "unexpected failed Fiber storage bindings"
        );
        assert_eq!(
            ripht_tracer_test_fiber_storage_live_blocks(),
            live_blocks,
            "Fiber storage blocks remain live"
        );
    }
}
