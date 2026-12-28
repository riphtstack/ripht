//! Startup refuses owned natives when PHP has no reserved function slot left.
//!
//! Its own test binary: natives and the startup hook are configured before the
//! first `start()`, and PHP boots once per process. The hook runs inside
//! Ripht's MINIT before the slot is taken, and claims every slot first.

use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::native::{
    self, ArgInfo, NativeType, OwnedFunction, PhpValue,
};
use ripht_php_sapi::{Engine, SapiConfig, SapiError};

unsafe extern "C" {
    /// `Zend/zend_extensions.h`: the next reserved slot index, or -1.
    fn zend_get_resource_handle(module_name: *const c_char) -> c_int;
}

static CLAIMED: AtomicUsize = AtomicUsize::new(0);

extern "C" fn claim_every_slot() {
    // SAFETY: MINIT runs on the starting thread; the name is a static literal.
    while unsafe { zend_get_resource_handle(c"slot-claimer".as_ptr()) } >= 0 {
        CLAIMED.fetch_add(1, Ordering::Relaxed);
    }
}

static NO_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Mixed, 0)];

#[test]
fn owned_natives_without_a_free_slot_refuse_startup() {
    native::configure_startup(claim_every_slot)
        .expect("the hook is configured before startup");
    // SAFETY: `NO_ARGS` is a static holding one `ArgInfo::return_type` row.
    let owned = unsafe {
        OwnedFunction::new(
            c"owned_unbound",
            &NO_ARGS,
            0,
            PhpValue::Null,
            |_| Ok(PhpValue::Null),
        )
    }
    .expect("owned_unbound builds");
    native::Registrations::new()
        .owned_functions(vec![owned])
        .configure(SapiConfig::new())
        .expect("configure precedes the first start()");

    let error = Engine::start().expect_err("no slot is left for the closure");

    assert!(
        matches!(error, SapiError::NativeSlotUnavailable),
        "{error:?}"
    );
    assert!(CLAIMED.load(Ordering::Relaxed) > 0);
    assert!(!Engine::is_initialized());
}
