//! A caught native panic never drops untrusted payload code across Zend.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig};

static PAYLOAD_DROPS: AtomicUsize = AtomicUsize::new(0);
static RECOVERY_CALLS: AtomicUsize = AtomicUsize::new(0);

struct RecursivePanicPayload;

impl Drop for RecursivePanicPayload {
    fn drop(&mut self) {
        PAYLOAD_DROPS.fetch_add(1, Ordering::Relaxed);
        std::panic::panic_any(RecursivePanicPayload);
    }
}

unsafe extern "C" fn zif_ripht_recursive_panic(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    // `invoke` must abandon the caught payload before returning the fallback.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            PhpValue::string("contained"),
            |call| {
                call.expect_argc(0)?;
                std::panic::panic_any(RecursivePanicPayload);
            },
        )
    };
}

unsafe extern "C" fn zif_ripht_after_recursive_panic(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.expect_argc(0)?;
            RECOVERY_CALLS.fetch_add(1, Ordering::Relaxed);

            Ok(PhpValue::string("alive"))
        })
    };
}

static ARGINFO_STRING: [ArgInfo; 1] =
    [ArgInfo::return_type(NativeType::String, 0)];

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 2] = [
        // SAFETY: the name and arginfo have process lifetime, and the handler
        // forwards PHP's callback pointers through `native::invoke`.
        unsafe {
            Function::new_unchecked(
                c"ripht_recursive_panic".as_ptr(),
                zif_ripht_recursive_panic,
                ARGINFO_STRING.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: the same static metadata and callback contract applies.
        unsafe {
            Function::new_unchecked(
                c"ripht_after_recursive_panic".as_ptr(),
                zif_ripht_after_recursive_panic,
                ARGINFO_STRING.as_ptr().cast(),
                0,
            )
        },
    ];

    &FUNCTIONS
}

#[test]
fn recursively_panicking_payload_is_abandoned_and_php_continues() {
    PAYLOAD_DROPS.store(0, Ordering::Relaxed);
    RECOVERY_CALLS.store(0, Ordering::Relaxed);

    native::configure(SapiConfig::new(), native_functions())
        .expect("configure must precede the first instance() in this binary");
    let php = RiphtSapi::try_instance().expect("engine failed to start");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/native_panic_payload.php");
    let request = CliRequest::new()
        .build(script)
        .expect("valid request");

    let result = php
        .execute(request)
        .expect("PHP execution after native panic");

    assert_eq!(result.body_string().trim(), "contained:alive");
    assert_eq!(PAYLOAD_DROPS.load(Ordering::Relaxed), 0);
    assert_eq!(RECOVERY_CALLS.load(Ordering::Relaxed), 1);
}
