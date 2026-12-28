//! A native class named like a class PHP already declares fails startup.
//!
//! Its own test binary: classes are configured before the first `start()`,
//! and PHP boots once per process.
//!
//! `zend_register_internal_class_ex` stores with `zend_hash_update_ptr`, so
//! without the refusal a host's `ArrayObject` would replace the core class in
//! every request, silently. The name differs in case from the core class on
//! purpose: PHP keys classes case-insensitively. The host's startup hook is
//! skipped too, because the engine is about to shut down again.

use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use ripht_php_sapi::native::{
    self, ArgInfo, Class, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{Engine, SapiError};

unsafe extern "C" fn zim_noop(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |_| {
            Ok(PhpValue::Null)
        })
    };
}

static NOOP_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Mixed, 0)];

static METHODS: [Function; 2] = [
    // SAFETY: the name and arginfo are immutable statics with process
    // lifetime, and the handler uses PHP's calling convention.
    unsafe {
        Function::static_method_unchecked(
            c"noop".as_ptr(),
            zim_noop,
            NOOP_ARGS.as_ptr() as *const c_void,
            0,
        )
    },
    Function::end(),
];

static CLASSES: [Class; 2] = [
    Class {
        name: c"Ripht\\Fresh",
        methods: &METHODS,
    },
    Class {
        name: c"arrayobject",
        methods: &METHODS,
    },
];

static HOOK_RAN: AtomicBool = AtomicBool::new(false);

extern "C" fn startup_hook() {
    HOOK_RAN.store(true, Ordering::Relaxed);
}

#[test]
fn a_class_named_like_a_core_class_fails_startup() {
    native::Registrations::new()
        .classes(&CLASSES)
        .configure(ripht_php_sapi::SapiConfig::new())
        .expect("classes configured before start");
    native::configure_startup(startup_hook)
        .expect("hook configured before start");

    match Engine::start() {
        Err(SapiError::NativeClassCollision { name }) => {
            assert_eq!(name, "arrayobject");
        }
        other => panic!("expected NativeClassCollision, got {other:?}"),
    }
    assert!(!Engine::is_initialized());
    assert!(
        !HOOK_RAN.load(Ordering::Relaxed),
        "the startup hook is skipped once a class collided"
    );
}
