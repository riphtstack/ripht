//! Feature-gated allocation-failure and cleanup proofs for Fiber tracing.

mod support;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeError, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    CliRequest, RiphtSapi, SapiConfig, TraceError, TracePatterns, native,
};

unsafe extern "C" {
    fn ripht_tracer_reset();
    fn ripht_tracer_test_reset_fiber_storage_metrics();
    fn ripht_tracer_test_fail_fiber_storage_allocation(stage: u32);
    fn ripht_tracer_test_fiber_storage_allocations() -> u64;
    fn ripht_tracer_test_fiber_storage_releases() -> u64;
    fn ripht_tracer_test_fiber_storage_bind_failures() -> u64;
    fn ripht_tracer_test_fiber_storage_live_blocks() -> u64;
    fn ripht_tracer_test_fiber_entries() -> u64;
}

static NO_ARGS_INT: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];
static NO_ARGS_NULL: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Null, 0)];
static SESSION_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::String, 1),
    ArgInfo::required(c"session".as_ptr(), NativeType::Int),
];

unsafe extern "C" fn zif_ripht_trace_test_begin(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` contains a Rust panic and writes the null fallback.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;
            let session = call
                .begin_trace_session()
                .map_err(|_| NativeError::Panic)?;
            let session =
                i64::try_from(session).map_err(|_| NativeError::Panic)?;
            Ok(PhpValue::Int(session))
        })
    };
}

unsafe extern "C" fn zif_ripht_trace_test_finish(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: the token is copied from the active PHP call frame before C
    // releases the session; no PHP-owned value crosses the callback boundary.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            PhpValue::String(Vec::new()),
            |call| {
                call.expect_argc(1)?;
                let session = session_arg(call)?;
                let trace = call
                    .finish_trace_session(session)
                    .map_err(|_| NativeError::Panic)?;
                let names = trace
                    .nodes()
                    .iter()
                    .map(|node| node.name.as_ref())
                    .collect::<Vec<_>>()
                    .join(">");

                Ok(PhpValue::String(
                    format!(
                        "{names}|calls={}|dropped={}|unbalanced={}",
                        trace.calls(),
                        trace.dropped(),
                        trace.unbalanced()
                    )
                    .into_bytes(),
                ))
            },
        )
    };
}

unsafe extern "C" fn zif_ripht_trace_test_discard(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: the token is copied before the C-owned session is released.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            PhpValue::string(b"unexpected"),
            |call| {
                call.expect_argc(1)?;
                let session = session_arg(call)?;
                let outcome = match call.discard_trace_session(session) {
                    Ok(()) => "released",
                    Err(TraceError::UnknownSession(_)) => "unknown",
                    Err(_) => "unexpected",
                };

                Ok(PhpValue::string(outcome.as_bytes()))
            },
        )
    };
}

fn session_arg(call: &native::Call<'_>) -> Result<u64, NativeError> {
    let session = call.arg_value(1)?.int()?;
    u64::try_from(session).map_err(|_| NativeError::TypeMismatch {
        index: 1,
        expected: "a non-negative int",
        actual: "int",
    })
}

unsafe extern "C" fn zif_ripht_trace_test_fail_stack(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: the test binary serializes requests; this changes only the next
    // Fiber binding allocation in its own process.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;
            ripht_tracer_test_fail_fiber_storage_allocation(1);
            Ok(PhpValue::Null)
        })
    };
}

unsafe extern "C" fn zif_ripht_trace_test_fail_ancestor(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: as above; stage two proves partial allocation cleanup.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;
            ripht_tracer_test_fail_fiber_storage_allocation(2);
            Ok(PhpValue::Null)
        })
    };
}

unsafe extern "C" fn zif_ripht_trace_test_reset(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: the test lock excludes concurrent tracer access. Reset detaches
    // tracer state only; it does not invalidate this PHP call frame.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;
            ripht_tracer_reset();
            Ok(PhpValue::Null)
        })
    };
}

fn trace_native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 6] = [
        // SAFETY: static names and arginfo have process lifetime; handlers use
        // the PHP native ABI and contain their own failure paths.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_begin".as_ptr(),
                zif_ripht_trace_test_begin,
                NO_ARGS_INT.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_discard".as_ptr(),
                zif_ripht_trace_test_discard,
                SESSION_ARGINFO
                    .as_ptr()
                    .cast(),
                1,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_finish".as_ptr(),
                zif_ripht_trace_test_finish,
                SESSION_ARGINFO
                    .as_ptr()
                    .cast(),
                1,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_fail_stack".as_ptr(),
                zif_ripht_trace_test_fail_stack,
                NO_ARGS_NULL.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_fail_ancestor".as_ptr(),
                zif_ripht_trace_test_fail_ancestor,
                NO_ARGS_NULL.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_trace_test_reset".as_ptr(),
                zif_ripht_trace_test_reset,
                NO_ARGS_NULL.as_ptr().cast(),
                0,
            )
        },
    ];

    &FUNCTIONS
}

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn begin_case() -> MutexGuard<'static, ()> {
    let guard = TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    RiphtSapi::start().expect("engine failed to start");

    // SAFETY: this binary's lock excludes concurrent requests and test-hook
    // mutation. Reset releases retained sessions before counters are cleared.
    unsafe {
        ripht_tracer_reset();
        ripht_tracer_test_reset_fiber_storage_metrics();
    }
    assert_storage_metrics(0, 0, 0, 0);
    RiphtSapi::set_trace_patterns(
        &TracePatterns::new().include("LazyFiberTrace\\*"),
    )
    .expect("patterns");

    guard
}

fn configure_engine() {
    native::configure(
        SapiConfig::new()
            .sapi_name("embed")
            .function_tracing(true)
            .automatic_trace_sessions(false),
        trace_native_functions(),
    )
    .expect("carrier configuration must precede engine initialization");
}

fn run_fixture(name: &str) -> String {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name);
    let mut result = RiphtSapi::execute(
        CliRequest::new()
            .build(script)
            .expect("failure fixture must build"),
    )
    .expect("failure fixture failed");

    assert_eq!(result.status_code(), 200);
    assert!(
        result.take_trace().is_none(),
        "a manual host must not receive one execute-wide trace"
    );
    result.body_string()
}

fn stack_allocation_failure_counts_each_lost_call() {
    let _guard = begin_case();

    assert_eq!(
        run_fixture("trace_lazy_fail_stack.php"),
        "fail-stack=LazyFiberTrace\\parent_call|calls=2|dropped=1|unbalanced=0\n"
    );
    assert_storage_metrics(1, 1, 1, 0);
}

fn ancestor_allocation_failure_releases_partial_storage() {
    let _guard = begin_case();

    assert_eq!(
        run_fixture("trace_lazy_fail_ancestor.php"),
        "fail-ancestor=LazyFiberTrace\\parent_call|calls=2|dropped=1|unbalanced=0\n"
    );
    assert_storage_metrics(1, 1, 1, 0);
}

fn repeated_callbacks_on_failed_storage_report_every_loss() {
    let _guard = begin_case();

    assert_eq!(
        run_fixture("trace_lazy_repeated_failures.php"),
        "repeat-stack=LazyFiberTrace\\parent_call|calls=4|dropped=3|unbalanced=0\nrepeat-ancestor=LazyFiberTrace\\parent_call|calls=4|dropped=3|unbalanced=0\n"
    );
    assert_storage_metrics(2, 2, 2, 0);
}

fn destroying_failed_fiber_keeps_session_usable() {
    let _guard = begin_case();

    assert_eq!(
        run_fixture("trace_lazy_cleanup.php"),
        "cleanup=LazyFiberTrace\\parent_call>LazyFiberTrace\\child_call|calls=3|dropped=1|unbalanced=0\n"
    );
    assert_storage_metrics(2, 2, 1, 0);
}

fn finish_detaches_a_suspended_failed_fiber() {
    let _guard = begin_case();

    assert_eq!(
        run_fixture("trace_lazy_finish_suspended.php"),
        "finish=LazyFiberTrace\\parent_call|calls=2|dropped=1|unbalanced=0\nnext=LazyFiberTrace\\next_parent>LazyFiberTrace\\next_child|calls=2|dropped=0|unbalanced=0\n"
    );
    assert_storage_metrics(3, 3, 1, 0);
}

fn discard_detaches_a_suspended_failed_fiber() {
    let _guard = begin_case();

    assert_eq!(
        run_fixture("trace_lazy_discard_suspended.php"),
        "discard=released\nnext=LazyFiberTrace\\next_parent>LazyFiberTrace\\next_child|calls=2|dropped=0|unbalanced=0\n"
    );
    assert_storage_metrics(3, 3, 1, 0);
}

fn reset_detaches_a_suspended_failed_fiber() {
    let _guard = begin_case();

    assert_eq!(
        run_fixture("trace_lazy_reset_suspended.php"),
        "reset=unknown\nnext=LazyFiberTrace\\next_parent>LazyFiberTrace\\next_child|calls=2|dropped=0|unbalanced=0\n"
    );
    assert_storage_metrics(3, 3, 1, 0);
}

fn reset_releases_a_stranded_recording_session() {
    let _guard = begin_case();

    assert_eq!(run_fixture("trace_stranded_session.php"), "stranded\n");
    assert_storage_metrics(1, 0, 0, 2);

    // SAFETY: the test lock excludes concurrent tracer access. The fixture
    // intentionally retains one manual session for this recovery boundary.
    unsafe { ripht_tracer_reset() };
    assert_storage_metrics(1, 1, 0, 0);
}

fn fibers_abandoned_by_a_memory_limit_fatal_leave_no_entry() {
    let _guard = begin_case();

    let output = run_fixture("trace_fiber_abandoned_by_fatal.php");
    assert!(output.starts_with("suspended\n"), "{output}");
    // SAFETY: the test lock excludes concurrent tracer access.
    assert_eq!(unsafe { ripht_tracer_test_fiber_entries() }, 0);
}

fn assert_storage_metrics(
    allocations: u64,
    releases: u64,
    bind_failures: u64,
    live_blocks: u64,
) {
    // SAFETY: the test lock excludes mutation while these process-local
    // integer counters are read.
    unsafe {
        assert_eq!(ripht_tracer_test_fiber_storage_allocations(), allocations);
        assert_eq!(ripht_tracer_test_fiber_storage_releases(), releases);
        assert_eq!(
            ripht_tracer_test_fiber_storage_bind_failures(),
            bind_failures
        );
        assert_eq!(ripht_tracer_test_fiber_storage_live_blocks(), live_blocks);
    }
}

static CARRIER_CASES: &[support::Case] = &[
    (
        "stack_allocation_failure_counts_each_lost_call",
        stack_allocation_failure_counts_each_lost_call,
    ),
    (
        "ancestor_allocation_failure_releases_partial_storage",
        ancestor_allocation_failure_releases_partial_storage,
    ),
    (
        "repeated_callbacks_on_failed_storage_report_every_loss",
        repeated_callbacks_on_failed_storage_report_every_loss,
    ),
    (
        "destroying_failed_fiber_keeps_session_usable",
        destroying_failed_fiber_keeps_session_usable,
    ),
    (
        "finish_detaches_a_suspended_failed_fiber",
        finish_detaches_a_suspended_failed_fiber,
    ),
    (
        "discard_detaches_a_suspended_failed_fiber",
        discard_detaches_a_suspended_failed_fiber,
    ),
    (
        "reset_detaches_a_suspended_failed_fiber",
        reset_detaches_a_suspended_failed_fiber,
    ),
    (
        "reset_releases_a_stranded_recording_session",
        reset_releases_a_stranded_recording_session,
    ),
    (
        "fibers_abandoned_by_a_memory_limit_fatal_leave_no_entry",
        fibers_abandoned_by_a_memory_limit_fatal_leave_no_entry,
    ),
];

#[test]
fn function_trace_failures_cases_run_on_one_carrier() {
    support::run_on_carrier(
        "function_trace_failures",
        CARRIER_CASES,
        9,
        configure_engine,
    );
}
