//! A native whose name differs from a PHP function only in ASCII case collides.
//!
//! Its own test binary: registering host natives requires `SapiConfig` before
//! the first `start()`, and PHP boots once per process.
//!
//! PHP lowercases ASCII when it keys `CG(function_table)`, so `STRLEN` is the
//! name `strlen` holds. The startup check looks each configured name up
//! case-insensitively, and the error reports the name as the table spells it.

use std::os::raw::c_void;

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{Engine, SapiConfig, SapiError, native};

unsafe extern "C" fn zif_strlen_impostor(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    // PHP never registers this handler, so the test never reaches it.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_| {
            Ok(PhpValue::Int(0))
        })
    };
}

static ARGINFO_STRLEN: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::Int, 0)];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 1] = [
        // SAFETY: the name and arginfo point to immutable static data with
        // process lifetime, and the handler uses PHP's calling convention.
        unsafe {
            Function::new_unchecked(
                c"STRLEN".as_ptr(),
                zif_strlen_impostor,
                ARGINFO_STRLEN.as_ptr() as *const c_void,
                0,
            )
        },
    ];

    &FUNCTIONS
}

#[test]
fn a_native_named_like_a_php_function_in_another_case_fails_engine_startup() {
    native::Registrations::new()
        .functions(native_functions())
        .configure(SapiConfig::new())
        .expect("configure must precede the first start() in this binary");

    match Engine::start().err() {
        Some(SapiError::NativeFunctionCollision { name }) => {
            assert_eq!(name, "STRLEN");
        }
        other => panic!("expected NativeFunctionCollision, got {other:?}"),
    }

    Engine::shutdown();
}
