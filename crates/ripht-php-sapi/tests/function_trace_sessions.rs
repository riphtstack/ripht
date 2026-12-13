//! Production manual-session behavior without tracer test hooks.
//!
//! PHP starts once per process. This binary disables automatic execute
//! sessions so native callbacks can model a persistent host that starts
//! sessions inside independent root Fibers.

mod support;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeError, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{
    CliRequest, Engine, SapiConfig, TraceError, TracePatterns, native,
};

unsafe extern "C" {
    fn ripht_tracer_reset();
}

static BEGIN_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];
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
                let session = call.arg_value(1)?.int()?;
                let session = u64::try_from(session).map_err(|_| {
                    NativeError::TypeMismatch {
                        index: 1,
                        expected: "a non-negative int",
                        actual: "int",
                    }
                })?;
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
                let session = call.arg_value(1)?.int()?;
                let session = u64::try_from(session).map_err(|_| {
                    NativeError::TypeMismatch {
                        index: 1,
                        expected: "a non-negative int",
                        actual: "int",
                    }
                })?;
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

fn trace_native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 3] = [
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
    ];

    &FUNCTIONS
}

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn begin_case(pattern: &str) -> MutexGuard<'static, ()> {
    let guard = TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Engine::start().expect("engine failed to start");

    // SAFETY: the test lock serializes every request in this binary, and no
    // trace session is intentionally retained across `begin_case`.
    unsafe { ripht_tracer_reset() };
    Engine::set_trace_patterns(&TracePatterns::new().include(pattern))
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
    let mut result = Engine::execute(
        CliRequest::new()
            .build(script)
            .expect("trace fixture must build"),
    )
    .expect("trace fixture failed");

    assert_eq!(result.status(), 200);
    assert!(
        result.take_trace().is_none(),
        "a manual host must not receive one execute-wide trace"
    );
    result.text()
}

fn inactive_fibers_need_no_trace_session() {
    let _guard = begin_case("InactiveTrace\\*");

    assert_eq!(run_fixture("trace_inactive_fibers.php"), "inactive=2\n");
}

fn independent_manual_sessions_remain_fiber_scoped() {
    let _guard = begin_case("SessionTrace\\*");

    assert_eq!(
        run_fixture("trace_sessions.php"),
        "two=SessionTrace\\two|calls=1|dropped=0|unbalanced=0\none=SessionTrace\\one_enter>SessionTrace\\one_after|calls=2|dropped=0|unbalanced=0\ndiscard=first,unknown\n"
    );
}

fn child_fiber_records_when_storage_is_available() {
    let _guard = begin_case("LazyFiberTrace\\*");

    assert_eq!(
        run_fixture("trace_lazy_success.php"),
        "success=LazyFiberTrace\\parent_call>LazyFiberTrace\\child_call|calls=2|dropped=0|unbalanced=0\n"
    );
}

/// A request that brings its own selection gets a trace even though this host
/// manages sessions itself.
fn a_request_selection_records_without_automatic_sessions() {
    let _guard = begin_case("SessionTrace\\*");

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/trace_target.php");
    let mut context = CliRequest::new()
        .build(script)
        .expect("trace fixture must build");
    context.trace_patterns =
        Some(TracePatterns::new().include("Traced\\Outer::*"));
    let mut result = Engine::execute(context).expect("trace fixture failed");

    let trace = result
        .take_trace()
        .expect("a scoped request records");
    let names: Vec<&str> = trace
        .nodes()
        .iter()
        .map(|node| &*node.name)
        .collect();
    assert_eq!(names, ["Traced\\Outer::handle"]);
}

static CARRIER_CASES: &[support::Case] = &[
    (
        "inactive_fibers_need_no_trace_session",
        inactive_fibers_need_no_trace_session,
    ),
    (
        "independent_manual_sessions_remain_fiber_scoped",
        independent_manual_sessions_remain_fiber_scoped,
    ),
    (
        "child_fiber_records_when_storage_is_available",
        child_fiber_records_when_storage_is_available,
    ),
    (
        "a_request_selection_records_without_automatic_sessions",
        a_request_selection_records_without_automatic_sessions,
    ),
];

#[test]
fn function_trace_sessions_cases_run_on_one_carrier() {
    support::run_on_carrier(
        "function_trace_sessions",
        CARRIER_CASES,
        4,
        configure_engine,
    );
}
