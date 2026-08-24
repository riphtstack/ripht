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

static BEGIN_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];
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
                Ok(PhpValue::String(names.into_bytes()))
            },
        );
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
    ];

    &FUNCTIONS
}

#[test]
fn overlapping_root_fibers_keep_separate_manual_sessions() {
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
        "two=SessionTrace\\two\none=SessionTrace\\one_enter>SessionTrace\\one_after\ndiscard=first,unknown\n"
    );
    assert!(
        result.take_trace().is_none(),
        "a manual host must not get one bootstrap-wide execute trace"
    );
}
