//! Two natives whose names differ only in ASCII case are refused before PHP
//! starts.
//!
//! Its own test binary: registering host natives requires `SapiConfig` before
//! the first `start()`, and PHP boots once per process.
//!
//! This is the resolve-time raise site, reached through the public path
//! `native::Registrations::configure` then `start`. `SapiConfig::resolve` runs inside
//! the first `start`, ahead of `sapi_startup`, so the refusal never
//! depends on PHP's function table. PHP would key both names to one entry and
//! drop the whole table, Ripht's own `fastcgi_finish_request` included.

use std::os::raw::c_void;

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{Engine, SapiConfig, SapiError, native};

unsafe extern "C" fn zif_ripht_duplicate_probe(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    // Startup is refused before PHP registers this handler, so the test never
    // reaches it.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_| {
            Ok(PhpValue::Int(0))
        })
    };
}

static ARGINFO_PROBE: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 2] = [
        // SAFETY: the names and arginfo point to immutable static data with
        // process lifetime, and the handlers use PHP's calling convention.
        unsafe {
            Function::new_unchecked(
                c"Ripht_Duplicate_Probe".as_ptr(),
                zif_ripht_duplicate_probe,
                ARGINFO_PROBE.as_ptr() as *const c_void,
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_duplicate_probe".as_ptr(),
                zif_ripht_duplicate_probe,
                ARGINFO_PROBE.as_ptr() as *const c_void,
                0,
            )
        },
    ];

    &FUNCTIONS
}

#[test]
fn two_natives_differing_only_in_case_are_refused_at_resolve() {
    native::Registrations::new()
        .functions(native_functions())
        .configure(SapiConfig::new())
        .expect("configure must precede the first start() in this binary");

    let refused = Engine::start().err();

    // `reject_invalid_native_names` reports the entry that repeats a name
    // already seen, which is the second spelling.
    match refused {
        Some(SapiError::NativeFunctionCollision { name }) => {
            assert_eq!(name, "ripht_duplicate_probe");
        }
        other => panic!("expected NativeFunctionCollision, got {other:?}"),
    }

    assert!(matches!(
        Engine::start(),
        Err(SapiError::NativeFunctionCollision { .. })
    ));
}
