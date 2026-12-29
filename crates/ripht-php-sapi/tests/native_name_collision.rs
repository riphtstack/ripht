//! A native named like a PHP function fails engine startup with a typed error.
//!
//! Its own test binary: registering host natives requires `SapiConfig` before
//! the first `start()`, and PHP boots once per process.
//!
//! PHP registers `sapi_module.additional_functions` all or none. A taken name
//! makes `zend_register_functions` unregister every function it had added from
//! the table, Ripht's own `fastcgi_finish_request` included, and return
//! `FAILURE`, which `php_module_startup` discards. The only signal PHP gives is
//! an `E_CORE_WARNING`. The table below therefore puts `fastcgi_finish_request`
//! first and `STRLEN` second: the reported name must be the one that collided, not
//! the function that was silently lost along with it. PHP lowercases ASCII when it
//! keys `CG(function_table)`, so `STRLEN` is the name `strlen` holds.
//!
//! This is also the teardown proof. Startup succeeded when the collision is
//! found, so `php_module_shutdown` and `sapi_shutdown` both run on a failed
//! init, and the process must survive them.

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
        native::invoke(execute_data, return_value, |_| Ok(PhpValue::Int(0)))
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

fn collided_name(error: Option<SapiError>) -> String {
    match error {
        Some(SapiError::NativeFunctionCollision { name }) => name,
        other => panic!("expected NativeFunctionCollision, got {other:?}"),
    }
}

#[test]
fn a_native_named_like_a_php_function_fails_engine_startup() {
    native::Registrations::new()
        .functions(native_functions())
        .configure(SapiConfig::new())
        .expect("configure must precede the first start() in this binary");

    let first = Engine::start().err();
    assert_eq!(collided_name(first), "STRLEN");

    let second = Engine::start().err();
    assert_eq!(collided_name(second), "STRLEN");

    assert!(matches!(
        native::Registrations::new()
            .functions(native_functions())
            .configure(SapiConfig::new()),
        Err(SapiError::AlreadyInitialized)
    ));

    Engine::shutdown();
}
