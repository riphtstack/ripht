//! The required-argument count Rust declares is the one PHP reports.
//!
//! Its own test binary: registering host natives requires `SapiConfig` before
//! the first `instance()`, and PHP boots once per process.
//!
//! That count is not carried on the function entry. PHP overlays arginfo row 0
//! with `zend_internal_function_info`, whose first field — occupying the same
//! bytes as the row's `name` pointer — is `required_num_args`, read as an
//! integer and never dereferenced. Getting the encoding wrong is silent:
//! nothing crashes, PHP simply reports an arity nobody declared.
//!
//! Reflection is the metadata surface. Ripht's handlers enforce the same exact
//! count before touching arguments or invoking a side effect because they read
//! arguments directly instead of calling `zend_parse_parameters`.

use std::os::raw::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig, SapiError, native};

static NONE_CALLS: AtomicUsize = AtomicUsize::new(0);
static TWO_CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn zif_ripht_arity_none(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;
            NONE_CALLS.fetch_add(1, Ordering::Relaxed);

            Ok(PhpValue::string(b"none"))
        })
    };
}

unsafe extern "C" fn zif_ripht_arity_two(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(2)?;
            TWO_CALLS.fetch_add(1, Ordering::Relaxed);

            Ok(PhpValue::string(b"two"))
        })
    };
}

/// Takes nothing and requires nothing.
static ARGINFO_NONE: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::String, 0)];

/// Takes two, both required.
static ARGINFO_TWO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::String, 2),
    ArgInfo::required(c"first".as_ptr(), NativeType::String),
    ArgInfo::required(c"second".as_ptr(), NativeType::String),
];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 2] = [
        // SAFETY: names and arginfo point to immutable static data with
        // process lifetime, and the handlers use PHP's calling convention.
        unsafe {
            Function::new_unchecked(
                c"ripht_arity_none".as_ptr(),
                zif_ripht_arity_none,
                ARGINFO_NONE.as_ptr() as *const c_void,
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_arity_two".as_ptr(),
                zif_ripht_arity_two,
                ARGINFO_TWO.as_ptr() as *const c_void,
                2,
            )
        },
    ];

    &FUNCTIONS
}

#[test]
fn php_reports_the_declared_required_argument_count() {
    NONE_CALLS.store(0, Ordering::Relaxed);
    TWO_CALLS.store(0, Ordering::Relaxed);

    native::configure(SapiConfig::new(), native_functions())
        .expect("configure must precede the first instance() in this binary");
    assert!(matches!(
        RiphtSapi::configure(SapiConfig::new()),
        Err(SapiError::AlreadyConfigured)
    ));

    let php = RiphtSapi::try_instance().expect("engine failed to start");

    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/native_arity.php");
    let exec = CliRequest::new()
        .build(&script_path)
        .expect("failed to build CLI request");

    let result = php
        .execute(exec)
        .expect("native_arity.php execution failed");
    assert_eq!(result.status_code(), 200);

    let body = result.body_string();
    let parsed: serde_json::Value = serde_json::from_str(body.trim())
        .unwrap_or_else(|error| {
            panic!("native_arity.php did not emit JSON ({error}): {body}")
        });

    // The count Rust declared is the count PHP reports. Under the previous
    // encoding row 0 held `ptr::dangling()`, which for an align-1 type is the
    // address 1 — so every native built through `return_type` reported one
    // required argument regardless of what it took, including the ones taking
    // none.
    assert_eq!(
        parsed["none_required"], 0,
        "a zero-argument native reports the wrong required count: {body}"
    );
    assert_eq!(
        parsed["none_total"], 0,
        "unexpected parameter count: {body}"
    );

    // The other direction, so the assertion above cannot pass against a build
    // that simply reports zero for everything.
    assert_eq!(
        parsed["two_required"], 2,
        "a two-argument native reports the wrong required count: {body}"
    );
    assert_eq!(parsed["two_total"], 2, "unexpected parameter count: {body}");

    // And the call path still works — the metadata fix must not have been
    // bought by breaking dispatch.
    assert_eq!(parsed["none_returns"], "none", "{body}");
    assert_eq!(parsed["two_returns"], "two", "{body}");
    assert_eq!(
        parsed["none_extra_returns"],
        serde_json::Value::Null,
        "{body}"
    );
    assert_eq!(
        parsed["two_extra_returns"],
        serde_json::Value::Null,
        "{body}"
    );
    assert_eq!(parsed["finish_extra_returns"], false, "{body}");
    assert_eq!(NONE_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(TWO_CALLS.load(Ordering::Relaxed), 1);
}
