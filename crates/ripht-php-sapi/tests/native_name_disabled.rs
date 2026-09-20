//! A native that `disable_functions` removes stays absent without an error.
//!
//! Its own test binary: registering host natives requires `SapiConfig` before
//! the first `instance()`, and PHP boots once per process.
//!
//! This proves the skip documented on `native::configure`: the startup check
//! looks each configured name up after registration, finds nothing for a
//! function PHP disabled, and treats that as the host's choice. Ripht's own
//! `fastcgi_finish_request` shares the table and must survive the same
//! startup.

use std::os::raw::c_void;

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig, native};

unsafe extern "C" fn zif_ripht_disabled_probe(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    // `disable_functions` removes the function, so the test never reaches it.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_| {
            Ok(PhpValue::Int(0))
        })
    };
}

static ARGINFO_PROBE: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: the name and arginfo point to immutable static data with
        // process lifetime, and the handler uses PHP's calling convention.
        unsafe {
            Function::new_unchecked(
                c"ripht_disabled_probe".as_ptr(),
                zif_ripht_disabled_probe,
                ARGINFO_PROBE.as_ptr() as *const c_void,
                0,
            )
        },
    ];

    &FUNCTIONS
}

#[test]
fn a_disabled_native_is_skipped_and_the_engine_starts() {
    native::configure(
        SapiConfig::new()
            .ini_entry("disable_functions", "ripht_disabled_probe"),
        native_functions(),
    )
    .expect("configure must precede the first instance() in this binary");

    let php = RiphtSapi::try_instance().expect("engine failed to start");

    let result = php
        .execute_cli(
            CliRequest::new().build_inline(
                b"echo (int) function_exists('ripht_disabled_probe'), \
              (int) function_exists('fastcgi_finish_request');"
                    .to_vec(),
            ),
        )
        .expect("inline command must execute");

    assert_eq!(result.exit_status(), 0);
    assert_eq!(result.body(), b"01");
}
