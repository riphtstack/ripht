//! `ripht_sapi_efree` releases what `ripht_sapi_emalloc` allocates.
//!
//! Both are C symbols a host declares itself (`extern "C"`), which is how this test
//! reaches them: the library's own `ffi` module is crate-private. Its own test
//! binary, because PHP boots once per process.

use std::os::raw::c_void;
use std::sync::Once;

use ripht_php_sapi::{RiphtSapi, SapiConfig};

unsafe extern "C" {
    fn ripht_sapi_emalloc(size: usize) -> *mut c_void;
    fn ripht_sapi_efree(pointer: *mut c_void);
}

/// Starts the engine once for whichever test runs first.
fn start_engine() {
    static START: Once = Once::new();

    START.call_once(|| {
        RiphtSapi::configure(SapiConfig::new())
            .expect("configure before the first start");
        RiphtSapi::start().expect("the engine starts");
    });
}

#[test]
fn efree_releases_what_emalloc_allocated() {
    start_engine();

    // Sizes either side of the engine allocator's small, large and huge bins.
    for size in [2_usize, 24, 4096, 3 * 1024 * 1024] {
        // SAFETY: the engine is started, so its allocator is initialized. The block is
        // `size` bytes, written and read only inside them, and released exactly once
        // with the matching entry point.
        unsafe {
            let block = ripht_sapi_emalloc(size).cast::<u8>();

            assert!(!block.is_null(), "emalloc({size}) returned null");

            block.write(0xA5);
            block
                .add(size - 1)
                .write(0x5A);

            assert_eq!(block.read(), 0xA5);
            assert_eq!(block.add(size - 1).read(), 0x5A);

            ripht_sapi_efree(block.cast());
        }
    }
}

#[test]
fn efree_of_null_is_a_no_op() {
    start_engine();

    // SAFETY: a null pointer is the documented no-op.
    unsafe { ripht_sapi_efree(std::ptr::null_mut()) };
}
